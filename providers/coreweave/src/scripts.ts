// The shell scripts the provider runs in a sandbox, with `sh`, for what CoreWeave's SDK lacks: a
// process group to stop, exec's env, the image's PATH, stdin that ends without closing
// CoreWeave's, and tars for put and get. Tests run
// them with the local /bin/sh (test/scripts.test.ts).

/**
 * Runs the inner script (`$1`) in a session of its own, so stopping it stops everything the
 * command started. The rest of the arguments are the pid file and the command. Without
 * `setsid -w`, the inner script runs without a session of its own.
 *
 * Without `stdin`, the command reads /dev/null. With it, the command reads what DECODE makes of
 * the frames on this script's stdin, through the FIFO `<pidfile>.in`, and sees the end of its
 * input at the end frame. CoreWeave's own stdin for the command is never closed: once it is,
 * CoreWeave fails a command that neither exits nor writes within 5 seconds
 * (`STDIN_CLOSE_GRACE_EXPIRED`). When the command ends, the decoder is killed and the FIFO
 * removed, whether or not the end frame came.
 *
 * With `environ`, PATH is first set to the one `imagePath` reads from that file.
 */
function outer(stdin: boolean, environ: string | null): string {
  const path = environ === null ? "" : imagePath(environ);
  if (!stdin) {
    return (
      path +
      'i=$1; shift; if setsid -w true >/dev/null 2>&1; then exec setsid -w sh -c "$i" "$@" </dev/null; fi; ' +
      'exec sh -c "$i" "$@" </dev/null'
    );
  }
  return [
    ...(path === "" ? [] : [path]),
    'i=$1; shift; f=$1.in',
    'mkfifo -m 600 "$f" || exit 125',
    // A background job's stdin is /dev/null unless redirected, so the decoder takes it from fd 3.
    "exec 3<&0",
    `(${DECODE}) <&3 >"$f" 2>/dev/null &`,
    "d=$!",
    "exec 3<&-",
    'if setsid -w true >/dev/null 2>&1; then setsid -w sh -c "$i" "$@" <"$f"; else sh -c "$i" "$@" <"$f"; fi',
    's=$?; kill "$d" 2>/dev/null; rm -f "$f"; exit $s',
  ].join("\n");
}

/**
 * The environment of the sandbox's first process: the image's `Env`, then what CoreWeave adds,
 * such as the definition's secrets. CoreWeave starts every command through a login shell
 * (`/bin/sh -lc "cd <cwd> && exec ..."`), whose `/etc/profile` resets PATH on Debian and Alpine
 * images, so a command would lose the image's PATH, such as `rust:1`'s `/usr/local/cargo/bin`.
 * Every other variable of the image reaches the command as it is.
 */
export const IMAGE_ENVIRON = "/proc/1/environ";

/**
 * Shell that sets PATH to the `PATH=` entry of the NUL-separated environment in the file
 * `environ`, and leaves PATH alone when the file can't be read or has no such entry. NULs and
 * newlines are swapped first, so a value holding a newline can't pass for an entry.
 */
function imagePath(environ: string): string {
  return (
    `p=$(tr '\\0\\n' '\\n\\0' <${quote(environ)} 2>/dev/null | sed -n 's/^PATH=//p' | head -n 1); ` +
    'if [ -n "$p" ]; then PATH=$p; export PATH; fi; '
  );
}

