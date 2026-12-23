//! Socket bridges ([`crate::spec::SocketBridge`]): a relay in the provider's environment listens
//! at each bridge's `env_path` and carries each connection over one long-running command's stdin
//! and stdout to a new connection to the bridge's `local_path` on this machine.
//!
//! The relay ([`RELAY_SCRIPT`]) is a `perl` script using only core modules, as the redaction is,
//! run from `/` as `perl -e RELAY_SCRIPT -- <max frame> <window> <connections> <paths…>` with the
//! login's variable unset (`sh -c 'unset "$1" && shift && exec "$@"'`), so nothing of the relay's
//! own carries the login. Both ends speak frames of a 9-byte header, the connection's id (32
//! bits), the frame's kind (8 bits), and its payload's length (32 bits), all big-endian, then the
//! payload:
//!
//! | Kind | From | Payload | Meaning |
//! | --- | --- | --- | --- |
//! | 1 open | relay | the bridge's index (32 bits) | a client connected to that bridge's socket |
//! | 2 data | both | 1 to 64 KiB | bytes of the connection, in order |
//! | 3 close | both | empty, or the byte 1 | empty: the sender sends no more (its socket's reading side ended), and the receiver closes its socket's writing side once it has written what it holds; 1: the connection is over, and the receiver closes its socket at once |
//! | 4 window | both | a count (32 bits) | the sender wrote that many more of the connection's bytes to its socket |
//! | 5 ready | relay | empty | every socket listens; sent first, with id 0 |
//!
//! A connection's id is the relay's, counting from 1, never reused: an open whose id isn't above
//! every earlier open's breaks the protocol, so a connection's threads, which end after it is
//! forgotten, can't touch a later one. Each end sends at most 256
//! KiB of a connection's data that the other hasn't acknowledged with a window frame, and reads
//! from its socket only while it may send, so neither holds more than 256 KiB per connection and
//! one connection whose reader is slow holds up no other. A connection is forgotten once close
//! went both ways, or at once after a close with the byte 1. Frames for a connection an end has
//! forgotten are dropped. At most 32 connections are open at once: the relay closes one more as
//! it comes, and this machine answers the open of one more with a close with the byte 1, as it
//! does a connection its `local_path` refuses. Both ends count alike: a connection whose close
//! went both ways no longer counts at this end, though it may still be writing what the relay
//! sent before, since the relay may already have forgotten it and admitted the next. This machine connects only to the `local_path` of
//! the bridge the open names by index: never to a path the environment sends.
//!
//! The relay's output isn't redacted, unlike everything else a run reads back: it is a byte
//! stream to sockets, not output eevee keeps, and the redaction reads whole files after the CLI
//! ends. The relay runs without the login's variable, and it prints only frames. An agent with
//! tools could still write into the relay's pipes, or send anything through a connection, the
//! login included when its CLI keeps the variable: that goes only to the bridge's `local_path`,
//! as the agent's own bytes, and eevee keeps none of it: no frame's contents reach an event, a
//! transcript, or an error. A frame that breaks the protocol ends every bridge, saying only
//! that.
//!
//! The relay exits when its stdin ends; eevee cancels its command when the CLI ends, the run is
//! cancelled, or it times out, closes every connection on this machine then, and the
//! environment's delete ends whatever is left.

use std::collections::{HashMap, VecDeque};
use std::io::{ErrorKind as IoErrorKind, Read, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, mpsc};
use std::time::{Duration, Instant};

use eevee_sandbox::client::{Provider, Running};
use eevee_sandbox::error::Error as SandboxError;
use eevee_sandbox::types::{EnvironmentId, ExecRequest, Stream};

use crate::spec::SocketBridge;

/// The most one data frame carries: 64 KiB.
pub(crate) const MAX_FRAME: usize = 64 * 1024;
/// The most of one connection's data either end sends before the other acknowledges it.
pub(crate) const WINDOW: usize = 256 * 1024;
/// The most connections open at once.
pub(crate) const MAX_CONNECTIONS: usize = 32;
/// The most bridges one run has: the relay exits `10 + <index>` at one it can't listen at,
/// which must stay below 256.
pub(crate) const MAX_BRIDGES: usize = 32;
/// The longest `env_path`: Linux's 108 bytes for a socket's path, less its closing NUL, plus
/// the `/` the relay's relative path drops.
pub(crate) const MAX_ENV_PATH: usize = 108;

