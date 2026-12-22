// `sdk.ts` over a stand-in for the SDK's client: what it asks CoreWeave to do, and what it makes of
// the answers. The stand-in's command process is shaped like the SDK's own: the SDK's transport
// calls `process.dispatch(frame)` for every frame, and the process decodes output as UTF-8 text.

import type { SandboxClient } from "@coreweave/cwsandbox";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { toKind } from "../src/errors.js";
import { MAX_TAR_BYTES } from "../src/errors.js";
import { HEDGE_AFTER_MS, HEDGE_SUFFIX, START_WAIT_MS, sandboxesOver } from "../src/sdk.js";
import { sdkError } from "./double.js";

type Frame =
  | { type: "ready" }
  | { type: "stdout" | "stderr"; data: Uint8Array }
  | { type: "exit"; exitCode: number }
  | { type: "error"; error: Error };

/** A text queue like the SDK's, ending when closed and failing when failed. */
class TextQueue implements AsyncIterable<string> {
  private readonly items: string[] = [];
  private done = false;
  private error: Error | undefined;
  private wake: (() => void) | undefined;
  push(item: string) {
    this.items.push(item);
    this.wake?.();
  }
  close(error?: Error) {
    this.done = true;
    this.error = error;
    this.wake?.();
  }
  async *[Symbol.asyncIterator]() {
    for (;;) {
      const item = this.items.shift();
      if (item !== undefined) yield item;
      else if (this.error !== undefined) throw this.error;
      else if (this.done) return;
      else await new Promise<void>((resolve) => (this.wake = resolve));
    }
  }
}

/** The SDK's `StreamingCommandProcess`, as far as `sdk.ts` can tell. */
class Process {
  readonly stdout = new TextQueue();
  readonly stderr = new TextQueue();
  readonly writes: Uint8Array[] = [];
  closed = false;
  private resolveWait: (result: { exitCode: number }) => void = () => {};
  private rejectWait: (error: Error) => void = () => {};
  // Like the SDK, the promise exists from the start, so a rejection nobody awaits is unhandled.
  private readonly waited = new Promise<{ exitCode: number }>((resolve, reject) => {
    this.resolveWait = resolve;
    this.rejectWait = reject;
  });
  readonly stdin = {
    write: async (data: Uint8Array) => void this.writes.push(data),
    close: async () => void (this.closed = true),
  };

  async dispatch(frame: Frame): Promise<void> {
    switch (frame.type) {
      case "stdout":
      case "stderr":
        this[frame.type].push(new TextDecoder().decode(frame.data));
        return;
      case "exit":
        this.stdout.close();
        this.stderr.close();
        this.resolveWait({ exitCode: frame.exitCode });
        return;
      case "error":
        this.stdout.close(frame.error);
        this.stderr.close(frame.error);
        this.rejectWait(frame.error);
        return;
    }
  }

  wait() {
    return this.waited;
  }

  async cancel() {}
}

/** What the stand-in CoreWeave answers a command with. */
type Answer = { stdout?: Uint8Array[]; stderr?: Uint8Array[]; exit?: number; error?: Error };

class Fake {
  readonly started: { argv: string[]; options: { stdin?: boolean; cwd?: string }; process: Process }[] = [];
  readonly files = new Map<string, Uint8Array>();
  readonly fileCalls: string[] = [];
  readonly deletedSnapshots: string[] = [];
  answer: (argv: string[]) => Answer = () => ({ exit: 0 });
  snapshot: () => Promise<{ snapshotId: string }> = async () => ({ snapshotId: "snap-1" });
  snapshots: { snapshotId: string; state: string }[] = [];
  /** Set to drop `dispatch`, as an SDK without it would. */
  noDispatch = false;