/** `value` as one shell word. */
function quote(value: string): string {
  return `'${value.replaceAll("'", `'\\''`)}'`;
}

/**
 * Turns `stdinFrame`'s lines back into bytes until the end frame: each `d` line is a `printf`
 * format whose only escapes are `\ooo`, so it prints exactly the chunk's bytes.
 */
const DECODE = 'while IFS= read -r l; do case $l in d*) printf "${l#d}" || exit 0;; *) exit 0;; esac; done';

/** Bytes a frame carries as themselves: none is special to `printf` or `read`, and none is `-`. */
const PLAIN = new Set(Buffer.from("ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789 ,./:=@_+"));

/**
 * One chunk of a command's stdin as the line DECODE reads: `d`, then each byte as itself when
 * PLAIN, else as a three-digit octal escape, then a newline.
 */
export function stdinFrame(chunk: Uint8Array): Uint8Array {
  let line = "d";
  for (const byte of chunk) {
    line += PLAIN.has(byte) ? String.fromCharCode(byte) : `\\${byte.toString(8).padStart(3, "0")}`;
  }
  return Buffer.from(`${line}\n`, "latin1");
}

/** The frame that ends a command's stdin. */
export const STDIN_END: Uint8Array = Buffer.from("e\n");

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

/**
 * Unpacks the tar whose parts, in order, are `$2` onward into `$1`, creating it and keeping file
 * modes, then removes the parts.
 */
const EXTRACT = 'd=$1; shift; mkdir -p "$d" && cat "$@" | tar -x -p -o -f - -C "$d"; s=$?; rm -f "$@"; exit $s';

/**
 * Packs `$1` into the tar `$2`, a folder's contents relative to it or one file by its name, and
 * prints the tar's size; exits 4 when nothing is at `$1`. A tar of at most `$4` bytes is split
 * into the parts `$2.0`, `$2.1`, ... of `$3` bytes each, the last shorter; a larger one is
 * removed. Either way `$2` itself is removed.
 */
const PACK = [
  'p=$1; t=$2; b=$3',
  'if [ -d "$p" ]; then tar -c -f "$t" -C "$p" . || exit 5',
  'elif [ -e "$p" ] || [ -L "$p" ]; then tar -c -f "$t" -C "$(dirname "$p")" -- "$(basename "$p")" || exit 5',
  "else exit 4; fi",
  's=$(wc -c <"$t") || exit 5; s=$((s))',
  'if [ "$s" -le "$4" ]; then k=0; while [ $((k * b)) -lt "$s" ]; do',
  '  dd if="$t" of="$t.$k" bs="$b" skip="$k" count=1 2>/dev/null || exit 5; k=$((k + 1)); done; fi',
  'rm -f "$t"; echo "$s"',
].join("\n");

/** The exit code of `packArgv` when nothing is at the path. */
export const NOTHING_AT_PATH = 4;

/**
 * The argv that runs `argv` with `env` added (through `env K=V ...`), in a session of its own
 * whose id goes to `pidfile`, with stdin from /dev/null unless `stdin`. With `environ`, normally
 * IMAGE_ENVIRON, the command's PATH is the one in that file unless `env` sets PATH; `null` leaves
 * the PATH CoreWeave gives.
 */
export function commandArgv(
  argv: string[],
  env: Record<string, string>,
  pidfile: string,
  stdin: boolean,
  environ: string | null,
): string[] {
  const command =
    Object.keys(env).length === 0
      ? argv
      : ["env", ...Object.entries(env).map(([key, value]) => `${key}=${value}`), ...argv];
  return ["sh", "-c", outer(stdin, environ), "sh", INNER, pidfile, ...command];
}

/** The argv that stops the command `commandArgv` ran with `pidfile`, even one still starting. */
export function killArgv(pidfile: string): string[] {
  return ["sh", "-c", KILL, "sh", pidfile];
}

/** The argv that unpacks the tar whose parts are `parts` into the folder `path`, removing them. */
export function extractArgv(path: string, parts: string[]): string[] {
  return ["sh", "-c", EXTRACT, "sh", path, ...parts];
}

/**
 * The argv that packs `path` into the tar file `tar` and prints its size, leaving the tar in parts
 * `<tar>.0`, `<tar>.1`, ... of `partBytes` each when it is at most `maxBytes`.
 */
export function packArgv(path: string, tar: string, partBytes: number, maxBytes: number): string[] {
  return ["sh", "-c", PACK, "sh", path, tar, String(partBytes), String(maxBytes)];
}

/** The argv that removes the tar `tar` and any parts of it. */
export function removeTarArgv(tar: string): string[] {
  return ["sh", "-c", 'rm -f "$1" "$1".*', "sh", tar];
}