const HEADER: usize = 9;
const OPEN: u8 = 1;
const DATA: u8 = 2;
const CLOSE: u8 = 3;
const WINDOW_KIND: u8 = 4;
const READY: u8 = 5;
/// A close's payload saying the connection is over, not only its sender's side.
const ABORT: &[u8] = &[1];

/// How often waiting for the relay checks for a cancel.
const POLL: Duration = Duration::from_millis(50);

/// The relay. It listens at each path (relative to `/`, where it runs), making its folder and
/// replacing a socket already there, then sends ready; a path it can't listen at makes it exit
/// `10 + <the path's index>` before ready. It exits 0 when its stdin ends, and 3 at a frame that
/// breaks the protocol. Every socket is non-blocking, and one `select` loop serves them all.
pub(crate) const RELAY_SCRIPT: &str = r#"use strict;
use IO::Socket::UNIX;
use IO::Select;
use Socket qw(SOCK_STREAM);
use POSIX qw(EAGAIN EINTR);
use File::Path qw(make_path);
use File::Basename qw(dirname);
$SIG{PIPE} = 'IGNORE';
my ($max, $window, $cap, @paths) = @ARGV;
my @bound;
sub finish { unlink @bound; exit $_[0]; }
my @listeners;
my %index_of;
for my $i (0 .. $#paths) {
  my $path = $paths[$i];
  my $folder = dirname($path);
  eval { make_path($folder) } unless -d $folder;
  finish(10 + $i) unless -d $folder;
  if (-e $path || -l $path) { finish(10 + $i) unless -S $path && unlink $path; }
  my $listener = IO::Socket::UNIX->new(Type => SOCK_STREAM, Local => $path, Listen => 64)
    or finish(10 + $i);
  push @bound, $path;
  $listener->blocking(0);
  $index_of{$listener} = $i;
  push @listeners, $listener;
}
binmode STDIN; binmode STDOUT;
STDIN->blocking(0); STDOUT->blocking(0);
my ($in, $out) = ('', '');
my (%conns, %id_of);
my $next = 1;
sub frame { my ($id, $kind, $data) = @_; $data = '' unless defined $data;
  $out .= pack('NCN', $id, $kind, length $data) . $data; }
sub forget { my $c = delete $conns{$_[0]}; return unless $c;
  delete $id_of{$c->{fh}}; close $c->{fh}; }