  client(): SandboxClient {
    const sandbox = {
      commands: {
        start: async (argv: string[], options: { stdin?: boolean; cwd?: string }) => {
          const process = new Process();
          this.started.push({ argv, options, process });
          const answer = this.answer(argv);
          const frames: Frame[] = [
            { type: "ready" },
            ...(answer.stdout ?? []).map((data) => ({ type: "stdout" as const, data })),
            ...(answer.stderr ?? []).map((data) => ({ type: "stderr" as const, data })),
            answer.error === undefined ? { type: "exit" as const, exitCode: answer.exit ?? 0 } : { type: "error" as const, error: answer.error },
          ];
          // The transport calls the process's dispatch, which it looks up for every frame.
          const dispatch = (frame: Frame) => (process as unknown as { dispatch: (frame: Frame) => Promise<void> }).dispatch(frame);
          if (this.noDispatch) {
            const own = process.dispatch.bind(process);
            Object.defineProperty(process, "dispatch", { value: undefined, writable: true });
            setTimeout(async () => {
              for (const frame of frames) await own(frame);
            }, 1);
          } else {
            setTimeout(async () => {
              for (const frame of frames) await dispatch(frame);
            }, 1);
          }
          return process;
        },
      },
      files: {
        read: async (path: string) => {
          this.fileCalls.push(`read ${path}`);
          const data = this.files.get(path);
          if (data === undefined) throw sdkError(`no file ${path}`, { code: "not_found" });
          return data;
        },
        write: async (path: string, data: Uint8Array) => {
          this.fileCalls.push(`write ${path} ${data.length}`);
          this.files.set(path, data);
        },
        readStream: () => {
          throw new Error("readStream isn't used");
        },
        writeStream: async () => {
          throw new Error("writeStream isn't used");
        },
      },
      snapshot: () => this.snapshot(),
    };
    return {
      fromId: async () => sandbox,
      listSnapshots: async () => this.snapshots,
      deleteSnapshot: async (id: string) => void this.deletedSnapshots.push(id),
    } as unknown as SandboxClient;
  }
}

const ID = "00000000-0000-4000-8000-000000000001";
const never = new AbortController().signal;

let stray: unknown[] = [];
const onStray = (reason: unknown) => stray.push(reason);
beforeEach(() => {
  stray = [];
  process.on("unhandledRejection", onStray);
});
afterEach(() => {
  process.off("unhandledRejection", onStray);
});

describe("exec", () => {
  it("passes output on as the bytes the command wrote, not the SDK's UTF-8 text", async () => {
    const fake = new Fake();
    fake.answer = () => ({ stdout: [Uint8Array.of(104, 105, 0xff, 0x80)], stderr: [Uint8Array.of(0xfe, 10)], exit: 3 });
    const got: [string, number[]][] = [];
    const code = await sandboxesOver(fake.client()).exec(ID, ["cat"], {
      onOutput: (stream, data) => got.push([stream, [...data]]),
      signal: never,
    });
    expect(code).toBe(3);
    expect(got).toEqual([
      ["stdout", [104, 105, 0xff, 0x80]],
      ["stderr", [0xfe, 10]],
    ]);
  });

  it("falls back to the SDK's text when its process has no dispatch to read frames from", async () => {
    const fake = new Fake();
    fake.noDispatch = true;
    fake.answer = () => ({ stdout: [Buffer.from("héllo\n")], exit: 0 });
    const got: string[] = [];
    await sandboxesOver(fake.client()).exec(ID, ["cat"], {
      onOutput: (_stream, data) => got.push(Buffer.from(data).toString()),
      signal: never,
    });
    expect(got.join("")).toBe("héllo\n");
  });

  it("starts every command with stdin open, writes what it is given, and never closes it", async () => {
    const fake = new Fake();
    const sandboxes = sandboxesOver(fake.client());
    await sandboxes.exec(ID, ["true"], { onOutput: () => {}, signal: never });
    async function* chunks() {
      yield Buffer.from("a");
      yield Buffer.from("b");
    }
    await sandboxes.exec(ID, ["cat"], { stdin: chunks(), onOutput: () => {}, signal: never });
    await new Promise((resolve) => setTimeout(resolve, 10));
    const [first, second] = fake.started;
    expect([first!.options.stdin, second!.options.stdin]).toEqual([true, true]);
    expect(first!.process.writes).toEqual([]);
    expect(second!.process.writes.map((chunk) => Buffer.from(chunk).toString())).toEqual(["a", "b"]);
    expect([first!.process.closed, second!.process.closed]).toEqual([false, false]);
  });

  it("a command whose stream fails answers the error and leaves no rejection unhandled", async () => {
    const fake = new Fake();
    fake.answer = () => ({
      error: sdkError("Streaming command failed: the sandbox is not running", {
        code: "transport_error",
        transportCode: "FAILED_PRECONDITION",
        reason: "CWSANDBOX_SANDBOX_NOT_RUNNING",
      }),
    });
    let error: unknown;
    try {
      await sandboxesOver(fake.client()).exec(ID, ["true"], { onOutput: () => {}, signal: never });
    } catch (caught) {
      error = caught;
    }
    expect(toKind(error).kind).toBe("not_found");
    await new Promise((resolve) => setTimeout(resolve, 10));
    expect(stray).toEqual([]);
  });
});

