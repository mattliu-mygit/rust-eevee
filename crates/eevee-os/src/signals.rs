//! Stopping on a signal. `SIGINT`, `SIGTERM`, and `SIGHUP` set a flag ([`catch`]) that a program's
//! waits look at ([`stopping`]), so it stops in its own control flow and cleans up on the way out,
//! such as deleting an environment or removing its run lock, rather than ending where it stands.
//!
//! A program that restarts itself in place, by an `exec` of its own binary, blocks the three
//! across the exec ([`blocked`]): one sent meanwhile then waits, pending, for the new program's
//! [`catch`], rather than ending it before its handler is in place.

use std::marker::PhantomData;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Once, OnceLock};

/// The signals that ask a program to stop.
const SIGNALS: [libc::c_int; 3] = [libc::SIGINT, libc::SIGTERM, libc::SIGHUP];

static STOP: OnceLock<Arc<AtomicBool>> = OnceLock::new();

/// Has `SIGINT`, `SIGTERM`, and `SIGHUP` set the stop flag rather than end the process, and
/// returns the flag. The first call also unblocks them on this thread, as a program an `exec`
/// under [`blocked`] started has them blocked, so call it on the main thread before starting any
/// other, which would inherit the block. Setting the flag, as a command whose caller is gone
/// may, stops the program as a signal does. Later calls only return the flag.
pub fn catch() -> &'static AtomicBool {
    static CAUGHT: Once = Once::new();
    let flag = STOP.get_or_init(Arc::default);
    CAUGHT.call_once(|| {
        for signal in SIGNALS {
            signal_hook::flag::register(signal, Arc::clone(flag))
                .expect("SIGINT, SIGTERM, and SIGHUP can be caught");
        }
        mask(libc::SIG_UNBLOCK, &signals());
    });
    flag
}

/// Whether a signal, or this program, set the stop flag since [`catch`]; never before it.
pub fn stopping() -> bool {
    STOP.get().is_some_and(|flag| flag.load(Ordering::SeqCst))
}

/// Blocks `SIGINT`, `SIGTERM`, and `SIGHUP` on this thread until the returned value drops, for an
/// in-place `exec` of the program: the exec keeps them blocked in the new program, whose
/// [`catch`] unblocks them, so one sent meanwhile is handled there. When the exec fails, dropping
/// the value puts back the thread's earlier mask, and one sent meanwhile is delivered then.
#[must_use = "the signals are unblocked when the value drops"]
pub fn blocked() -> Blocked {
    Blocked {
        before: mask(libc::SIG_BLOCK, &signals()),
        _thread: PhantomData,
    }
}

/// `SIGINT`, `SIGTERM`, and `SIGHUP` blocked on the thread that made it, until it drops
/// ([`blocked`]). A thread's mask is its own, so the value stays on that thread.
pub struct Blocked {
    before: libc::sigset_t,
    _thread: PhantomData<*const ()>,
}

impl Drop for Blocked {
    fn drop(&mut self) {
        mask(libc::SIG_SETMASK, &self.before);
    }
}

/// The set of [`SIGNALS`].
fn signals() -> libc::sigset_t {
    // SAFETY: `sigemptyset` initializes the set before `sigaddset` adds to it.
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        for signal in SIGNALS {
            libc::sigaddset(&mut set, signal);
        }
        set
    }
}

/// Changes this thread's signal mask by `how` with `set`, and returns the mask before.
fn mask(how: libc::c_int, set: &libc::sigset_t) -> libc::sigset_t {
    // SAFETY: both sets are valid for the call; `pthread_sigmask` fails only for a bad `how`.
    unsafe {
        let mut before: libc::sigset_t = std::mem::zeroed();
        libc::pthread_sigmask(how, set, &mut before);
        before
    }
}
