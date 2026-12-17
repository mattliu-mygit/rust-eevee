// The shell scripts behind exec, timeout, cancel, put, and get, run with the local /bin/sh.
//
// `setsid -w` is util-linux; macOS lacks it. The "session" runs put `setsid` on PATH: the system's
// when it has `-w`, else test/fixtures/session/setsid, a perl stand-in that does the same (fork, a
// new session in the child, wait). The "no session" runs put a `setsid` that fails first on PATH,
// so the scripts take their fallback path.

import { spawn, spawnSync } from "node:child_process";
import { existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, statSync, writeFileSync, chmodSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";

import { afterAll, describe, expect, it } from "vitest";

import { commandArgv, extractArgv, killArgv, packArgv } from "../src/scripts.js";

const fixtures = resolve(import.meta.dirname, "fixtures");
const nativeSetsid = spawnSync("setsid", ["-w", "true"]).status === 0;
const hasPerl = spawnSync("perl", ["-e", "1"]).status === 0;
const sessionPath = nativeSetsid ? process.env.PATH! : `${join(fixtures, "session")}:${process.env.PATH}`;
const noSessionPath = `${join(fixtures, "no-session")}:${process.env.PATH}`;
const canSession = nativeSetsid || hasPerl;

const scratch = mkdtempSync(join(tmpdir(), "coreweave-scripts-"));
afterAll(() => rmSync(scratch, { recursive: true, force: true }));
let n = 0;
const fresh = (name: string) => join(scratch, `${++n}-${name}`);

interface Ran {
  code: number | null;
  signal: NodeJS.Signals | null;
  stdout: string;
  stderr: string;
}

/** Runs `argv` as the provider would have CoreWeave run it, feeding `input` to its stdin. */
function run(argv: string[], options: { path: string; input?: string; cwd?: string }): { done: Promise<Ran>; pid: number } {
  const child = spawn(argv[0]!, argv.slice(1), {
    env: { ...process.env, PATH: options.path },
    cwd: options.cwd ?? scratch,
    stdio: ["pipe", "pipe", "pipe"],
  });
  let stdout = "";
  let stderr = "";
  child.stdout.on("data", (chunk: Buffer) => (stdout += chunk));
  child.stderr.on("data", (chunk: Buffer) => (stderr += chunk));
  child.stdin.on("error", () => {});
  child.stdin.end(options.input ?? "");
  const done = new Promise<Ran>((resolve) =>
    child.on("close", (code, signal) => resolve({ code, signal, stdout, stderr })),
  );
  return { done, pid: child.pid! };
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
];

describe.each(paths)("commandArgv %s", (_name, path, runnable) => {
  const it_ = runnable ? it : it.skip;

  it_("passes the command's exit code through and removes the pid file", async () => {
    const pidfile = fresh("pid");
    const ran = await run(commandArgv(["sh", "-c", "echo out; echo err >&2; exit 3"], {}, pidfile, false), { path }).done;
    expect([ran.code, ran.stdout, ran.stderr]).toEqual([3, "out\n", "err\n"]);
    expect(existsSync(pidfile)).toBe(false);
  });

  it_("a command killed by a signal exits 128 plus its number", async () => {
    const ran = await run(commandArgv(["sh", "-c", "kill -TERM $$"], {}, fresh("pid"), false), { path }).done;
    expect(ran.code).toBe(143);
  });

  it_("without stdin the command reads /dev/null; with it, the bytes sent", async () => {
    const without = await run(commandArgv(["cat"], {}, fresh("pid"), false), { path, input: "hello\n" }).done;
    expect([without.code, without.stdout]).toEqual([0, ""]);
    const withStdin = await run(commandArgv(["cat"], {}, fresh("pid"), true), { path, input: "hello\n" }).done;
    expect([withStdin.code, withStdin.stdout]).toEqual([0, "hello\n"]);
  });

  it_("env values keep spaces, quotes, newlines, $, and =", async () => {
    const env = { A: "two words", B: `it's "quoted"`, C: "line1\nline2", D: "$HOME `x` \\", E: "a=b" };
    const ran = await run(
      commandArgv(["sh", "-c", 'printf "%s|%s|%s|%s|%s" "$A" "$B" "$C" "$D" "$E"'], env, fresh("pid"), false),
      { path },
    ).done;
    expect(ran.stdout).toBe(Object.values(env).join("|"));
  });

  it_("a kill sent before the pid is written means the command never runs", async () => {
    const pidfile = fresh("pid");
    const marker = fresh("ran");
    const kill = await run(killArgv(pidfile), { path }).done;
    expect(kill.code).toBe(0);
    const ran = await run(commandArgv(["sh", "-c", 'touch "$0"', marker], {}, pidfile, false), { path }).done;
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
      commandArgv(["sh", "-c", 'sleep 300 & echo $! >"$0"; sleep 301', background], {}, pidfile, false),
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
    const command = run(commandArgv(["sh", "-c", 'echo $$ >"$0"; exec sleep 300', commandPid], {}, pidfile, false), {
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

  it("nothing at the path exits 4", async () => {
    const ran = await run(packArgv(fresh("missing"), fresh("tar")), { path: noSessionPath }).done;
    expect(ran.code).toBe(4);
  });

  it("packs a folder's contents relative to it, and prints the tar's size", async () => {
    const tar = fresh("tar");
    const ran = await run(packArgv(tree(), tar), { path: noSessionPath }).done;
    expect(ran.code).toBe(0);
    expect(Number(ran.stdout.trim())).toBe(statSync(tar).size);
    expect(entries(tar)).toEqual(["data.txt", "run.sh", "sub/private.txt"]);
  });

  it("packs a single file as one entry named by the file's name", async () => {
    const tar = fresh("tar");
    const ran = await run(packArgv(join(tree(), "data.txt"), tar), { path: noSessionPath }).done;
    expect(ran.code).toBe(0);
    expect(entries(tar)).toEqual(["data.txt"]);
  });

  it("extracts into a folder it creates, keeping file modes, and removes the tar", async () => {
    const tar = fresh("tar");
    await run(packArgv(tree(), tar), { path: noSessionPath }).done;
    const into = join(fresh("out"), "nested", "in");
    const ran = await run(extractArgv(into, tar), { path: noSessionPath }).done;
    expect([ran.code, ran.stderr]).toEqual([0, ""]);
    const mode = (name: string) => statSync(join(into, name)).mode & 0o777;
    expect([mode("run.sh"), mode("data.txt"), mode("sub/private.txt")]).toEqual([0o755, 0o644, 0o600]);
    expect(readFileSync(join(into, "sub", "private.txt"), "utf8")).toBe("private\n");
    expect(existsSync(tar)).toBe(false);
  });

  it("a tar that won't unpack fails and is still removed", async () => {
    const tar = fresh("tar");
    writeFileSync(tar, "not a tar");
    const ran = await run(extractArgv(fresh("out"), tar), { path: noSessionPath }).done;
    expect(ran.code).not.toBe(0);
    expect(existsSync(tar)).toBe(false);
  });
});
