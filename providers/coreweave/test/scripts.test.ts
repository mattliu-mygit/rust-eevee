// The shell scripts behind exec, timeout, cancel, put, and get, run with the local /bin/sh.
//
// `setsid -w` is util-linux; macOS lacks it. The "session" runs put `setsid` on PATH: the system's
// when it has `-w`, else test/fixtures/session/setsid, a perl stand-in that does the same (fork, a
// new session in the child, wait). The "no session" runs put a `setsid` that fails first on PATH,
// so the scripts take their fallback path.

import { spawn, spawnSync } from "node:child_process";
import {
  chmodSync,
  existsSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  rmSync,
  statSync,
  symlinkSync,
  writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";

import { afterAll, describe, expect, it } from "vitest";

import { STDIN_END, commandArgv, extractArgv, killArgv, packArgv, stdinFrame } from "../src/scripts.js";

const fixtures = resolve(import.meta.dirname, "fixtures");
const nativeSetsid = spawnSync("setsid", ["-w", "true"]).status === 0;
const hasPerl = spawnSync("perl", ["-e", "1"]).status === 0;
const sessionPath = nativeSetsid ? process.env.PATH! : `${join(fixtures, "session")}:${process.env.PATH}`;
const noSessionPath = `${join(fixtures, "no-session")}:${process.env.PATH}`;
const canSession = nativeSetsid || hasPerl;
const hasDash = existsSync("/bin/dash");

const scratch = mkdtempSync(join(tmpdir(), "coreweave-scripts-"));
afterAll(() => rmSync(scratch, { recursive: true, force: true }));
let n = 0;
const fresh = (name: string) => join(scratch, `${++n}-${name}`);
// Debian's /bin/sh, which CoreWeave's images run, is dash; this folder makes `sh` dash.
const dashFolder = join(scratch, "dash");
if (hasDash) {
  mkdirSync(dashFolder);
  symlinkSync("/bin/dash", join(dashFolder, "sh"));
}
const dashPath = `${dashFolder}:${noSessionPath}`;

interface Ran {
  code: number | null;
  signal: NodeJS.Signals | null;
  stdout: string;
  stdoutBytes: Buffer;
  stderr: string;
}

/**
 * Runs `argv` as the provider would have CoreWeave run it, feeding `input` to its stdin. With
 * `keepOpen`, stdin stays open after `input`, as CoreWeave's does: the provider never closes it.
 */
function run(
  argv: string[],
  options: { path: string; input?: string | Uint8Array; cwd?: string; keepOpen?: boolean },
): { done: Promise<Ran>; pid: number } {
  const child = spawn(argv[0]!, argv.slice(1), {
    env: { ...process.env, PATH: options.path },
    cwd: options.cwd ?? scratch,
    stdio: ["pipe", "pipe", "pipe"],
  });
  const stdout: Buffer[] = [];
  let stderr = "";
  child.stdout.on("data", (chunk: Buffer) => stdout.push(chunk));
  child.stderr.on("data", (chunk: Buffer) => (stderr += chunk));
  child.stdin.on("error", () => {});
  if (options.keepOpen === true) child.stdin.write(options.input ?? "");
  else child.stdin.end(options.input ?? "");
  const done = new Promise<Ran>((resolve) =>
    child.on("close", (code, signal) => {
      child.stdin.destroy();
      const bytes = Buffer.concat(stdout);
      resolve({ code, signal, stdout: bytes.toString(), stdoutBytes: bytes, stderr });
    }),
  );
  return { done, pid: child.pid! };
}

/** What the provider writes to a command's stdin for `chunks` and a close. */
function framed(...chunks: (string | Uint8Array)[]): Buffer {
  return Buffer.concat([...chunks.map((chunk) => stdinFrame(Buffer.from(chunk))), STDIN_END]);
}

async function waitFor(check: () => boolean, what: string): Promise<void> {
  for (let i = 0; i < 400; i++) {
    if (check()) return;
    await new Promise((resolve) => setTimeout(resolve, 10));
  }
  throw new Error(`timed out waiting for ${what}`);
}

const alive = (pid: number) => {
  try {
    process.kill(pid, 0);
  } catch {
    return false;
  }
  // A zombie still answers signal 0 until its parent reaps it; `ps` says Z.
  const state = spawnSync("ps", ["-o", "stat=", "-p", String(pid)]).stdout.toString().trim();
  return state !== "" && !state.startsWith("Z");
};

const paths: [string, string, boolean][] = [
  ["in a session of its own (setsid -w)", sessionPath, canSession],
  ["without setsid (the fallback)", noSessionPath, true],
  ["with dash as sh, without setsid", dashPath, hasDash],
];

describe.each(paths)("commandArgv %s", (_name, path, runnable) => {
  const it_ = runnable ? it : it.skip;

  it_("passes the command's exit code through and removes the pid file", async () => {
    const pidfile = fresh("pid");
    const ran = await run(commandArgv(["sh", "-c", "echo out; echo err >&2; exit 3"], {}, pidfile, false, null), { path }).done;
    expect([ran.code, ran.stdout, ran.stderr]).toEqual([3, "out\n", "err\n"]);
    expect(existsSync(pidfile)).toBe(false);
  });

  it_("a command killed by a signal exits 128 plus its number", async () => {
    const ran = await run(commandArgv(["sh", "-c", "kill -TERM $$"], {}, fresh("pid"), false, null), { path }).done;
    expect(ran.code).toBe(143);
  });

  it_("without stdin the command reads /dev/null; with it, the bytes sent", async () => {
    const without = await run(commandArgv(["cat"], {}, fresh("pid"), false, null), { path, input: "hello\n", keepOpen: true }).done;
    expect([without.code, without.stdout]).toEqual([0, ""]);
    const withStdin = await run(commandArgv(["cat"], {}, fresh("pid"), true, null), { path, input: framed("hello\n") }).done;
    expect([withStdin.code, withStdin.stdout]).toEqual([0, "hello\n"]);
  });

  it_("stdin carries every byte, and its end frame closes the command's stdin while CoreWeave's stays open", async () => {
    const pidfile = fresh("pid");
    const everyByte = Uint8Array.from({ length: 256 }, (_, i) => i);
    const ran = await run(commandArgv(["cat"], {}, pidfile, true, null), {
      path,
      input: framed("hello\n", everyByte, "%s %d \\n \\ '\"$x`-", "-n"),
      keepOpen: true,
    }).done;
    expect(ran.code).toBe(0);
    expect(ran.stdoutBytes).toEqual(Buffer.concat([Buffer.from("hello\n"), everyByte, Buffer.from("%s %d \\n \\ '\"$x`-"), Buffer.from("-n")]));
    expect(existsSync(`${pidfile}.in`)).toBe(false);
  });

  it_("a command that ends before its stdin does ends the run, leaving nothing behind", async () => {
    const pidfile = fresh("pid");
    const ran = await run(commandArgv(["sh", "-c", "echo done; exit 4"], {}, pidfile, true, null), {
      path,
      input: stdinFrame(Buffer.from("unread\n")),
      keepOpen: true,
    }).done;
    expect([ran.code, ran.stdout]).toEqual([4, "done\n"]);
    expect(existsSync(pidfile)).toBe(false);
    expect(existsSync(`${pidfile}.in`)).toBe(false);
  });

  it_("env values keep spaces, quotes, newlines, $, and =", async () => {
    const env = { A: "two words", B: `it's "quoted"`, C: "line1\nline2", D: "$HOME `x` \\", E: "a=b" };
    const ran = await run(
      commandArgv(["sh", "-c", 'printf "%s|%s|%s|%s|%s" "$A" "$B" "$C" "$D" "$E"'], env, fresh("pid"), false, null),
      { path },
    ).done;
    expect(ran.stdout).toBe(Object.values(env).join("|"));
  });

  /** A NUL-separated environment file, as /proc/1/environ, with `PATH=<bin>:<path>`, and `bin`. */
  function imageEnviron(): { environ: string; bin: string } {
    const bin = fresh("bin");
    mkdirSync(bin);
    writeFileSync(join(bin, "image-tool"), "#!/bin/sh\necho image-tool ran\n");
    chmodSync(join(bin, "image-tool"), 0o755);
    const environ = fresh("environ");
    // A value holding a newline and `PATH=` must not pass for the entry.
    const entries = ["A=x\nPATH=/nowhere", `PATH=${bin}:${path}`, "B=y"];
    writeFileSync(environ, `${entries.join("\0")}\0`);
    return { environ, bin };
  }

  it_("the command gets the PATH in the image's environment, with or without stdin", async () => {
    const { environ, bin } = imageEnviron();
    for (const stdin of [false, true]) {
      const argv = commandArgv(["sh", "-c", 'image-tool; printf "%s" "$PATH"'], {}, fresh("pid"), stdin, environ);
      const ran = await run(argv, { path, input: stdin ? framed() : "" }).done;
      expect([ran.code, ran.stdout]).toEqual([0, `image-tool ran\n${bin}:${path}`]);
    }
  });

  it_("a PATH in the request's env wins over the image's", async () => {
    const { environ } = imageEnviron();
    const argv = commandArgv(["sh", "-c", 'printf "%s" "$PATH"'], { PATH: `/request:${path}` }, fresh("pid"), false, environ);
    const ran = await run(argv, { path }).done;
    expect(ran.stdout).toBe(`/request:${path}`);
  });

  it_("a missing environment file, one without PATH, or none leaves PATH as it was", async () => {
    const withoutPath = fresh("environ");
    writeFileSync(withoutPath, "A=x\0PATH\0B=PATH=/nowhere\0");
    for (const environ of [fresh("missing"), withoutPath, null]) {
      const argv = commandArgv(["sh", "-c", 'printf "%s" "$PATH"'], {}, fresh("pid"), false, environ);
      const ran = await run(argv, { path }).done;
      expect([ran.code, ran.stdout]).toEqual([0, path]);
    }
  });

  it_("an environment file's name with a quote stays one word", async () => {
    const { environ } = imageEnviron();
    const quoted = fresh("it's environ");
    writeFileSync(quoted, readFileSync(environ));
    const ran = await run(commandArgv(["image-tool"], {}, fresh("pid"), false, quoted), { path }).done;
    expect(ran.stdout).toBe("image-tool ran\n");
  });

  it_("a kill sent before the pid is written means the command never runs", async () => {
    const pidfile = fresh("pid");
    const marker = fresh("ran");
    const kill = await run(killArgv(pidfile), { path }).done;
    expect(kill.code).toBe(0);
    const ran = await run(commandArgv(["sh", "-c", 'touch "$0"', marker], {}, pidfile, false, null), { path }).done;
    expect(ran.code).toBe(137);
    expect(existsSync(marker)).toBe(false);
    expect(existsSync(pidfile)).toBe(false);
    expect(existsSync(`${pidfile}.stop`)).toBe(false);
  });
});

describe("killArgv", () => {
  (canSession ? it : it.skip)("kills the command and a background child it started", async () => {
    const pidfile = fresh("pid");
    const background = fresh("bg");
    const command = run(
      commandArgv(["sh", "-c", 'sleep 300 & echo $! >"$0"; sleep 301', background], {}, pidfile, false, null),
      { path: sessionPath },
    );
    await waitFor(() => existsSync(background) && readFileSync(background, "utf8").trim() !== "", "the background child");
    const child = Number(readFileSync(background, "utf8"));
    expect(alive(child)).toBe(true);
    const kill = await run(killArgv(pidfile), { path: sessionPath }).done;
    expect(kill.code).toBe(0);
    const ran = await command.done;
    expect(ran.code).not.toBe(0);
    await waitFor(() => !alive(child), "the background child to die");
    expect(existsSync(pidfile)).toBe(false);
    expect(existsSync(`${pidfile}.stop`)).toBe(false);
  });

  it("without a session, still ends the command's shell", async () => {
    const pidfile = fresh("pid");
    const commandPid = fresh("cmd");
    const command = run(commandArgv(["sh", "-c", 'echo $$ >"$0"; exec sleep 300', commandPid], {}, pidfile, false, null), {
      path: noSessionPath,
    });
    await waitFor(() => existsSync(pidfile) && existsSync(commandPid), "the pid files");
    await run(killArgv(pidfile), { path: noSessionPath }).done;
    // The shell `exec` ran (the outer script execs into the inner one) dies...
    await waitFor(() => !alive(command.pid), "the command's shell to die");
    // ...but without a session the command outlives it, holding stdout open, as the README says.
    const orphan = Number(readFileSync(commandPid, "utf8"));
    expect(alive(orphan)).toBe(true);
    process.kill(orphan, "SIGKILL");
    const ran = await command.done;
    expect(ran.signal).toBe("SIGKILL");
  });
});

describe("packArgv and extractArgv", () => {
  function tree(): string {
    const folder = fresh("tree");
    mkdirSync(join(folder, "sub"), { recursive: true });
    writeFileSync(join(folder, "run.sh"), "#!/bin/sh\necho ran\n");
    chmodSync(join(folder, "run.sh"), 0o755);
    writeFileSync(join(folder, "data.txt"), "data\n");
    chmodSync(join(folder, "data.txt"), 0o644);
    writeFileSync(join(folder, "sub", "private.txt"), "private\n");
    chmodSync(join(folder, "sub", "private.txt"), 0o600);
    return folder;
  }
  const entries = (tar: string) =>
    spawnSync("tar", ["-tf", tar])
      .stdout.toString()
      .split("\n")
      .map((name) => name.replace(/^\.\//, ""))
      .filter((name) => name !== "" && name !== "." && !name.endsWith("/"))
      .sort();

  /** The parts `packArgv` left for `tar`, joined, after checking each is at most `part` bytes. */
  function joined(tar: string, size: number, part: number): Buffer {
    const parts: Buffer[] = [];
    for (let k = 0; k * part < size; k++) {
      const bytes = readFileSync(`${tar}.${k}`);
      expect(bytes.length).toBe(Math.min(part, size - k * part));
      parts.push(bytes);
    }
    expect(existsSync(`${tar}.${parts.length}`)).toBe(false);
    return Buffer.concat(parts);
  }

  it("nothing at the path exits 4", async () => {
    const ran = await run(packArgv(fresh("missing"), fresh("tar"), 4096, 1 << 20), { path: noSessionPath }).done;
    expect(ran.code).toBe(4);
  });

  it("packs a folder's contents relative to it in parts, and prints the tar's size", async () => {
    const tar = fresh("tar");
    const ran = await run(packArgv(tree(), tar, 4096, 1 << 20), { path: noSessionPath }).done;
    expect(ran.code).toBe(0);
    const size = Number(ran.stdout.trim());
    expect(size).toBeGreaterThan(4096);
    expect(existsSync(tar)).toBe(false);
    const whole = fresh("whole.tar");
    writeFileSync(whole, joined(tar, size, 4096));
    expect(entries(whole)).toEqual(["data.txt", "run.sh", "sub/private.txt"]);
  });

  it("packs a single file as one entry named by the file's name", async () => {
    const tar = fresh("tar");
    const ran = await run(packArgv(join(tree(), "data.txt"), tar, 1 << 20, 1 << 20), { path: noSessionPath }).done;
    expect(ran.code).toBe(0);
    const whole = fresh("whole.tar");
    writeFileSync(whole, joined(tar, Number(ran.stdout.trim()), 1 << 20));
    expect(entries(whole)).toEqual(["data.txt"]);
  });

  it("a tar over the limit prints its size and leaves no parts", async () => {
    const tar = fresh("tar");
    const ran = await run(packArgv(tree(), tar, 4096, 100), { path: noSessionPath }).done;
    expect(ran.code).toBe(0);
    expect(Number(ran.stdout.trim())).toBeGreaterThan(100);
    expect(existsSync(tar)).toBe(false);
    expect(existsSync(`${tar}.0`)).toBe(false);
  });

  it("extracts parts into a folder it creates, keeping file modes, and removes the parts", async () => {
    const tar = fresh("tar");
    const packed = await run(packArgv(tree(), tar, 4096, 1 << 20), { path: noSessionPath }).done;
    const count = Math.ceil(Number(packed.stdout.trim()) / 4096);
    const parts = Array.from({ length: count }, (_, k) => `${tar}.${k}`);
    const into = join(fresh("out"), "nested", "in");
    const ran = await run(extractArgv(into, parts), { path: noSessionPath }).done;
    expect([ran.code, ran.stderr]).toEqual([0, ""]);
    const mode = (name: string) => statSync(join(into, name)).mode & 0o777;
    expect([mode("run.sh"), mode("data.txt"), mode("sub/private.txt")]).toEqual([0o755, 0o644, 0o600]);
    expect(readFileSync(join(into, "sub", "private.txt"), "utf8")).toBe("private\n");
    expect(parts.some((part) => existsSync(part))).toBe(false);
  });

  it("a tar that won't unpack fails and is still removed", async () => {
    const tar = fresh("tar");
    writeFileSync(tar, "not a tar");
    const ran = await run(extractArgv(fresh("out"), [tar]), { path: noSessionPath }).done;
    expect(ran.code).not.toBe(0);
    expect(existsSync(tar)).toBe(false);
  });
});
