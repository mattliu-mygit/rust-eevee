//! Bringing a session's save back from its environment in chunks, so one command's output never
//! has to carry the whole session.
//!
//! A save's redaction ([`REDACT_SCRIPT`](super::redact::REDACT_SCRIPT), reading the CLI's
//! session whole) can print hundreds of MiB, and a provider may lose part of one command's
//! output that large (CoreWeave did, in 3 of 8 saves of 64 to 128 MiB). So for a save the
//! redaction prints its [`Form::Raw`](super::redact::Form::Raw) output into a file of eevee's in
//! a folder only root can open, compressed with `gzip -1` ([`STAGE`]), and eevee reads that file
//! back in chunks of [`CHUNK`] bytes, each the output of a short command of its own
//! ([`CHUNK_SCRIPT`]), then removes the folder. The redaction itself is unchanged: the same
//! values replaced, the same refusals, the same exit codes, and nothing printed when it fails.
//!
//! Only that file is read, and only by commands eevee runs as root: never a `get`, and never a
//! file the agent could write. The output goes back in base64, as the contract lets a provider
//! carry output as text (`docs/contract.md`'s `exec/output`).
//!
//! Integrity: the staging step prints the file's size and SHA-256, hashed as `gzip` wrote it;
//! each chunk comes with its own SHA-256, and a chunk whose bytes or length don't match, or whose
//! command the provider failed with a passing error (`no_response`, `quota`), is read again, up
//! to 3 more times with eevee's backoff (each chunk is the same bytes of the same file, so a read
//! again is safe). The chunks together must then match the whole file's hash, else the save
//! fails: there is nothing to read again that would differ. A staged file that fits one chunk
//! comes back in the staging step's own output, the folder removed there, so a small session
//! costs one command, as before.

use std::io::Read;
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use eevee_sandbox::error::Error as SandboxError;
use flate2::read::GzDecoder;
use sha2::{Digest, Sha256};

use super::run::Command;

/// The most one chunk holds: 16 MiB of the compressed file, about 21 MiB of output in base64.
pub(crate) const CHUNK: u64 = 16 * 1024 * 1024;

/// Runs the redaction (`$3` on) from `/` into the file `$1/staged`, the folder `$1` (relative to
/// `/`, under `tmp`) made afresh for it, readable only by root: the redaction's output through
/// `gzip -1`, with its SHA-256 taken from the same stream. When the redaction exits other than
/// 0, it prints what the redaction printed, removes the folder, and exits with the redaction's
/// code. Otherwise it prints `inline <size> <sha256>` and then the file in base64, removing the
/// folder, when the file holds at most `$2` bytes, else `staged <size> <sha256>`, leaving the
/// file for [`CHUNK_SCRIPT`]. It exits 125, printing nothing, when the image lacks a tool it
/// uses or the folder can't be made, as when something else holds its path.
pub(crate) const STAGE: &str = r#"d=$1 c=$2; shift 2
for t in gzip tee sha256sum base64 wc cut cat rm mkdir; do command -v "$t" >/dev/null || exit 125; done
mkdir -p tmp && rm -rf "$d" && mkdir -m 700 "$d" || exit 125
{ "$@"; echo $? >"$d/code"; } | gzip -1 | tee "$d/staged" | sha256sum >"$d/sum"
r=$(cat "$d/code") || r=125
if [ "$r" != 0 ]; then gzip -dc <"$d/staged"; rm -rf "$d"; exit "$r"; fi
s=$(wc -c <"$d/staged") && h=$(cut -c1-64 "$d/sum") || { rm -rf "$d"; exit 125; }
s=$((s))
if [ "$s" -le "$c" ]; then echo "inline $s $h"; base64 <"$d/staged"; rm -rf "$d"; else echo "staged $s $h"; fi"#;