sub abort { frame($_[0], 3, "\x01"); forget($_[0]); }
sub passing { return $! == EAGAIN || $! == EINTR; }
frame(0, 5);
while (1) {
  my $read = IO::Select->new(\*STDIN, @listeners);
  my $write = IO::Select->new;
  $write->add(\*STDOUT) if length $out;
  for my $c (values %conns) {
    $read->add($c->{fh}) if !$c->{rclosed} && $c->{credit} > 0;
    $write->add($c->{fh}) if length $c->{out};
  }
  my ($readable, $writable) = IO::Select->select($read, $write, undef);
  next unless $readable || $writable;
  for my $fh (@{$writable || []}) {
    if ($fh == \*STDOUT) {
      my $n = syswrite(STDOUT, $out);
      if (defined $n) { substr($out, 0, $n) = ''; } elsif (!passing()) { finish(0); }
      next;
    }
    my $id = $id_of{$fh};
    next unless defined $id;
    my $c = $conns{$id};
    my $n = syswrite($fh, $c->{out});
    if (!defined $n) { abort($id) unless passing(); next; }
    substr($c->{out}, 0, $n) = '';
    frame($id, 4, pack('N', $n));
    if (!length $c->{out} && $c->{wclosed}) {
      shutdown($fh, 1);
      forget($id) if $c->{rclosed};
    }
  }
  for my $fh (@{$readable || []}) {
    if ($fh == \*STDIN) {
      my $n = sysread(STDIN, $in, 1 << 20, length $in);
      if (!defined $n) { next if passing(); finish(0); }
      finish(0) if $n == 0;
      while (length($in) >= 9) {
        my ($id, $kind, $len) = unpack('NCN', $in);
        finish(3) if $len > $max;
        last if length($in) < 9 + $len;
        my $data = substr($in, 9, $len);
        substr($in, 0, 9 + $len) = '';
        my $c = $conns{$id};
        if ($kind == 2) {
          finish(3) if $len == 0;
          next unless $c && !$c->{wclosed};
          finish(3) if length($c->{out}) + $len > $window;
          $c->{out} .= $data;
        } elsif ($kind == 3) {
          finish(3) if $len > 1;
          next unless $c;
          if ($len) { forget($id); next; }
          $c->{wclosed} = 1;
          if (!length $c->{out}) { shutdown($c->{fh}, 1); forget($id) if $c->{rclosed}; }
        } elsif ($kind == 4) {
          finish(3) unless $len == 4;
          next unless $c;
          $c->{credit} += unpack('N', $data);
          finish(3) if $c->{credit} > $window;
        } else {
          finish(3);
        }
      }
      next;
    }
    if (exists $index_of{$fh}) {
      my $client = $fh->accept;
      next unless $client;
      if (keys %conns >= $cap) { close $client; next; }
      $client->blocking(0);
      my $id = $next++;
      $conns{$id} = { fh => $client, credit => $window, out => '', rclosed => 0, wclosed => 0 };
      $id_of{$client} = $id;
      frame($id, 1, pack('N', $index_of{$fh}));
      next;
    }
    my $id = $id_of{$fh};
    next unless defined $id;
    my $c = $conns{$id};
    my $want = $c->{credit} < $max ? $c->{credit} : $max;
    my $buffer;
    my $n = sysread($fh, $buffer, $want);
    if (!defined $n) { abort($id) unless passing(); next; }
    if ($n == 0) {
      frame($id, 3);
      $c->{rclosed} = 1;
      forget($id) if $c->{wclosed} && !length $c->{out};
      next;
    }
    $c->{credit} -= $n;
    frame($id, 2, $buffer);
  }
}
"#;