describe("files", () => {
  it("get packs the path into one tar, reads it with files.read, and removes it", async () => {
    const fake = new Fake();
    const tar = Buffer.alloc(40 * 1024 * 1024 + 5, 7);
    fake.answer = (argv) => {
      if (argv[2]?.includes("tar -c")) {
        fake.files.set(argv[5]!, tar);
        return { stdout: [Buffer.from(`${tar.length}\n`)], exit: 0 };
      }
      return { exit: 0 };
    };
    const got = await sandboxesOver(fake.client()).readFiles(ID, "/workspace");
    expect(Buffer.compare(Buffer.from(got), tar)).toBe(0);
    const [pack] = fake.started;
    expect(pack!.argv.slice(4)).toEqual(["/workspace", pack!.argv[5], String(MAX_TAR_BYTES)]);
    expect(fake.fileCalls).toEqual([`read ${pack!.argv[5]}`]);
    const remove = fake.started.at(-1)!;
    expect(remove.argv).toEqual(["sh", "-c", 'rm -f "$1" "$1".*', "sh", pack!.argv[5]]);
  });

  it("get of a tar that comes back short is provider", async () => {
    const fake = new Fake();
    fake.answer = (argv) => {
      if (argv[2]?.includes("tar -c")) {
        fake.files.set(argv[5]!, Buffer.alloc(10));
        return { stdout: [Buffer.from("11\n")], exit: 0 };
      }
      return { exit: 0 };
    };
    await expect(sandboxesOver(fake.client()).readFiles(ID, "/x")).rejects.toMatchObject({
      kind: "provider",
      message: expect.stringContaining("came back 10 bytes long"),
    });
  });

  it("get of nothing is not_found, and of a tar over 64 MiB is invalid", async () => {
    const fake = new Fake();
    fake.answer = (argv) => (argv[2]?.includes("tar -c") ? { exit: 4 } : { exit: 0 });
    const sandboxes = sandboxesOver(fake.client());
    expect(toKind(await sandboxes.readFiles(ID, "/x").catch((error) => error)).kind).toBe("not_found");
    fake.answer = (argv) =>
      argv[2]?.includes("tar -c") ? { stdout: [Buffer.from(`${MAX_TAR_BYTES + 1}\n`)], exit: 0 } : { exit: 0 };
    expect(toKind(await sandboxes.readFiles(ID, "/x").catch((error) => error)).kind).toBe("invalid");
  });

  it("put writes the tar with one files.write, then unpacks it", async () => {
    const fake = new Fake();
    const tar = Buffer.alloc(40 * 1024 * 1024 + 5, 9);
    await sandboxesOver(fake.client()).writeFiles(ID, "/workspace/in", tar);
    const [extract] = fake.started;
    expect(extract!.argv.slice(4)).toEqual(["/workspace/in", extract!.argv[5]]);
    expect(fake.fileCalls).toEqual([`write ${extract!.argv[5]} ${tar.length}`]);
  });
});

describe("snapshot", () => {
  it("a failed snapshot removes the failed records it left and fails as CoreWeave said", async () => {
    const fake = new Fake();
    fake.snapshot = async () => {
      throw sdkError("File-system snapshot 's-1' failed: CWSANDBOX_FSS_TRANSPORT_FAILED.", {
        code: "transport_error",
        reason: "CWSANDBOX_FSS_TRANSPORT_FAILED",
      });
    };
    fake.snapshots = [
      { snapshotId: "s-1", state: "failed" },
      { snapshotId: "s-0", state: "ready" },
    ];
    const error = await sandboxesOver(fake.client()).snapshot(ID).catch((caught) => caught);
    expect((error as { reason: string }).reason).toBe("CWSANDBOX_FSS_TRANSPORT_FAILED");
    expect(fake.deletedSnapshots).toEqual(["s-1"]);
  });
});

/**
 * CoreWeave's side of sandboxes that take a while to start, as the SDK's client sees them, on vitest's
 * fake clock. A wait ends once its sandbox runs, or gives up after its `timeoutMs`, or the SDK's
 * default of 60 s; `create` without `waitUntilRunning: false` waits and stops a sandbox that didn't
 * run, as the SDK's does.
 */
class Starting {
  readonly creates: Record<string, unknown>[] = [];
  readonly waits: (number | undefined)[] = [];
  readonly stopped: string[] = [];
  readonly deleted: string[] = [];
  readonly sandboxes = new Map<string, { name: string; createdAt: Date; runsAt: number; status: string }>();
  /** How long after its creation each new sandbox runs, in order; the last repeats. */
  startsInMs: number[] = [0];
  /** Set to fail each create after the first, as CoreWeave out of room would. */
  refuseSecond = false;