/// Prints the SHA-256 of bytes `[$2, $2 + $3)` of the file `$1` (relative to `/`) on a line, then
/// those bytes in base64; exits 125 when the file isn't there.
pub(crate) const CHUNK_SCRIPT: &str = r#"f=$1 o=$2 n=$3
[ -f "$f" ] || exit 125
h=$(tail -c +$((o + 1)) "$f" | head -c "$n" | sha256sum) || exit 125
echo "${h%% *}"
tail -c +$((o + 1)) "$f" | head -c "$n" | base64"#;

/// How a step ended and what it printed on stdout, or the provider's error at the step it
/// failed at (`start`, `run`, ...).
pub(crate) type Ran = Result<(Command, Vec<u8>), (&'static str, SandboxError)>;

/// Runs one of eevee's own steps: its name ([`super::run::STEP_VAR`]) and its argv.
type Run<'a> = dyn FnMut(&'static str, Vec<String>) -> Ran + 'a;

/// Why reading the staged output back failed.
#[derive(Debug)]
pub(crate) enum Failed {
    /// The provider failed a step's command: the step (`start`, `run`, ...) and its error.
    Provider(&'static str, SandboxError),
    /// What came back doesn't match its hash, or can't be read: why, never what it held.
    Damaged(String),
    /// The staging step ended without a staged file, as the redaction's failures do, with what
    /// it printed; or a step ran past its time or was cancelled.
    Ended(Command, Vec<u8>),
}

/// How [`fetch`] runs a step and waits between tries.
pub(crate) struct Steps<'a> {
    /// Runs one of eevee's own steps from `/`, with its own step timeout, and returns how it
    /// ended and its stdout.
    pub run: &'a mut Run<'a>,
    /// How long to wait before try `n + 1` (counting from 0) after `failed`; `None` when it
    /// isn't tried again.
    pub wait: &'a dyn Fn(&Failed, u32) -> Option<Duration>,
    /// Waits that long, returning false when the run was cancelled meanwhile.
    pub sleep: &'a dyn Fn(Duration) -> bool,
}

/// Runs the redaction `redact` (a [`Form::Raw`](super::redact::Form::Raw) command line) through
/// [`STAGE`] in the folder `<folder>-<n>` (relative to `/`) for its `n`th try, brings the staged
/// file back in chunks of at most `chunk` bytes, and returns what the redaction printed,
/// decompressed, reading at most `limit` bytes of it. Every try's folder is removed, by the
/// staging step when it exited, else by one step at the end, whose failure is ignored; a folder
/// that step misses, as one a try whose answer was lost makes later, stays, readable only by
/// root, until the environment is deleted.
pub(crate) fn fetch(
    redact: Vec<String>,
    folder: &str,
    chunk: u64,
    limit: u64,
    steps: Steps<'_>,
) -> Result<Vec<u8>, Failed> {
    let Steps { run, wait, sleep } = steps;
    // Each try stages in a folder of its own: a try whose answer was lost may still be running.
    let mut folders: Vec<String> = Vec::new();
    let staged = tried(wait, sleep, || {
        let folder = format!("{folder}-{}", folders.len() + 1);
        folders.push(folder.clone());
        let mut stage: Vec<String> = ["sh", "-c", STAGE, "sh", &folder, &chunk.to_string()]
            .map(String::from)
            .to_vec();
        stage.extend(redact.iter().cloned());
        match run("redact", stage) {
            Ok((Command::Exited(0), out)) => staged(&out),
            Ok((command, out)) => Err(Failed::Ended(command, out)),
            Err((step, error)) => Err(Failed::Provider(step, error)),
        }
    });
    let compressed = match staged {
        Ok(Staged::Inline(bytes)) => {
            // The last try removed its own folder.
            folders.pop();
            remove(run, &folders);
            bytes
        }
        Ok(Staged::Kept { size, sha256 }) => {
            let file = format!("{}/staged", folders[folders.len() - 1]);
            let read = chunks(run, wait, sleep, &file, size, chunk).and_then(|bytes| {
                match hex(&Sha256::digest(&bytes)) == sha256 {
                    true => Ok(bytes),
                    false => Err(Failed::Damaged(
                        "its chunks together don't match the staged file's SHA-256".into(),
                    )),
                }
            });
            remove(run, &folders);
            read?
        }
        Err(failed) => {
            // A staging step that exited removed its own folder; one stopped, or whose answer
            // was lost, may not have.
            if matches!(failed, Failed::Ended(Command::Exited(_), _)) {
                folders.pop();
            }
            remove(run, &folders);
            return Err(failed);
        }
    };
    let mut out = Vec::new();
    (GzDecoder::new(compressed.as_slice()).take(limit.saturating_add(1)))
        .read_to_end(&mut out)
        .map_err(|e| Failed::Damaged(format!("the staged file isn't gzip: {e}")))?;
    if out.len() as u64 > limit {
        return Err(Failed::Damaged(format!(
            "the staged file holds over {limit} bytes once decompressed"
        )));
    }
    Ok(out)
}