/// Why the relay isn't listening.
pub(crate) enum Unstarted {
    /// A provider's error, at the step (`start` or `run`) it came at.
    Provider(&'static str, SandboxError),
    /// The relay ended before it listened, with its exit code when the provider said it.
    Ended(Option<i32>),
    /// The bridges ended, for this reason, before the relay listened, such as a frame before
    /// its ready one.
    Broke(&'static str),
    /// It didn't listen within its bound, which was the run's deadline.
    TimedOut,
    /// It didn't listen within its own bound, before the run's deadline.
    Slow,
    Cancelled,
}

/// The running bridges of one environment. Dropping it stops them, as [`Bridges::stop`] does.
pub(crate) struct Bridges {
    shared: Arc<Shared>,
}

/// What the relay's reader and each connection's threads share.
struct Shared {
    relay: Arc<Running>,
    /// Each bridge's path to connect to: its `local_path`, or a short link to it ([`Aliases`]).
    locals: Vec<PathBuf>,
    /// Removed when the last thread is done with the bridges.
    _aliases: Aliases,
    connections: Mutex<HashMap<u32, Arc<Connection>>>,
    /// The id of the relay's last open: each open's must be above it.
    last_open: AtomicU32,
    stopped: AtomicBool,
    /// Why the bridges ended before they were stopped: never anything the relay sent.
    ended: Mutex<Option<&'static str>>,
}

/// One connection on this machine.
struct Connection {
    id: u32,
    state: Mutex<State>,
    changed: Condvar,
}

#[derive(Default)]
struct State {
    /// The connection to `local_path`, once made, to shut down at an abort.
    stream: Option<UnixStream>,
    /// The relay's data not yet written to it, and how many bytes that is.
    queue: VecDeque<Vec<u8>>,
    queued: usize,
    /// How much more data this end may send the relay.
    credit: usize,
    /// The relay sent close: it sends no more.
    relay_closed: bool,
    /// This end sent close.
    sent_close: bool,
    /// Everything the relay sent is written, and the socket's writing side closed.
    written: bool,
    aborted: bool,
}

/// The relay's command: from `/`, without the login's variable `secret`, listening at `paths`.
fn relay_argv(secret: &str, sockets: &[SocketBridge]) -> Vec<String> {
    let mut argv: Vec<String> = [
        "sh",
        "-c",
        super::run::UNSET,
        "sh",
        secret,
        "perl",
        "-e",
        RELAY_SCRIPT,
        "--",
    ]
    .map(String::from)
    .to_vec();
    argv.extend([
        MAX_FRAME.to_string(),
        WINDOW.to_string(),
        MAX_CONNECTIONS.to_string(),
    ]);
    argv.extend(
        sockets
            .iter()
            .map(|socket| socket.env_path.trim_start_matches('/').to_string()),
    );
    argv
}

/// Starts the relay for `sockets` in environment `id` and waits until it listens: at most until
/// `until` (the run's deadline, `TimedOut` then) or `bound` (`Slow` then), and not past a cancel.
/// `timeout_seconds` is the relay command's own timeout.
#[allow(clippy::too_many_arguments)]
pub(crate) fn start(
    provider: &Provider,
    id: &EnvironmentId,
    secret: &str,
    sockets: &[SocketBridge],
    timeout_seconds: u64,
    until: Option<Instant>,
    bound: Instant,
    cancelled: &dyn Fn() -> bool,
) -> Result<Bridges, Unstarted> {
    let request = ExecRequest {
        argv: relay_argv(secret, sockets),
        cwd: Some("/".into()),
        env: super::run::step_env("bridge", Default::default()),
        timeout_seconds,
        stdin: true,
    };
    let stop_at = until.map_or(bound, |until| until.min(bound));
    let over = || {
        if cancelled() {
            Unstarted::Cancelled
        } else if until.is_some_and(|until| Instant::now() >= until) {
            Unstarted::TimedOut
        } else {
            Unstarted::Slow
        }
    };
    let wait = stop_at.saturating_duration_since(Instant::now());
    let relay = match provider.start_within(id, &request, wait, cancelled) {
        Ok(relay) => Arc::new(relay),
        Err(_) if cancelled() || Instant::now() >= stop_at => return Err(over()),
        Err(error) => return Err(Unstarted::Provider("start", error)),
    };
    let (aliases, locals) = Aliases::new(sockets);
    let shared = Arc::new(Shared {
        relay: Arc::clone(&relay),
        locals,
        _aliases: aliases,
        connections: Mutex::new(HashMap::new()),
        last_open: AtomicU32::new(0),
        stopped: AtomicBool::new(false),
        ended: Mutex::new(None),
    });
    let (ready, listening) = mpsc::channel();
    let reader = std::thread::spawn({
        let shared = Arc::clone(&shared);
        move || shared.read(ready)
    });
    loop {
        match listening.recv_timeout(POLL) {
            Ok(()) => return Ok(Bridges { shared }),
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                // The relay ended before it listened: its exit code says where it couldn't.
                let _ = reader.join();
                if let Some(why) = *lock(&shared.ended) {
                    return Err(Unstarted::Broke(why));
                }
                drop(shared);
                return Err(match Arc::try_unwrap(relay) {
                    Ok(relay) => match relay.wait() {
                        Ok(code) => Unstarted::Ended(Some(code)),
                        Err(error) => Unstarted::Provider("run", error),
                    },
                    Err(_) => Unstarted::Ended(None),
                });
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
        if cancelled() || Instant::now() >= stop_at {
            let _ = relay.cancel();
            shared.stopped.store(true, Ordering::SeqCst);
            return Err(over());
        }
    }
}

/// Short links, in a folder of eevee's own in `/tmp` (mode 0700, a random name), to each
/// `local_path` too long for a socket's address (about 104 bytes on macOS, 108 on Linux), so
/// eevee connects to it whatever its length, and whatever `TMPDIR` is. The folder is removed
/// when dropped. A path that fits is connected to as it is.
struct Aliases(Option<PathBuf>);

impl Aliases {
    /// The links for `sockets`, and the path to connect to for each. A link that can't be made
    /// leaves its `local_path`, which then fails to connect, as a refused connection does.
    fn new(sockets: &[SocketBridge]) -> (Aliases, Vec<PathBuf>) {
        use std::os::unix::net::SocketAddr;
        let mut aliases = Aliases(None);
        let mut paths = Vec::new();
        for (index, socket) in sockets.iter().enumerate() {
            let local = &socket.local_path;
            if SocketAddr::from_pathname(local).is_ok() {
                paths.push(local.clone());
                continue;
            }
            let folder = match &aliases.0 {
                Some(folder) => Some(folder.clone()),
                None => Aliases::folder(),
            };
            aliases.0 = folder.clone();
            let link = folder.map(|folder| folder.join(index.to_string()));
            match link {
                Some(link) if std::os::unix::fs::symlink(local, &link).is_ok() => paths.push(link),
                _ => paths.push(local.clone()),
            }
        }
        (aliases, paths)
    }

    /// A new folder of eevee's own, `/tmp/eevee-bridge-<random>`, only this user may use.
    fn folder() -> Option<PathBuf> {
        use std::io::Read;
        use std::os::unix::fs::DirBuilderExt;
        let mut bytes = [0u8; 8];
        std::fs::File::open("/dev/urandom")
            .and_then(|mut random| random.read_exact(&mut bytes))
            .ok()?;
        let name: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
        let folder = PathBuf::from(format!("/tmp/eevee-bridge-{name}"));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&folder)
            .ok()?;
        Some(folder)
    }
}

impl Drop for Aliases {
    fn drop(&mut self) {
        if let Some(folder) = &self.0 {
            let _ = std::fs::remove_dir_all(folder);
        }
    }
}

impl Bridges {
    /// Why the bridges ended on their own, if they have; they go on otherwise.
    pub(crate) fn ended(&self) -> Option<&'static str> {
        *lock(&self.shared.ended)
    }

    /// Stops the bridges: closes every connection on this machine and cancels the relay. Says
    /// why they had ended before, if they had.
    pub(crate) fn stop(&self) -> Option<&'static str> {
        self.shared.stop();
        *lock(&self.shared.ended)
    }
}

