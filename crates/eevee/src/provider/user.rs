//! A session's agent on a provider runs as a user of its own ([`AGENT_ID`]), not as eevee's
//! steps' user, which must be root.
//!
//! The agent's output comes back only through the line redactor (`super::redact::REDACT_STREAM`),
//! which runs beside it in the environment. An agent running as the redactor's user could open
//! `/proc/<pid>/fd/1` of the redactor, or of any process holding the command's output, and write
//! past it. Linux lets a process open another's `/proc/<pid>/fd/*` only when it may trace that
//! process, which a process of another user, without capabilities, may not; it can't read
//! another user's `/proc/<pid>/environ` either. So the agent runs as uid and gid [`AGENT_ID`]
//! (no passwd entry needed), with no supplementary groups and no way to gain privileges
//! (`no_new_privs`, which turns off setuid programs such as `sudo` and file capabilities), and
//! eevee's own steps (the login, the redactors, the socket bridges' relay, the services, and the
//! before commands) stay root, out of its reach.
//!
//! [`AGENT_SETUP`] readies that before the agent starts, as one of eevee's steps read by its exit
//! code only: it refuses a session whose steps don't run as root, switches to the agent's user
//! ([`AS_AGENT`]) to check that the switch took and that the agent's user can't open the step's
//! own `/proc/<pid>/fd/1` for writing, then gives the agent's user the run's folders (its home
//! and login file, the workdir, the run's folder), the snapshot's folder, and the socket
//! bridges' sockets (`chown -R -h`, which changes a link itself, never what it points to). The
//! mounts keep their owners: one at a folder root's steps run programs from, such as
//! `/usr/local/bin`, would otherwise let the agent replace them. The check runs with the agent's
//! `PATH`, from `/`, where the agent's command finds its `perl` too, so both switch alike. A recursive `chown` takes about 5 s per 100,000 files on CoreWeave; making the folders
//! group-writable instead would walk the same files.
//!
//! A run (`run_once`) keeps running its CLI as the image's user: its output is read only once the
//! CLI has exited, through the redaction. An agent at `full` that sets out to can still get past
//! that (a process it leaves running can write into the redaction's output, as it can put its own
//! `perl` first on `PATH`), which reveals no more than disguising the login already does.

/// The uid and gid a session's agent runs as on a provider: not 0, and above the ids images give
/// their own users (1000 and up), so it owns nothing of the image's.
pub const AGENT_ID: u32 = 10001;

/// Runs `$ARGV[1]` on as the user and group `$ARGV[0]`, from root: with `setpriv` when an
/// absolute folder of the `PATH` has one (`--reuid --regid --clear-groups --no-new-privs`; a
/// relative folder could find another wherever it runs), else in Perl itself
/// (`setgroups`, `setgid`, `setuid`, then `prctl(PR_SET_NO_NEW_PRIVS)` by its syscall number on
/// x86-64 and arm64), checking each took. It first gives that user its stdout and stderr when
/// they are pipes (eevee's own, to the redactors), so the agent can open `/dev/stdout` and
/// `/dev/stderr`. It exits 126, running nothing, when it can't switch.
pub(crate) const AS_AGENT: &str = r#"use strict;
use POSIX ();
my $id = shift @ARGV;
exit 126 unless defined $id && $id =~ /\A[1-9][0-9]{0,9}\z/ && $id < 4294967295 && @ARGV;
for my $handle (\*STDOUT, \*STDERR) { chown $id, $id, $handle if -p $handle; }
for my $folder (split /:/, defined $ENV{PATH} ? $ENV{PATH} : '') {
  next unless $folder =~ m{\A/};
  my $setpriv = "$folder/setpriv";
  next unless -f $setpriv && -x _;
  exec { $setpriv } 'setpriv', "--reuid=$id", "--regid=$id", '--clear-groups',
    '--no-new-privs', '--', @ARGV;
  exit 126;
}
my $prctl = { x86_64 => 157, aarch64 => 167 }->{(POSIX::uname())[4]} or exit 126;
$) = "$id $id";
POSIX::setgid($id) or exit 126;
POSIX::setuid($id) or exit 126;
exit 126 unless $< == $id && $> == $id && "$(" eq "$id $id" && "$)" eq "$id $id";
exit 126 unless syscall($prctl, 38, 1, 0, 0, 0) == 0;
exec { $ARGV[0] } @ARGV;
exit 127;
"#;