/// What the staging step said.
enum Staged {
    /// The file, which fit one chunk, its hash checked.
    Inline(Vec<u8>),
    /// The file is there, `size` bytes long, with this SHA-256 in lowercase hex.
    Kept { size: u64, sha256: String },
}

/// Reads the staging step's output: its line, and the file when inline.
fn staged(out: &[u8]) -> Result<Staged, Failed> {
    let damaged = || Failed::Damaged("the staging step printed something unexpected".into());
    let end = out.iter().position(|b| *b == b'\n').ok_or_else(damaged)?;
    let line = std::str::from_utf8(&out[..end]).map_err(|_| damaged())?;
    let (how, size, sha256) = match line.split(' ').collect::<Vec<_>>()[..] {
        [how, size, sha256] => (how, size, sha256),
        _ => return Err(damaged()),
    };
    let size: u64 = size.parse().map_err(|_| damaged())?;
    if sha256.len() != 64 || !sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(damaged());
    }
    let sha256 = sha256.to_ascii_lowercase();
    match how {
        "inline" => {
            let bytes = decode(&out[end + 1..])
                .ok_or_else(|| Failed::Damaged("the staged file came back unreadable".into()))?;
            checked(bytes, size, &sha256, "the staged file").map(Staged::Inline)
        }
        "staged" => Ok(Staged::Kept { size, sha256 }),
        _ => Err(damaged()),
    }
}

/// Reads the `size` bytes of `file` in chunks of `chunk`, each tried again as [`tried`] says.
fn chunks(
    run: &mut Run<'_>,
    wait: &dyn Fn(&Failed, u32) -> Option<Duration>,
    sleep: &dyn Fn(Duration) -> bool,
    file: &str,
    size: u64,
    chunk: u64,
) -> Result<Vec<u8>, Failed> {
    let mut bytes = Vec::with_capacity(usize::try_from(size).unwrap_or(0));
    let mut at = 0;
    while at < size {
        let length = chunk.min(size - at);
        let argv: Vec<String> = ["sh", "-c", CHUNK_SCRIPT, "sh", file]
            .into_iter()
            .map(String::from)
            .chain([at.to_string(), length.to_string()])
            .collect();
        let read = tried(wait, sleep, || match run("read-staged", argv.clone()) {
            Ok((Command::Exited(0), out)) => {
                let damaged = || {
                    Failed::Damaged(format!(
                        "the staged file's chunk at {at} came back unreadable"
                    ))
                };
                let end = out.iter().position(|b| *b == b'\n').ok_or_else(damaged)?;
                let sha256 = std::str::from_utf8(&out[..end]).map_err(|_| damaged())?;
                let read = decode(&out[end + 1..]).ok_or_else(damaged)?;
                checked(
                    read,
                    length,
                    sha256,
                    &format!("the staged file's chunk at {at}"),
                )
            }
            Ok((Command::Exited(code), _)) => Err(Failed::Damaged(format!(
                "reading the staged file's chunk at {at} exited {code}"
            ))),
            Ok((command, out)) => Err(Failed::Ended(command, out)),
            Err((step, error)) => Err(Failed::Provider(step, error)),
        })?;
        bytes.extend(read);
        at += length;
    }
    Ok(bytes)
}