  /** A sandbox named `name`, created `agoMs` ago, which runs `runsInMs` from now. */
  add(name: string, agoMs: number, runsInMs: number): string {
    const id = `00000000-0000-4000-8000-${String(this.sandboxes.size + 1).padStart(12, "0")}`;
    const now = Date.now();
    this.sandboxes.set(id, { name, createdAt: new Date(now - agoMs), runsAt: now + runsInMs, status: "creating" });
    return id;
  }

  private handle(id: string) {
    return {
      sandboxId: id,
      wait: async (options?: { timeoutMs?: number }) => {
        this.waits.push(options?.timeoutMs);
        const sandbox = this.sandboxes.get(id)!;
        const limit = options?.timeoutMs ?? 60_000;
        const runsIn = sandbox.runsAt - Date.now();
        await new Promise((resolve) => setTimeout(resolve, Math.max(0, Math.min(runsIn, limit))));
        if (runsIn > limit) {
          throw sdkError(`Timed out waiting for sandbox '${id}' to reach status 'running'.`, { code: "timeout_error" });
        }
        if (sandbox.status !== "terminated") sandbox.status = "running";
      },
    };
  }

  client(): SandboxClient {
    return {
      create: async (options: { displayName: string; waitUntilRunning?: boolean; timeoutMs?: number }) => {
        if (this.refuseSecond && this.creates.length > 0) throw sdkError("no room", { code: "quota" });
        const startsIn = this.startsInMs[Math.min(this.creates.length, this.startsInMs.length - 1)]!;
        this.creates.push(options);
        const id = this.add(options.displayName, 0, startsIn);
        const sandbox = this.handle(id);
        if (options.waitUntilRunning !== false) {
          try {
            await sandbox.wait(options.timeoutMs === undefined ? {} : { timeoutMs: options.timeoutMs });
          } catch (error) {
            this.stopped.push(id);
            this.sandboxes.get(id)!.status = "terminated";
            throw error;
          }
        }
        return sandbox;
      },
      get: async (name: string) => {
        for (const [id, sandbox] of this.sandboxes) {
          if (sandbox.name === name && sandbox.status !== "terminated") {
            return { sandboxId: id, status: sandbox.status, createdAt: sandbox.createdAt };
          }
        }
        throw sdkError(`sandbox ${name} not found`, { code: "not_found" });
      },
      fromId: async (id: string) => this.handle(id),
      delete: async (id: string) => {
        this.deleted.push(id);
        this.sandboxes.get(id)!.status = "terminated";
      },
    } as unknown as SandboxClient;
  }

  /** The ids of the sandboxes, in the order they were created. */
  ids(): string[] {
    return [...this.sandboxes.keys()];
  }
}

/** `create`'s options, as `methods.ts` builds them, for a sandbox named `name`. */
function createOptions(name: string) {
  return {
    containerImage: "python:3.12-slim",
    resources: { cpu: "1", memory: "1Gi" },
    maxLifetimeSeconds: 3600,
    displayName: name,
    tags: [],
    workingDir: "/workspace",
    fileSystemSnapshot: { mountPath: "/workspace" },
    network: {},
    secrets: [],
  };
}

/** What `promise` settles to once the fake clock has run every timer, or the error it failed with. */
async function settled<T>(promise: Promise<T>): Promise<T | unknown> {
  const caught = promise.catch((error: unknown) => error);
  await vi.runAllTimersAsync();
  return caught;
}