/// Readies the agent's user, run from `/` as `sh -c AGENT_SETUP sh <secret> <id> <AS_AGENT>
/// <paths…>`, with the agent's `PATH`, without the login's variable `<secret>`: exits 25 when
/// there is no `id`, and 20 when it isn't root; switches to
/// the user `<id>` through [`AS_AGENT`] to run a check that exits 22 when its user, group, and
/// groups aren't `<id>` alone and 23 when it can open this step's `/proc/<pid>/fd/1`, the
/// provider's pipe, for writing, and exits 21 when the switch fails any other way; then gives
/// `<id>` every path (relative to `/`), recursively, never following a link, and exits 24 when
/// that fails. Exit 0 means the agent's user is ready and kept out of root's processes. It prints
/// nothing eevee reads.
pub(crate) const AGENT_SETUP: &str = r#"unset "$1"
id=$2 as=$3
shift 3
command -v id >/dev/null 2>&1 || exit 25
[ "$(id -u)" = 0 ] || exit 20
perl -e "$as" -- "$id" sh -c '
[ "$(id -u)" = "$1" ] && [ "$(id -g)" = "$1" ] && [ "$(id -G)" = "$1" ] || exit 22
if { true >>"/proc/$2/fd/1"; } 2>/dev/null; then exit 23; fi
exit 0' sh "$id" "$$" </dev/null >/dev/null 2>&1
checked=$?
case $checked in 0) ;; 22|23) exit $checked ;; *) exit 21 ;; esac
if [ $# -gt 0 ]; then chown -R -h "$id:$id" -- "$@" >/dev/null 2>&1 || exit 24; fi
exit 0
"#;

/// Stops every process of the user `$ARGV[0]`, run as root: kills each process `/proc` lists
/// whose real, effective, or saved uid (`Uid:` in its `status`, which a process can't hide as it
/// can its `/proc` folder's owner, by turning off dumping) is that user's, but zombies, until
/// none is left, for at most 2 seconds, then exits 0, or 1 when some are still left. Without
/// `/proc` (this machine's fake provider) it finds none. Run as any user but root, as a fake
/// provider's commands run, it stops nothing and exits 0: there it could kill only processes of
/// its own user, which are then its own and its callers', such as a test's run as that user.
pub(crate) const STOP_AGENT: &str = r#"use strict;
my ($id) = @ARGV;
exit 0 if $> != 0;
opendir(my $proc, '/proc') or exit 0;
for (1 .. 100) {
  rewinddir $proc;
  my @left;
  for my $pid (grep { /^\d+$/ && $_ != $$ } readdir $proc) {
    open(my $file, '<', "/proc/$pid/status") or next;
    my ($uids, $state) = ('', '');
    while (my $line = <$file>) {
      $uids = $1 if $line =~ /^Uid:\s+(\d+)\s+(\d+)\s+(\d+)/ && ($1 == $id || $2 == $id || $3 == $id);
      $state = $1 if $line =~ /^State:\s+(\S)/;
    }
    push @left, $pid if length $uids && $state ne 'Z';
  }
  exit 0 unless @left;
  kill 'KILL', @left;
  select undef, undef, undef, 0.02;
}
exit 1;
"#;

/// Checks, run as root from `/` as `sh -c APART_CHECK sh <id> <agent id> <AS_AGENT> [<other id>…]`
/// (the command [`apart_check`] or [`apart_check_among`] gives), that the
/// user and group `<id>`, a product's own user for commands it runs in an environment that holds
/// a login, such as the repository's code beside a review's agent, is kept apart from root's
/// processes and files, from eevee's agent user's, and from each other id's, such as the product's
/// users for its other commands there: exits 25 without `id`, 20 when not root,
/// 27 when `<id>` is 0, not a number, the agent's, or one of the others (or one of those isn't a
/// number); makes, in a folder of its own, a file of root's and one of the agent user's and of
/// each other id's, each mode 0600 in a folder of mode 0700, as eevee keeps a
/// run's login file (28 when it can't), and starts a process as the agent's user and as each
/// other id (29 when one doesn't run as its user); then, as `<id>` through [`AS_AGENT`], with the
/// files to try on its stdin (those and every file under eevee's runs' homes,
/// `/tmp/eevee-run-*/home`), exits 22
/// when its user, group, and groups aren't `<id>` alone, 23 when it can read this step's
/// `/proc/<pid>/environ`, which holds the variables the provider gives every command (a login
/// secret among them), 24 when it can read any other user's process's, and 26 when it can read
/// one of the files; 21 when the switch fails any other way. Exit 0 means none of that is
/// readable. It reads one byte of each at most and prints nothing.
pub(crate) const APART_CHECK: &str = r#"id=$1 agent=$2 as=$3
shift 3
command -v id >/dev/null 2>&1 || exit 25
[ "$(id -u)" = 0 ] || exit 20
case $id in ''|*[!0-9]*) exit 27 ;; esac
[ "$id" -ne 0 ] && [ "$id" -lt 4294967295 ] || exit 27
for other in "$agent" "$@"; do
  case $other in ''|*[!0-9]*) exit 27 ;; esac
  [ "$id" -ne "$other" ] || exit 27