/// `bytes` when they are `size` long and hash to `sha256`, else `Damaged`, naming `what`.
fn checked(bytes: Vec<u8>, size: u64, sha256: &str, what: &str) -> Result<Vec<u8>, Failed> {
    if bytes.len() as u64 != size {
        return Err(Failed::Damaged(format!(
            "{what} came back {} bytes long; it is {size}",
            bytes.len()
        )));
    }
    match hex(&Sha256::digest(&bytes)) == sha256 {
        true => Ok(bytes),
        false => Err(Failed::Damaged(format!("{what} doesn't match its SHA-256"))),
    }
}

/// Runs `attempt` until it succeeds, or `wait` says not to try again, sleeping between tries; a
/// cancel during a sleep ends it `Cancelled`.
fn tried<T>(
    wait: &dyn Fn(&Failed, u32) -> Option<Duration>,
    sleep: &dyn Fn(Duration) -> bool,
    mut attempt: impl FnMut() -> Result<T, Failed>,
) -> Result<T, Failed> {
    let mut n = 0;
    loop {
        let failed = match attempt() {
            Ok(done) => return Ok(done),
            Err(failed) => failed,
        };
        let Some(pause) = wait(&failed, n) else {
            return Err(failed);
        };
        if !sleep(pause) {
            return Err(Failed::Ended(Command::Cancelled, Vec::new()));
        }
        n += 1;
    }
}

/// Removes `folders` there, ignoring a failure.
fn remove(run: &mut Run<'_>, folders: &[String]) {
    if folders.is_empty() {
        return;
    }
    let mut argv: Vec<String> = ["rm", "-rf", "--"].map(String::from).to_vec();
    argv.extend(folders.iter().cloned());
    let _ = run("remove-staged", argv);
}

