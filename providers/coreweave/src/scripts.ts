// The shell scripts the provider runs in a sandbox, with `sh`, for what CoreWeave's SDK lacks: a
// process group to stop, exec's env, stdin from /dev/null, and tars for put and get. Tests run
// them with the local /bin/sh (test/scripts.test.ts).

/**
 * Runs the inner script (`$1`) in a session of its own, so stopping it stops everything the
 * command started, with stdin from /dev/null unless `stdin`. The rest of the arguments are the pid
 * file and the command. Without `setsid -w`, the inner script runs without a session of its own.
 */
function outer(stdin: boolean): string {
  const redirect = stdin ? "" : " </dev/null";
  return (
    'i=$1; shift; if setsid -w true >/dev/null 2>&1; then exec setsid -w sh -c "$i" "$@"' +
    redirect +
    '; fi; exec sh -c "$i" "$@"' +
    redirect
  );
}

/**
 * Writes its process id, the group's id, to the pid file `$0`. Then, if a kill has already left
 * its marker `$0.stop`, it exits 137 without running the command. Otherwise it runs the command as
 * a child, so a command killed by a signal exits 128 plus its number, as in a shell, and removes
 * the pid file.
 *
 * With KILL, which makes the marker before it reads the pid file, either KILL reads the pid and
 * kills the group, or this script sees the marker: a stop can't miss a command that is starting.
 */
const INNER =
  'echo $$ >"$0"; if [ -e "$0.stop" ]; then rm -f "$0" "$0.stop"; exit 137; fi; ' +
  '"$@"; s=$?; rm -f "$0"; exit $s';

/**
 * Leaves the marker `$1.stop`, then kills the process group whose id is in the pid file `$1`, or
 * the process when it leads none. Once a kill succeeds, it removes both files; otherwise the
 * marker stays for the inner script to find. dash's `kill` takes no `--`, so the group form
 * without it comes first.
 */
const KILL =
  ': >"$1.stop"; p=$(cat "$1" 2>/dev/null); ' +
  'if [ -n "$p" ] && { kill -KILL -"$p" 2>/dev/null || kill -KILL -- -"$p" 2>/dev/null || kill -KILL "$p" 2>/dev/null; }; ' +
  'then rm -f "$1" "$1.stop"; fi; exit 0';

/** Unpacks the tar `$2` into `$1`, creating it and keeping file modes, then removes the tar. */
const EXTRACT = 'mkdir -p "$1" && tar -x -p -o -f "$2" -C "$1"; s=$?; rm -f "$2"; exit $s';

/**
 * Packs `$1` into the tar `$2`, a folder's contents relative to it or one file by its name, and
 * prints the tar's size; exits 4 when nothing is at `$1`.
 */
const PACK = [
  'p=$1; t=$2',
  'if [ -d "$p" ]; then tar -c -f "$t" -C "$p" . || exit 5',
  'elif [ -e "$p" ] || [ -L "$p" ]; then tar -c -f "$t" -C "$(dirname "$p")" -- "$(basename "$p")" || exit 5',
  "else exit 4; fi",
  'wc -c <"$t"',
].join("\n");

/** The exit code of `packArgv` when nothing is at the path. */
export const NOTHING_AT_PATH = 4;

/**
 * The argv that runs `argv` with `env` added (through `env K=V ...`), in a session of its own
 * whose id goes to `pidfile`, with stdin from /dev/null unless `stdin`.
 */
export function commandArgv(argv: string[], env: Record<string, string>, pidfile: string, stdin: boolean): string[] {
  const command =
    Object.keys(env).length === 0
      ? argv
      : ["env", ...Object.entries(env).map(([key, value]) => `${key}=${value}`), ...argv];
  return ["sh", "-c", outer(stdin), "sh", INNER, pidfile, ...command];
}

/** The argv that stops the command `commandArgv` ran with `pidfile`, even one still starting. */
export function killArgv(pidfile: string): string[] {
  return ["sh", "-c", KILL, "sh", pidfile];
}

/** The argv that unpacks the tar file `tar` into the folder `path` and removes the tar. */
export function extractArgv(path: string, tar: string): string[] {
  return ["sh", "-c", EXTRACT, "sh", path, tar];
}

/** The argv that packs `path` into the tar file `tar` and prints its size. */
export function packArgv(path: string, tar: string): string[] {
  return ["sh", "-c", PACK, "sh", path, tar];
}