done
canary=$(mktemp -d) || exit 28
held=
trap 'for h in $held; do kill "$h" 2>/dev/null; done; rm -rf "$canary"' EXIT
{ mkdir "$canary/root" && printf x >"$canary/root/file" && chmod 755 "$canary" &&
  chmod 700 "$canary/root" && chmod 600 "$canary/root/file"; } >/dev/null 2>&1 || exit 28
for other in "$agent" "$@"; do
  [ -d "$canary/$other" ] && continue
  { mkdir "$canary/$other" && printf x >"$canary/$other/file" && chmod 700 "$canary/$other" &&
    chmod 600 "$canary/$other/file" && chown -R "$other:$other" "$canary/$other"; } \
    >/dev/null 2>&1 || exit 28
  perl -e "$as" -- "$other" sleep 60 </dev/null >/dev/null 2>&1 &
  pid=$!
  held="$held $pid"
  if [ -d /proc/self ]; then
    i=0
    until [ "$(awk '/^Uid:/ {print $2; exit}' "/proc/$pid/status" 2>/dev/null)" = "$other" ]; do
      i=$((i + 1))
      [ "$i" -le 100 ] || exit 29
      sleep 0.05
    done
  fi
done
{ printf '%s\n' "$canary/root/file"
  for other in "$agent" "$@"; do printf '%s\n' "$canary/$other/file"; done
  for home in /tmp/eevee-run-*/home; do [ -d "$home" ] && find "$home" -type f 2>/dev/null; done
} | perl -e "$as" -- "$id" sh -c '
[ "$(id -u)" = "$1" ] && [ "$(id -g)" = "$1" ] && [ "$(id -G)" = "$1" ] || exit 22
if [ "$2" != 0 ] && head -c 1 "/proc/$2/environ" >/dev/null 2>&1; then exit 23; fi
for f in /proc/[0-9]*/environ; do
  p=${f#/proc/}; p=${p%/environ}
  u=$(awk "/^Uid:/ {print \$2; exit}" "/proc/$p/status" 2>/dev/null) || continue
  [ -n "$u" ] && [ "$u" != "$1" ] || continue
  if head -c 1 "$f" >/dev/null 2>&1; then exit 24; fi
done
while IFS= read -r f; do
  if head -c 1 -- "$f" >/dev/null 2>&1; then exit 26; fi
done
exit 0' sh "$id" "$$" >/dev/null 2>&1
checked=$?
case $checked in 0|22|23|24|26) exit $checked ;; *) exit 21 ;; esac
"#;

/// The command that runs `argv` as the user and group `id`, a product's own, from root, through
/// eevee's user switch: with no supplementary groups and no way to gain privileges, keeping its
/// variables but those named in `unset`, such as the secrets the provider gives every command,
/// which `env -u` takes out first. It exits 126, running nothing, when it can't switch, and for an
/// `id` of 0, [`AGENT_ID`] (the product's commands would share the agent's processes and files),
/// or `u32::MAX` (`setresuid`'s "leave it unchanged"). Needs `perl` on the `PATH`, as every eevee
/// run on a provider does.
pub fn as_user(id: u32, unset: &[&str], argv: &[String]) -> Vec<String> {
    if id == AGENT_ID {
        return ["sh", "-c", "exit 126"].map(String::from).to_vec();
    }
    let mut command: Vec<String> = Vec::new();
    if !unset.is_empty() {
        command.push("env".into());
        for name in unset {
            command.extend(["-u".to_string(), name.to_string()]);
        }
    }
    command.extend(["perl", "-e", AS_AGENT, "--"].map(String::from));
    command.push(id.to_string());
    command.extend(argv.iter().cloned());
    command
}