/// `text` in base64, lines split anywhere, decoded.
fn decode(text: &[u8]) -> Option<Vec<u8>> {
    let text: Vec<u8> = text
        .iter()
        .copied()
        .filter(|b| !b.is_ascii_whitespace())
        .collect();
    BASE64.decode(text).ok()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};
    use std::path::{Path, PathBuf};

    use eevee_sandbox::error::ErrorKind;

    use super::*;
    use crate::provider::redact::{Form, redact_command, redacted};
    use eevee_os::spawn::Spawn;

    /// A folder holding a session tree, `sessions/`, of files that don't compress, so the staged
    /// file is a few KiB.
    fn root(name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!("eevee-staged-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(path.join("sessions/a")).unwrap();
        let mut state: u64 = 7;
        let mut noise = |n: usize| -> Vec<u8> {
            (0..n)
                .map(|_| {
                    state = state
                        .wrapping_mul(6364136223846793005)
                        .wrapping_add(1442695040888963407);
                    (state >> 56) as u8
                })
                .collect()
        };
        std::fs::write(path.join("sessions/a/one.jsonl"), noise(3000)).unwrap();
        std::fs::write(path.join("sessions/two.db"), noise(5000)).unwrap();
        path
    }

    /// Runs `argv` in `root` as a step would, with the secret `CRED` set to `secret`.
    fn local(root: &Path, secret: &str, argv: Vec<String>) -> (Command, Vec<u8>) {
        let output = std::process::Command::new(&argv[0])
            .args(&argv[1..])
            .env_clear()
            .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
            .env("CRED", secret)
            .current_dir(root)
            .output_locked()
            .unwrap();
        (
            Command::Exited(output.status.code().unwrap()),
            output.stdout,
        )
    }

    /// What a run of [`fetch`] in `root` saw: its result and each step's argv.
    struct Fetch {
        result: Result<Vec<u8>, Failed>,
        argvs: Vec<Vec<String>>,
        waits: u32,
    }

    /// [`fetch`] of `root`'s session in chunks of `chunk`, each step through `fault` first,
    /// which may answer it instead (`Some`), given the step's argv and how many ran before.
    fn fetch_in(
        root: &Path,
        secret: &str,
        chunk: u64,
        fault: &dyn Fn(&[String], usize) -> Option<Ran>,
    ) -> Fetch {
        let argvs = RefCell::new(Vec::new());
        let waits = Cell::new(0);
        let mut run = |_: &'static str, argv: Vec<String>| {
            let before = argvs.borrow().len();
            argvs.borrow_mut().push(argv.clone());
            match fault(&argv, before) {
                Some(answer) => answer,
                None => Ok(local(root, secret, argv)),
            }
        };
        let wait = |failed: &Failed, n: u32| match failed {
            Failed::Ended(..) => None,
            _ => (n < 3).then_some(Duration::ZERO),
        };
        let sleep = |_| {
            waits.set(waits.get() + 1);
            true
        };
        let redact = redact_command(Form::Raw, "CRED", "", &["sessions"], &[]);
        let result = fetch(
            redact,
            "tmp/eevee-save-test",
            chunk,
            1 << 20,
            Steps {
                run: &mut run,
                wait: &wait,
                sleep: &sleep,
            },
        );
        Fetch {
            result,
            argvs: argvs.into_inner(),
            waits: waits.get(),
        }
    }

    fn clean(_: &[String], _: usize) -> Option<Ran> {
        None
    }

    /// The offset each chunk step read, in order.
    fn offsets(argvs: &[Vec<String>]) -> Vec<u64> {
        (argvs.iter())
            .filter(|argv| argv.get(2).map(String::as_str) == Some(CHUNK_SCRIPT))
            .map(|argv| argv[5].parse().unwrap())
            .collect()
    }

    /// The staged file's size, which a fetch with chunks that big brings back inline.
    fn staged_size(root: &Path) -> u64 {
        let (_, out) = local(
            root,
            "",
            [
                vec![
                    "sh".into(),
                    "-c".into(),
                    STAGE.into(),
                    "sh".into(),
                    "tmp/size".into(),
                    "0".into(),
                ],
                redact_command(Form::Raw, "CRED", "", &["sessions"], &[]),
            ]
            .concat(),
        );
        let line = String::from_utf8(out).unwrap();
        let _ = std::fs::remove_dir_all(root.join("tmp/size"));
        line.split(' ').nth(1).unwrap().trim().parse().unwrap()
    }

    fn assert_removed(root: &Path) {
        let left: Vec<_> = std::fs::read_dir(root.join("tmp"))
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .collect();
        assert!(left.is_empty(), "the staging folder is removed: {left:?}");
    }

    #[test]
    fn every_chunk_size_around_the_file_reads_back_the_same() {
        let root = root("sizes");
        let size = staged_size(&root);
        let (_, printed) = local(
            &root,
            "",
            redact_command(Form::Raw, "CRED", "", &["sessions"], &[]),
        );
        let whole = redacted(Form::Raw, &printed, 0, 1).unwrap();
        // Inline at the file's size and above, else in chunks: one byte short, an even split,
        // a remainder of one byte, and a chunk of a byte past half.
        for (chunk, expected) in [
            (size + 1, vec![]),
            (size, vec![]),
            (size - 1, vec![0, size - 1]),
            (size.div_ceil(2), vec![0, size.div_ceil(2)]),
            (
                (size - 1) / 2,
                vec![0, (size - 1) / 2, size - 1 - ((size - 1) % 2)],
            ),
        ] {
            let fetched = fetch_in(&root, "", chunk, &clean);
            let out = fetched
                .result
                .unwrap_or_else(|e| panic!("chunk {chunk}: {e:?}"));
            assert_eq!(
                redacted(Form::Raw, &out, 0, 1).unwrap(),
                whole,
                "chunk {chunk}"
            );
            let offsets = offsets(&fetched.argvs);
            assert_eq!(
                offsets[..offsets.len().min(2)],
                expected[..expected.len().min(2)],
                "chunk {chunk}"
            );
            if expected.is_empty() {
                assert_eq!(
                    fetched.argvs.len(),
                    1,
                    "inline: one step, which removes its folder"
                );
            } else {
                let chunks = size.div_ceil(chunk) as usize;
                assert_eq!(offsets.len(), chunks, "chunk {chunk}");
                assert_eq!(fetched.argvs.last().unwrap()[..3], ["rm", "-rf", "--"]);
            }
            assert_eq!(fetched.waits, 0);
            assert_removed(&root);
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_chunk_lost_or_damaged_once_is_read_again() {
        let root = root("again");
        let size = staged_size(&root);
        let chunk = size.div_ceil(3);
        let (_, printed) = local(
            &root,
            "",
            redact_command(Form::Raw, "CRED", "", &["sessions"], &[]),
        );
        let whole = redacted(Form::Raw, &printed, 0, 1).unwrap();
        let second = |argv: &[String]| offsets(&[argv.to_vec()]) == [chunk];
        let lost = |argv: &[String], _: usize| -> Option<Ran> {
            second(argv).then(|| {
                Err((
                    "run",
                    SandboxError {
                        kind: ErrorKind::NoResponse,
                        message: "output was lost in transit".into(),
                        retry_after_seconds: None,
                    },
                ))
            })
        };
        // Lost once: the first read of the second chunk only.
        let tried = Cell::new(false);
        let once = |argv: &[String], n: usize| match tried.get() {
            false => {
                let answer = lost(argv, n);
                tried.set(answer.is_some());
                answer
            }
            true => None,
        };
        let fetched = fetch_in(&root, "", chunk, &once);
        assert_eq!(
            redacted(Form::Raw, &fetched.result.unwrap(), 0, 1).unwrap(),
            whole
        );
        assert_eq!(offsets(&fetched.argvs), [0, chunk, chunk, 2 * chunk]);
        assert_eq!(fetched.waits, 1);
        assert_removed(&root);

        // Damaged once: a byte of the second chunk's base64 changed, then cut short.
        for damage in [
            (|out: &mut Vec<u8>| {
                let at = out.iter().position(|b| *b == b'\n').unwrap() + 2;
                out[at] = if out[at] == b'A' { b'B' } else { b'A' };
            }) as fn(&mut Vec<u8>),
            |out: &mut Vec<u8>| out.truncate(out.len() - 8),
        ] {
            let tried = Cell::new(false);
            let fetched = fetch_in(&root, "", chunk, &|argv, _| {
                if tried.get() || !second(argv) {
                    return None;
                }
                tried.set(true);
                let (command, mut out) = local(&root, "", argv.to_vec());
                damage(&mut out);
                Some(Ok((command, out)))
            });
            assert_eq!(
                redacted(Form::Raw, &fetched.result.unwrap(), 0, 1).unwrap(),
                whole
            );
            assert_eq!(offsets(&fetched.argvs), [0, chunk, chunk, 2 * chunk]);
            assert_removed(&root);
        }

        // A file that came back inline, damaged once: the staging step runs again.
        let tried = Cell::new(false);
        let fetched = fetch_in(&root, "", size, &|argv, _| {
            if tried.get() {
                return None;
            }
            tried.set(true);
            let (command, mut out) = local(&root, "", argv.to_vec());
            out.truncate(out.len() - 8);
            Some(Ok((command, out)))
        });
        assert_eq!(
            redacted(Form::Raw, &fetched.result.unwrap(), 0, 1).unwrap(),
            whole
        );
        // Then the first try's folder is removed, in case it was still staging.
        assert_eq!(fetched.argvs.len(), 3);
        assert!(fetched.argvs[..2].iter().all(|argv| argv[2] == STAGE));
        assert_eq!(fetched.argvs[2][2..], ["--", "tmp/eevee-save-test-1"]);
        assert_removed(&root);

        // The staging step's answer lost once: it runs again, in a folder made afresh.
        let tried = Cell::new(false);
        let fetched = fetch_in(&root, "", chunk, &|argv, _| {
            if tried.get() {
                return None;
            }
            tried.set(true);
            let _ = local(&root, "", argv.to_vec());
            Some(Err((
                "run",
                SandboxError {
                    kind: ErrorKind::NoResponse,
                    message: "output was lost in transit".into(),
                    retry_after_seconds: None,
                },
            )))
        });
        assert_eq!(
            redacted(Form::Raw, &fetched.result.unwrap(), 0, 1).unwrap(),
            whole
        );
        assert_eq!(fetched.argvs[0][4], "tmp/eevee-save-test-1");
        assert_eq!(fetched.argvs[1][4], "tmp/eevee-save-test-2");
        assert_eq!(fetched.argvs[1][2], STAGE);
        assert_eq!(
            fetched.argvs.last().unwrap()[2..],
            ["--", "tmp/eevee-save-test-1", "tmp/eevee-save-test-2"]
        );
        assert_eq!(offsets(&fetched.argvs), [0, chunk, 2 * chunk]);
        assert_removed(&root);

        // Lost every time: three more tries, then the provider's error, the folder removed.
        let fetched = fetch_in(&root, "", chunk, &lost);
        assert!(
            matches!(fetched.result, Err(Failed::Provider("run", _))),
            "{:?}",
            fetched.result
        );
        assert_eq!(offsets(&fetched.argvs), [0, chunk, chunk, chunk, chunk]);
        assert_eq!(fetched.waits, 3);
        assert_removed(&root);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn chunks_that_dont_make_the_staged_files_hash_fail_closed() {
        // The staged file changes after the staging step hashed it: each chunk matches its own
        // hash, but not the whole file's, and nothing is read again.
        let root = root("whole");
        let chunk = staged_size(&root).div_ceil(2);
        let fetched = fetch_in(&root, "", chunk, &|argv, n| {
            if n == 1 {
                let file = root.join(&argv[4]);
                let mut bytes = std::fs::read(&file).unwrap();
                bytes[20] ^= 1;
                std::fs::write(&file, bytes).unwrap();
            }
            None
        });
        match fetched.result {
            Err(Failed::Damaged(why)) => assert!(
                why.contains("don't match the staged file's SHA-256"),
                "{why}"
            ),
            other => panic!("{other:?}"),
        }
        assert_eq!(offsets(&fetched.argvs), [0, chunk]);
        assert_eq!(fetched.waits, 0);
        assert_removed(&root);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_redaction_that_fails_stages_nothing_and_says_what_it_printed() {
        // The login's value in a session file: exit 3, nothing printed, nothing staged.
        let root = root("secret");
        std::fs::write(root.join("sessions/a/leak.jsonl"), "x secret-login-value y").unwrap();
        let fetched = fetch_in(&root, "secret-login-value", 64, &clean);
        assert!(
            matches!(&fetched.result, Err(Failed::Ended(Command::Exited(3), out)) if out.is_empty()),
            "{:?}",
            fetched.result
        );
        assert_eq!(fetched.argvs.len(), 1);
        assert_removed(&root);

        // A link: exit 1.
        std::fs::remove_file(root.join("sessions/a/leak.jsonl")).unwrap();
        std::os::unix::fs::symlink("/etc/hosts", root.join("sessions/link")).unwrap();
        let fetched = fetch_in(&root, "secret-login-value", 64, &clean);
        assert!(
            matches!(&fetched.result, Err(Failed::Ended(Command::Exited(1), _))),
            "{:?}",
            fetched.result
        );
        assert_removed(&root);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_staging_folder_that_cant_be_made_exits_125() {
        // Something other than a folder holds `tmp`.
        let root = root("blocked");
        std::fs::write(root.join("tmp"), "a file").unwrap();
        let fetched = fetch_in(&root, "", 64, &clean);
        assert!(
            matches!(&fetched.result, Err(Failed::Ended(Command::Exited(125), out)) if out.is_empty()),
            "{:?}",
            fetched.result
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}