impl Drop for Bridges {
    fn drop(&mut self) {
        self.shared.stop();
    }
}

impl Shared {
    fn stopped(&self) -> bool {
        self.stopped.load(Ordering::SeqCst)
    }

    fn stop(&self) {
        if self.stopped.swap(true, Ordering::SeqCst) {
            return;
        }
        let connections: Vec<_> = lock(&self.connections).drain().map(|(_, c)| c).collect();
        for connection in connections {
            connection.shut();
        }
        let _ = self.relay.cancel();
    }

    /// Ends every bridge, for `why`, unless they were stopped first.
    fn end(&self, why: &'static str) {
        if !self.stopped() {
            lock(&self.ended).get_or_insert(why);
            self.stop();
        }
    }

    /// Sends one frame to the relay; a frame that can't go out ends the bridges.
    fn send(&self, id: u32, kind: u8, payload: &[u8]) {
        if self.stopped() {
            return;
        }
        let mut frame = Vec::with_capacity(HEADER + payload.len());
        frame.extend(id.to_be_bytes());
        frame.push(kind);
        frame.extend((payload.len() as u32).to_be_bytes());
        frame.extend(payload);
        if self
            .relay
            .write_stdin(&frame, false, &|| self.stopped())
            .is_err()
        {
            self.end("eevee couldn't send its relay a frame");
        }
    }

    /// Reads the relay's frames until its command ends, sending `ready` at its ready frame.
    fn read(self: Arc<Self>, ready: mpsc::Sender<()>) {
        let mut ready = Some(ready);
        let mut pending: Vec<u8> = Vec::new();
        while let Some((stream, data)) = self.relay.next() {
            // Its stderr, and anything once stopped, is dropped unread.
            if stream != Stream::Stdout || self.stopped() {
                continue;
            }
            pending.extend(data);
            let mut at = 0;
            while pending.len() - at >= HEADER {
                let header = &pending[at..at + HEADER];
                let id = u32::from_be_bytes(header[..4].try_into().expect("4 bytes"));
                let kind = header[4];
                let len = u32::from_be_bytes(header[5..].try_into().expect("4 bytes")) as usize;
                if len > MAX_FRAME {
                    self.end("its relay sent a frame over 64 KiB");
                    break;
                }
                if pending.len() - at < HEADER + len {
                    break;
                }
                let payload = pending[at + HEADER..at + HEADER + len].to_vec();
                at += HEADER + len;
                let handled = match (kind, ready.is_some()) {
                    (READY, true) if id == 0 && payload.is_empty() => {
                        let _ = ready.take().expect("not ready yet").send(());
                        Ok(())
                    }
                    (_, true) | (READY, false) => Err(()),
                    (_, false) => self.handle(id, kind, payload),
                };
                if handled.is_err() {
                    self.end("its relay sent something that isn't the bridge's protocol");
                    break;
                }
            }
            pending.drain(..at.min(pending.len()));
        }
        // Before ready, `start` reads the relay's exit code, which a cancel would replace.
        if ready.is_none() {
            self.end("its relay ended");
        }
    }