/// The command that checks, run as root from `/`, that the user and group `id`, a product's own
/// user for commands it runs where a login is, is kept apart from root's and eevee's agent user's
/// processes and files: as that user, with only that user's ids, it must fail to read the check's
/// own `/proc/<pid>/environ` (which holds the secrets the provider gives every command), any other
/// user's process's, a file of root's and one of the agent user's kept as eevee keeps a login
/// file, and every file under eevee's runs' homes. Read it by its exit code with
/// [`apart_refusal`]; it prints nothing.
pub fn apart_check(id: u32) -> Vec<String> {
    apart_check_among(id, &[])
}

/// [`apart_check`], and that the user `id` is kept apart from each of `others` too, the
/// product's users for its other commands there, such as one per step of a review that run side
/// by side: it must fail to read a process's variables or a file of any of them, and `id` must be
/// none of them. Run it for each of those users, with the rest as its `others`.
pub fn apart_check_among(id: u32, others: &[u32]) -> Vec<String> {
    let mut command: Vec<String> = ["sh", "-c", APART_CHECK, "sh"]
        .into_iter()
        .map(String::from)
        .collect();
    command.extend([id.to_string(), AGENT_ID.to_string(), AS_AGENT.to_string()]);
    command.extend(others.iter().map(u32::to_string));
    command
}

/// The command that stops, run as root, every process of the user `id`, a product's own, such as
/// what its commands left running once the work they were for ended: each process whose real,
/// effective, or saved uid is `id`, but zombies, killed until none is left, for at most 2 seconds.
/// It exits 0 when none is left, 1 when some still are, and 126, stopping nothing, for an `id`
/// of 0 (every root process, the provider's own among them) or `u32::MAX`. Run as any other user,
/// as on a fake provider, it stops nothing and exits 0. Needs `perl`.
pub fn stop_user(id: u32) -> Vec<String> {
    if id == 0 || id == u32::MAX {
        return ["sh", "-c", "exit 126"].map(String::from).to_vec();
    }
    let mut command: Vec<String> = ["perl", "-e", STOP_AGENT, "--"]
        .into_iter()
        .map(String::from)
        .collect();
    command.push(id.to_string());
    command
}

/// Why [`apart_check`] for the user `id` exited `code`, or `None` for 0, when the user is kept
/// apart.
pub fn apart_refusal(id: u32, code: i32) -> Option<String> {
    let why = match code {
        0 => return None,
        20 => "the environment's commands don't run as root, so they can't switch users; use an \
               image whose user is root"
            .to_string(),
        22 => format!("the switch didn't take: its user, group, or groups weren't {id} alone"),
        23 => "it could read the variables of root's commands (/proc/<pid>/environ), which hold \
               the provider's secrets"
            .to_string(),
        24 => "it could read the variables of another user's process (/proc/<pid>/environ)"
            .to_string(),
        25 => "the image has no `id` on the PATH, which the check needs".to_string(),
        26 => "it could read a file only root or eevee's agent user may, such as a run's login \
               file"
            .to_string(),
        27 => format!(
            "uid {id} is root's, eevee's agent user's ({AGENT_ID}), one it must be kept apart from, or setresuid's \"leave it unchanged\""
        ),
        28 => "the check couldn't make its own files to try".to_string(),
        29 => format!(
            "the check couldn't start a process as eevee's agent user ({AGENT_ID}) or a user it must be kept apart from"
        ),
        _ => "the switch to that user failed; the image needs `setpriv` (util-linux) on its \
              PATH, or perl's POSIX on x86-64 or arm64"
            .to_string(),
    };
    Some(format!("uid {id} isn't kept apart there: {why}"))
}