describe("create", () => {
  beforeEach(() => {
    vi.useFakeTimers({ toFake: ["Date", "setTimeout", "clearTimeout"] });
  });
  afterEach(() => {
    vi.useRealTimers();
  });

  it("answers a sandbox that runs within 90 s with no second one", async () => {
    const fake = new Starting();
    fake.startsInMs = [30_000];
    expect(await settled(sandboxesOver(fake.client()).create(createOptions("ep-quick")))).toBe(fake.ids()[0]);
    expect(START_WAIT_MS).toBe(3 * 60_000);
    expect(HEDGE_AFTER_MS).toBe(90_000);
    expect(fake.creates).toHaveLength(1);
    expect(fake.creates[0]).toMatchObject({ displayName: "ep-quick", waitUntilRunning: false });
    expect(fake.waits).toEqual([HEDGE_AFTER_MS]);
    expect(fake.deleted).toEqual([]);
  });

  it("after 90 s creates a second sandbox, answers the one that runs first, and deletes the other", async () => {
    const fake = new Starting();
    fake.startsInMs = [10 * 60_000, 20_000];
    const id = await settled(sandboxesOver(fake.client()).create(createOptions("ep-slow")));
    const [first, second] = fake.ids();
    expect(id).toBe(second);
    expect(fake.creates.map((c) => c.displayName)).toEqual(["ep-slow", `ep-slow${HEDGE_SUFFIX}`]);
    expect(fake.creates[1]).toMatchObject({ waitUntilRunning: false, containerImage: "python:3.12-slim" });
    expect(fake.deleted).toEqual([first]);
    // A retry with the same key finds the second by name once the first is gone.
    expect(await settled(sandboxesOver(fake.client()).findByName("ep-slow"))).toBe(second);
  });

  it("deletes the second when the first runs before it", async () => {
    const fake = new Starting();
    fake.startsInMs = [100_000, 5 * 60_000];
    const id = await settled(sandboxesOver(fake.client()).create(createOptions("ep-first")));
    const [first, second] = fake.ids();
    expect(id).toBe(first);
    expect(fake.deleted).toEqual([second]);
  });

  it("waits on the first alone when the second can't be created", async () => {
    const fake = new Starting();
    fake.startsInMs = [120_000];
    fake.refuseSecond = true;
    expect(await settled(sandboxesOver(fake.client()).create(createOptions("ep-alone")))).toBe(fake.ids()[0]);
    expect(fake.deleted).toEqual([]);
  });

  it("is no_response once neither runs within 3 minutes, and deletes both so a retry starts over", async () => {
    const fake = new Starting();
    fake.startsInMs = [20 * 60_000];
    const sandboxes = sandboxesOver(fake.client());
    const started = Date.now();
    const error = await settled(sandboxes.create(createOptions("ep-stuck")));
    expect(Date.now() - started).toBe(START_WAIT_MS);
    expect(toKind(error).kind).toBe("no_response");
    expect(toKind(error).message).toMatch(/didn't run within 3 minutes of its creation; it is deleted/);
    expect(fake.deleted).toEqual(fake.ids());
    expect(fake.ids()).toHaveLength(2);
    expect(fake.stopped).toEqual([]);
    expect(await settled(sandboxes.findByName("ep-stuck"))).toBeUndefined();
  });

  it("a wait that fails otherwise fails the create, and deletes what it made", async () => {
    const fake = new Starting();
    fake.startsInMs = [20 * 60_000];
    const client = fake.client();
    const fromId = client.create.bind(client);
    (client as { create: unknown }).create = async (options: Parameters<typeof fromId>[0]) => {
      const sandbox = await fromId(options);
      return { ...sandbox, wait: async () => Promise.reject(sdkError("sandbox failed", { code: "sandbox_failed" })) };
    };
    const error = await settled(sandboxesOver(client).create(createOptions("ep-failed")));
    expect((error as Error).message).toBe("sandbox failed");
    expect(fake.deleted).toEqual(fake.ids());
  });

  it("a retry waits on a sandbox still starting only for what is left of its 3 minutes", async () => {
    const fake = new Starting();
    const id = fake.add("ep-retry", 60_000, 60_000);
    expect(await settled(sandboxesOver(fake.client()).findByName("ep-retry"))).toBe(id);
    expect(fake.waits).toEqual([START_WAIT_MS - 60_000]);
  });

  it("a retry of a sandbox still starting past its 3 minutes is no_response at once, and left starting", async () => {
    const fake = new Starting();
    const id = fake.add("ep-late", 4 * 60_000, 60_000);
    const error = await settled(sandboxesOver(fake.client()).findByName("ep-late"));
    expect(toKind(error).kind).toBe("no_response");
    expect(toKind(error).message).toContain(id);
    expect(fake.waits).toEqual([]);
    // Once it runs, a retry answers it.
    fake.sandboxes.get(id)!.status = "running";
    expect(await settled(sandboxesOver(fake.client()).findByName("ep-late"))).toBe(id);
  });

  it("a sandbox whose creation CoreWeave's clock puts in the future gets no more than 3 minutes", async () => {
    const fake = new Starting();
    fake.add("ep-ahead", -60_000, 20 * 60_000);
    const error = await settled(sandboxesOver(fake.client()).findByName("ep-ahead"));
    expect(toKind(error).kind).toBe("no_response");
    expect(fake.waits).toEqual([START_WAIT_MS]);
  });
});