    /// One frame from the relay, once it listens; `Err` when it breaks the protocol.
    fn handle(self: &Arc<Self>, id: u32, kind: u8, payload: Vec<u8>) -> Result<(), ()> {
        let connection = lock(&self.connections).get(&id).cloned();
        match kind {
            OPEN => {
                let index = u32::from_be_bytes(payload.try_into().map_err(|_| ())?) as usize;
                let local = self.locals.get(index).ok_or(())?.clone();
                // Ids count up and are never reused, so no id names two connections.
                if id <= self.last_open.load(Ordering::SeqCst) {
                    return Err(());
                }
                self.last_open.store(id, Ordering::SeqCst);
                let mut connections = lock(&self.connections);
                // As the relay counts them: one whose close went both ways is over for it,
                // though this end may still be writing what it sent before. (The list's lock
                // is taken before a connection's, never after.)
                let open = (connections.values())
                    .filter(|connection| {
                        let state = connection.lock();
                        !(state.sent_close && state.relay_closed)
                    })
                    .count();
                if open >= MAX_CONNECTIONS {
                    drop(connections);
                    self.send(id, CLOSE, ABORT);
                    return Ok(());
                }
                let connection = Arc::new(Connection {
                    id,
                    state: Mutex::new(State {
                        credit: WINDOW,
                        ..State::default()
                    }),
                    changed: Condvar::new(),
                });
                connections.insert(id, Arc::clone(&connection));
                drop(connections);
                let shared = Arc::clone(self);
                std::thread::spawn(move || shared.to_relay(&connection, local));
            }
            DATA => {
                let Some(connection) = connection else {
                    return Ok(());
                };
                if payload.is_empty() {
                    return Err(());
                }
                let mut state = connection.lock();
                if state.relay_closed || state.aborted {
                    return Ok(());
                }
                if state.queued + payload.len() > WINDOW {
                    return Err(());
                }
                state.queued += payload.len();
                state.queue.push_back(payload);
                connection.changed.notify_all();
            }
            CLOSE => match (connection, payload.as_slice()) {
                (_, payload) if payload.len() > 1 || (payload.len() == 1 && payload != ABORT) => {
                    return Err(());
                }
                (None, _) => {}
                (Some(connection), []) => {
                    connection.lock().relay_closed = true;
                    connection.changed.notify_all();
                }
                (Some(connection), _) => self.abort(&connection, false),
            },
            WINDOW_KIND => {
                let more = u32::from_be_bytes(payload.try_into().map_err(|_| ())?) as usize;
                let Some(connection) = connection else {
                    return Ok(());
                };
                let mut state = connection.lock();
                state.credit += more;
                if state.credit > WINDOW {
                    return Err(());
                }
                connection.changed.notify_all();
            }
            _ => return Err(()),
        }
        Ok(())
    }