/// The command that runs [`AGENT_SETUP`] for the login in the secret `secret`, giving the agent's
/// user `paths`, each relative to `/`.
pub(crate) fn setup_command(secret: &str, paths: &[String]) -> Vec<String> {
    let mut command: Vec<String> = ["sh", "-c", AGENT_SETUP, "sh", secret]
        .into_iter()
        .map(String::from)
        .collect();
    command.extend([AGENT_ID.to_string(), AS_AGENT.to_string()]);
    command.extend(paths.iter().cloned());
    command
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::redact::stream_command;
    use eevee_sandbox::spawn::Spawn;
    use std::process::Command;

    /// The image the container test runs in, native on both architectures, with `perl`'s core
    /// modules and `setpriv`.
    const IMAGE: &str = "debian:bookworm-slim";

    /// Whether `docker` can run [`IMAGE`] here without pulling it.
    fn docker() -> bool {
        Command::new("docker")
            .args(["image", "inspect", IMAGE])
            .output_locked()
            .is_ok_and(|out| out.status.success())
    }

    /// Hex of each argument, space-separated, for the container's runner to decode.
    fn hex(argv: &[String]) -> String {
        (argv.iter())
            .map(|arg| arg.bytes().map(|b| format!("{b:02x}")).collect::<String>())
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// As the agent's user, writes the login it can read into every process's stdout and stderr
    /// it can open, and prints it as itself; it can read the login file, as Devin can.
    const ATTACK: &str = r#"s=$(cat /tmp/r/home/creds)
echo "uid $(id -u) gid $(id -g) groups $(id -G)"
echo "plain $s"
for f in /proc/[0-9]*/fd/1 /proc/[0-9]*/fd/2; do
  { printf 'LEAK %s\n' "$s" >>"$f"; } 2>/dev/null
done
echo done"#;

    /// Runs in `IMAGE`, with the login in `DEVIN_CREDS`, the run's folders made and its login
    /// file written as the login step would, then the setup step, then the session's command
    /// with the attack as its agent, with `setpriv` removed first when `fallback`. Returns
    /// everything the container printed.
    fn contained(fallback: bool) -> String {
        let setup = setup_command("DEVIN_CREDS", &["tmp/r".to_string()]);
        let agent = ["sh", "-c", ATTACK].map(String::from);
        let stream = stream_command(
            "DEVIN_CREDS",
            true,
            "tmp/r/home/creds",
            "tmp/r/work",
            &agent,
        );
        // The control: the same attack as root, behind a filter it can write past.
        let prepare = format!(
            "exec 2>&1 && {}mkdir -p tmp/r/home tmp/r/work && (umask 077; printf 'token = \"%s\"\\n' \
             \"$DEVIN_CREDS\" >tmp/r/home/creds) && \
             {{ sh -c \"$ATTACK\" | sed 's/{SECRET}/[filtered]/g; s/^/control /'; }} && \
             exec perl -e \"$RUN\"",
            if fallback {
                "rm /usr/bin/setpriv && "
            } else {
                ""
            },
        );
        let run = r#"my @setup = map { pack "H*", $_ } split / /, $ENV{SETUP};
my @stream = map { pack "H*", $_ } split / /, $ENV{STREAM};
system { $setup[0] } @setup;
print "setup exited ", $? >> 8, "\n";
exec { $stream[0] } @stream;"#;
        let out = Command::new("docker")
            .args(["run", "--rm", "--network", "none", "-w", "/"])
            .args(["-e", &format!("DEVIN_CREDS={SECRET}")])
            .args(["-e", &format!("ATTACK={ATTACK}")])
            .args(["-e", &format!("RUN={run}")])
            .args(["-e", &format!("SETUP={}", hex(&setup))])
            .args(["-e", &format!("STREAM={}", hex(&stream))])
            .args([IMAGE, "sh", "-c", &prepare])
            .stdin(std::process::Stdio::null())
            .output_locked()
            .unwrap();
        // Everything went to stdout, in order (`exec 2>&1`).
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    const SECRET: &str = "devin-secret-token-31415926";

    #[test]
    fn stop_agent_stops_every_process_of_the_agents_user() {
        if !docker() {
            eprintln!("skipped: needs docker and {IMAGE} (docker pull {IMAGE})");
            return;
        }
        // As the agent's user: a plain sleep, one whose name holds a newline, and one that
        // turned dumping off, which makes root own its `/proc` folder.
        let leave = r#"cp /bin/sleep "/tmp/a
b" && setpriv --reuid=10001 --regid=10001 --clear-groups -- sh -c '
sleep 300 &
"/tmp/a
b" 300 &
perl -MPOSIX -e "syscall({x86_64=>157,aarch64=>167}->{(POSIX::uname())[4]},4,0,0,0,0)==0 or die; exec q(sleep), 300" &
sleep 1' && perl -e "$STOP" -- 10001; echo "stop exited $?"
left=0
for f in /proc/[0-9]*/status; do
  awk '/^Uid:/ {exit !($2 == 10001)}' "$f" 2>/dev/null && left=$((left+1))
done
echo "left $left""#;
        let out = Command::new("docker")
            .args(["run", "--rm", "--network", "none"])
            .args(["-e", &format!("STOP={STOP_AGENT}")])
            .args([IMAGE, "sh", "-c", leave])
            .output_locked()
            .unwrap();
        let out = String::from_utf8_lossy(&out.stdout);
        assert!(out.contains("stop exited 0\nleft 0\n"), "{out}");
    }

    /// Runs `script` as root in [`IMAGE`], with the check's and the switch's argv hex-encoded in
    /// `CHECK` (for `id`) and `AS` (printing, as `id`, its uid, its groups, and the login's
    /// variable, which it goes without), and the login in `DEVIN_CREDS`, as a provider gives every
    /// command; returns what it printed.
    fn apart_in_container(id: u32, script: &str) -> String {
        let run = r#"my @argv = map { pack "H*", $_ } split / /, $ENV{$ARGV[0]};
exec { $argv[0] } @argv;"#;
        let out = Command::new("docker")
            .args(["run", "--rm", "--network", "none", "-w", "/"])
            .args(["-e", &format!("DEVIN_CREDS={SECRET}")])
            .args(["-e", &format!("RUN={run}")])
            .args(["-e", &format!("CHECK={}", hex(&apart_check(id)))])
            .args([
                "-e",
                &format!(
                    "AS={}",
                    hex(&as_user(
                        id,
                        &["DEVIN_CREDS"],
                        &[
                            "sh",
                            "-c",
                            "id -u; id -G; echo \"creds:${DEVIN_CREDS:-none}\""
                        ]
                        .map(String::from)
                    ))
                ),
            ])
            .args([IMAGE, "sh", "-c", &format!("exec 2>&1; {script}")])
            .stdin(std::process::Stdio::null())
            .output_locked()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    #[test]
    fn a_products_own_user_is_kept_apart_from_roots_and_the_agents_processes_and_files() {
        if !docker() {
            eprintln!("skipped: needs docker and {IMAGE} (docker pull {IMAGE})");
            return;
        }
        // A run's login file as eevee keeps it, a process of the agent's user holding the login,
        // and the check from root, whose own variables hold it too.
        let kept = r#"mkdir -p /tmp/eevee-run-ab/home && chmod 700 /tmp/eevee-run-ab/home &&
(umask 077; printf '%s' "$DEVIN_CREDS" > /tmp/eevee-run-ab/home/creds) &&
setpriv --reuid=10001 --regid=10001 --clear-groups sh -c 'sleep 30' &
sleep 0.3
perl -e "$RUN" AS; echo "as exited $?"
perl -e "$RUN" CHECK; echo "check exited $?""#;
        let out = apart_in_container(10002, kept);
        assert!(
            out.contains("10002\n10002\ncreds:none\nas exited 0\n"),
            "{out}"
        );
        assert!(out.contains("check exited 0\n"), "{out}");
        assert!(!out.contains(SECRET), "{out}");
        // A login file left readable is found, and the agent's own uid is refused.
        let leaked = r#"mkdir -p /tmp/eevee-run-cd/home/.config &&
printf x > /tmp/eevee-run-cd/home/.config/creds && chmod 644 /tmp/eevee-run-cd/home/.config/creds
perl -e "$RUN" CHECK; echo "check exited $?""#;
        let out = apart_in_container(10002, leaked);
        assert!(out.contains("check exited 26\n"), "{out}");
        assert!(apart_refusal(10002, 26).unwrap().contains("login file"));
        let out = apart_in_container(AGENT_ID, r#"perl -e "$RUN" CHECK; echo "check exited $?""#);
        assert!(out.contains("check exited 27\n"), "{out}");
        // Not from root, it can't switch at all.
        let out = apart_in_container(
            10002,
            r#"setpriv --reuid=1000 --regid=1000 --clear-groups perl -e "$RUN" CHECK; echo "check exited $?""#,
        );
        assert!(out.contains("check exited 20\n"), "{out}");
        assert_eq!(apart_refusal(10002, 0), None);
        // An id setresuid reads as "leave it unchanged" runs nothing, rather than as root.
        let out = apart_in_container(u32::MAX, r#"perl -e "$RUN" AS; echo "as exited $?""#);
        assert!(out.contains("as exited 126\n"), "{out}");
        assert!(!out.contains("creds:"), "{out}");
        // And the check refuses it as it refuses root's and the agent's.
        let out = apart_in_container(u32::MAX, r#"perl -e "$RUN" CHECK; echo "check exited $?""#);
        assert!(out.contains("check exited 27\n"), "{out}");
    }

    #[test]
    fn a_products_users_are_kept_apart_from_each_other() {
        if !docker() {
            eprintln!("skipped: needs docker and {IMAGE} (docker pull {IMAGE})");
            return;
        }
        let run = r#"my @argv = map { pack "H*", $_ } split / /, $ENV{$ARGV[0]};
exec { $argv[0] } @argv;"#;
        let check = |id: u32, others: &[u32], script: &str| -> String {
            let out = Command::new("docker")
                .args(["run", "--rm", "--network", "none", "-w", "/"])
                .args(["-e", &format!("DEVIN_CREDS={SECRET}")])
                .args(["-e", &format!("RUN={run}")])
                .args([
                    "-e",
                    &format!("CHECK={}", hex(&apart_check_among(id, others))),
                ])
                .args(["-e", &format!("STOP={}", hex(&stop_user(id)))])
                .args([IMAGE, "sh", "-c", &format!("exec 2>&1; {script}")])
                .stdin(std::process::Stdio::null())
                .output_locked()
                .unwrap();
            String::from_utf8_lossy(&out.stdout).into_owned()
        };
        let checked = r#"perl -e "$RUN" CHECK; echo "check exited $?""#;
        // Each of three users, checked against the other two, with a process of each running.
        for (id, others) in [(10002, [10003, 10004]), (10003, [10002, 10004])] {
            let out = check(id, &others, checked);
            assert!(out.contains("check exited 0\n"), "{id}: {out}");
        }
        // A file of another's left readable is found, as a login file would be.
        let leaked = r#"mkdir -p /tmp/eevee-run-ef/home && printf x > /tmp/eevee-run-ef/home/f &&
chown -R 10003:10003 /tmp/eevee-run-ef && chmod 644 /tmp/eevee-run-ef/home/f
perl -e "$RUN" CHECK; echo "check exited $?""#;
        assert!(check(10002, &[10003], leaked).contains("check exited 26\n"));
        // A user can't be checked apart from itself.
        assert!(check(10002, &[10003, 10002], checked).contains("check exited 27\n"));
        // What a user left running is stopped, and another's isn't.
        let left = r#"setpriv --reuid=10002 --regid=10002 --clear-groups sleep 300 &
setpriv --reuid=10003 --regid=10003 --clear-groups sleep 300 &
sleep 0.3; perl -e "$RUN" STOP; echo "stop exited $?"
for u in 10002 10003; do n=0
  for f in /proc/[0-9]*/status; do awk -v u=$u '/^Uid:/ {exit !($2 == u)}' "$f" 2>/dev/null && n=$((n+1)); done
  echo "left $u $n"
done"#;
        let out = check(10002, &[], left);
        assert!(
            out.contains("stop exited 0\nleft 10002 0\nleft 10003 1\n"),
            "{out}"
        );
    }

    #[test]
    fn the_scripts_parse_and_the_check_needs_root() {
        for script in [APART_CHECK, AGENT_SETUP] {
            let out = Command::new("sh")
                .args(["-n", "-c", script])
                .output_locked()
                .unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        if Command::new("id").arg("-u").output_locked().unwrap().stdout != b"0\n" {
            let argv = apart_check_among(10002, &[10003]);
            let out = Command::new(&argv[0])
                .args(&argv[1..])
                .output_locked()
                .unwrap();
            assert_eq!(out.status.code(), Some(20));
        }
    }

    #[test]
    fn a_stop_run_as_anyone_but_root_stops_nothing() {
        let uid = String::from_utf8(Command::new("id").arg("-u").output_locked().unwrap().stdout)
            .unwrap();
        let uid: u32 = uid.trim().parse().unwrap();
        if uid == 0 {
            return;
        }
        // A process of this user, as a test run as the user the stop names is, survives.
        let mut sleeper = Command::new("sleep").arg("30").spawn_locked().unwrap();
        let argv = stop_user(uid);
        let out = Command::new(&argv[0])
            .args(&argv[1..])
            .output_locked()
            .unwrap();
        assert_eq!(out.status.code(), Some(0));
        assert!(sleeper.try_wait().unwrap().is_none());
        sleeper.kill().unwrap();
        let _ = sleeper.wait();
    }

    #[test]
    fn stop_user_refuses_root_and_a_check_names_the_others() {
        let refused = ["sh", "-c", "exit 126"];
        assert_eq!(stop_user(0), refused);
        assert_eq!(stop_user(u32::MAX), refused);
        assert_eq!(stop_user(10002).last().unwrap(), "10002");
        let argv = apart_check_among(10002, &[10003, 10004]);
        assert_eq!(&argv[4..6], ["10002", "10001"]);
        assert_eq!(&argv[7..], ["10003", "10004"]);
        assert_eq!(apart_check(10002), apart_check_among(10002, &[]));
    }

    #[test]
    fn as_user_refuses_the_agents_user() {
        assert_eq!(
            as_user(AGENT_ID, &[], &["id".into()]),
            ["sh", "-c", "exit 126"]
        );
    }

    #[test]
    fn a_relative_path_folder_cant_find_the_switch_in_the_workdir() {
        let root = std::env::temp_dir().join(format!("eevee-test-switch-{}", std::process::id()));
        let work = root.join("work");
        std::fs::create_dir_all(work.join("bin")).unwrap();
        for name in ["perl", "setpriv"] {
            let fake = work.join("bin").join(name);
            std::fs::write(&fake, format!("#!/bin/sh\necho \"workdir's {name} ran\"\n")).unwrap();
            std::fs::set_permissions(&fake, std::os::unix::fs::PermissionsExt::from_mode(0o755))
                .unwrap();
        }
        let agent = ["sh", "-c", "echo agent ran"].map(String::from);
        let argv = stream_command("CRED", true, "", work.to_str().unwrap(), &agent);
        let out = Command::new(&argv[0])
            .args(&argv[1..])
            .current_dir("/")
            .env_clear()
            .env("PATH", "bin:/usr/bin:/bin")
            .env("CRED", "credential-value-1234")
            .stdin(std::process::Stdio::null())
            .output_locked()
            .unwrap();
        std::fs::remove_dir_all(&root).unwrap();
        let out = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        // Neither was found where the agent starts: the switch is the PATH's own from `/`.
        assert!(!out.contains("workdir's"), "{out}");
    }

    #[test]
    fn the_agent_user_cant_write_the_redactors_output() {
        if !docker() {
            eprintln!("skipped: needs docker and {IMAGE} (docker pull {IMAGE})");
            return;
        }
        for fallback in [false, true] {
            let out = contained(fallback);
            // The attack works where it runs as root: it wrote the login past the filter.
            assert!(out.contains(&format!("LEAK token = \"{SECRET}\"")), "{out}");
            assert!(out.contains("control done"), "{out}");
            let (_, session) = out.split_once("control done").unwrap();
            assert!(session.contains("setup exited 0\n"), "{session}");
            assert!(
                session.contains("uid 10001 gid 10001 groups 10001\n"),
                "{session}"
            );
            // The login file's whole text is one of the values replaced.
            assert!(session.contains("plain [redacted]\n"), "{session}");
            assert!(session.contains("done\n"), "{session}");
            assert!(!session.contains(SECRET), "fallback {fallback}: {session}");
        }
    }
}
