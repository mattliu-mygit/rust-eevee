//! Starting child processes one at a time, so no child inherits another child's pipes.
//!
//! On macOS the standard library (checked in Rust 1.99) makes a child's pipes with `pipe` and only
//! then marks them close-on-exec, since macOS has no `pipe2`, and starts the child with
//! `posix_spawn` without `POSIX_SPAWN_CLOEXEC_DEFAULT`. A child another thread starts between the
//! two calls inherits the first child's pipe ends and holds them open as long as it runs, so a
//! reader of the first child's output, such as [`Command::output`], waits for its end-of-file
//! until that other child exits: for ever, if it is a long-lived agent or a provider.
//! `tests/spawn_race.rs` shows such leaks without the lock.
//!
//! [`Spawn`]'s methods take one process-wide lock around the start, so a pipe is close-on-exec
//! before any other child starts. Every program, here and in the products, starts children through
//! them: the lock only helps when every start in the process takes it, and clippy's
//! `disallowed-methods` (`clippy.toml`) refuses the standard library's own. Waiting for the child
//! happens outside the lock. Other descriptors made in two steps on macOS, such as sockets, are
//! not covered.

use std::io;
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::sync::{Mutex, MutexGuard};

static SPAWNING: Mutex<()> = Mutex::new(());

/// The lock every child's start takes. Hold it to make a descriptor that a child must not inherit
/// in two steps, or to start a child some other way.
pub fn lock() -> MutexGuard<'static, ()> {
    SPAWNING.lock().unwrap_or_else(|e| e.into_inner())
}

/// [`Command`]'s `spawn`, `output`, and `status`, each starting the child under [`lock`].
pub trait Spawn {
    /// [`Command::spawn`] under the lock.
    fn spawn_locked(&mut self) -> io::Result<Child>;
    /// [`Command::output`] with the child started under the lock. Unlike [`Command::output`], it
    /// sets the child's stdin to null and pipes its stdout and stderr whatever was set before, as
    /// [`Command::output`] does when nothing was; to set any of them, use
    /// [`spawn_locked`](Spawn::spawn_locked) and [`Child::wait_with_output`].
    fn output_locked(&mut self) -> io::Result<Output>;
    /// [`Command::status`] under the lock.
    fn status_locked(&mut self) -> io::Result<ExitStatus>;
}

impl Spawn for Command {
    #[allow(clippy::disallowed_methods)]
    fn spawn_locked(&mut self) -> io::Result<Child> {
        let _spawning = lock();
        self.spawn()
    }

    fn output_locked(&mut self) -> io::Result<Output> {
        self.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn_locked()?
            .wait_with_output()
    }

    fn status_locked(&mut self) -> io::Result<ExitStatus> {
        self.spawn_locked()?.wait()
    }
}