    /// Connects to `local`, then carries what it sends to the relay, as the relay's window
    /// allows, and starts carrying the relay's data back to it.
    fn to_relay(self: Arc<Self>, connection: &Arc<Connection>, local: PathBuf) {
        let (mut reader, writer) = match UnixStream::connect(&local)
            .and_then(|stream| Ok((stream.try_clone()?, stream.try_clone()?, stream)))
        {
            Ok((reader, writer, stream)) => {
                let mut state = connection.lock();
                if state.aborted || self.stopped() {
                    let _ = stream.shutdown(Shutdown::Both);
                    return;
                }
                state.stream = Some(stream);
                (reader, writer)
            }
            Err(_) => return self.abort(connection, true),
        };
        std::thread::spawn({
            let (shared, connection) = (Arc::clone(&self), Arc::clone(connection));
            move || shared.from_relay(&connection, writer)
        });
        let mut buffer = vec![0; MAX_FRAME];
        loop {
            let allowed = {
                let mut state = connection.lock();
                while state.credit == 0 && !state.aborted && !self.stopped() {
                    state = connection
                        .changed
                        .wait(state)
                        .unwrap_or_else(|e| e.into_inner());
                }
                if state.aborted || self.stopped() {
                    return;
                }
                state.credit.min(MAX_FRAME)
            };
            match reader.read(&mut buffer[..allowed]) {
                Ok(0) => {
                    // Marked before it goes, so the relay's next open never finds it unmarked.
                    connection.lock().sent_close = true;
                    self.send(connection.id, CLOSE, &[]);
                    return self.forget_if_done(connection);
                }
                Ok(n) => {
                    connection.lock().credit -= n;
                    self.send(connection.id, DATA, &buffer[..n]);
                }
                Err(e) if e.kind() == IoErrorKind::Interrupted => {}
                Err(_) => return self.abort(connection, true),
            }
        }
    }

    /// Writes the relay's data for `connection` to `writer` as it comes, acknowledging each
    /// chunk once written, and closes its writing side once the relay sends no more.
    fn from_relay(self: Arc<Self>, connection: &Arc<Connection>, mut writer: UnixStream) {
        loop {
            let chunk = {
                let mut state = connection.lock();
                while state.queue.is_empty()
                    && !state.relay_closed
                    && !state.aborted
                    && !self.stopped()
                {
                    state = connection
                        .changed
                        .wait(state)
                        .unwrap_or_else(|e| e.into_inner());
                }
                if state.aborted || self.stopped() {
                    return;
                }
                match state.queue.pop_front() {
                    Some(chunk) => {
                        state.queued -= chunk.len();
                        chunk
                    }
                    None => {
                        let _ = writer.shutdown(Shutdown::Write);
                        state.written = true;
                        drop(state);
                        return self.forget_if_done(connection);
                    }
                }
            };
            if writer.write_all(&chunk).is_err() {
                return self.abort(connection, true);
            }
            self.send(
                connection.id,
                WINDOW_KIND,
                &(chunk.len() as u32).to_be_bytes(),
            );
        }
    }

    /// Forgets `connection` once close went both ways and everything is written.
    fn forget_if_done(&self, connection: &Connection) {
        let done = {
            let state = connection.lock();
            state.sent_close && state.written
        };
        if done {
            self.forget(connection);
        }
    }

    /// Takes `connection` out of the open connections: only itself, never another under its id.
    fn forget(&self, connection: &Connection) {
        let mut connections = lock(&self.connections);
        if connections
            .get(&connection.id)
            .is_some_and(|open| std::ptr::eq(Arc::as_ptr(open), connection))
        {
            connections.remove(&connection.id);
        }
    }

    /// Ends `connection` at once, telling the relay so when `tell`.
    fn abort(&self, connection: &Connection, tell: bool) {
        if connection.lock().aborted {
            return;
        }
        connection.shut();
        self.forget(connection);
        if tell {
            self.send(connection.id, CLOSE, ABORT);
        }
    }
}

impl Connection {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Marks it aborted and shuts its socket, which wakes its threads.
    fn shut(&self) {
        let mut state = self.lock();
        state.aborted = true;
        if let Some(stream) = &state.stream {
            let _ = stream.shutdown(Shutdown::Both);
        }
        self.changed.notify_all();
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_relay_runs_without_the_login_and_with_paths_relative_to_the_root() {
        let argv = relay_argv(
            "CLAUDE_CODE_OAUTH_TOKEN",
            &[SocketBridge {
                env_path: "/tmp/a.sock".into(),
                local_path: "/here/a.sock".into(),
            }],
        );
        assert_eq!(
            argv[..5],
            [
                "sh",
                "-c",
                super::super::run::UNSET,
                "sh",
                "CLAUDE_CODE_OAUTH_TOKEN"
            ]
        );
        assert_eq!(argv[5..7], ["perl", "-e"]);
        assert_eq!(argv[8..], ["--", "65536", "262144", "32", "tmp/a.sock"]);
        assert!(!argv.iter().any(|arg| arg.contains("/here/")));
    }
}
