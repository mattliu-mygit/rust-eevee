// The only file that imports CoreWeave's SDK. `Sandboxes` is what `methods.ts` needs from
// CoreWeave, each method a thin call into `@coreweave/cwsandbox`; tests replace it with an
// in-memory double. Keep to API that SDK 1.2.0 and 1.3.0 both have.

import { randomBytes } from "node:crypto";

import type { Sandbox, SandboxClient } from "@coreweave/cwsandbox";
import { createSandboxClient } from "@coreweave/cwsandbox/wandb";

import { ContractError, MAX_TAR_BYTES, toKind } from "./errors.js";
import { NOTHING_AT_PATH, extractArgv, packArgv, removeTarArgv } from "./scripts.js";

/**
 * The size of each part `put` and `get` move with one unary `files.write` or `files.read`, under
 * CoreWeave's 32 MiB cap for those calls. Above the cap, and in `readStream` and `writeStream`
 * always, SDK 1.2.0 moves files over a streamed command started with `stdin: false`, which hits the
 * server bug that loses output.
 */
export const PART_BYTES = 16 * 1024 * 1024;

/**
 * How long a sandbox has to reach `running`, counted from its creation, across every `create` that
 * waits on it: 9 minutes, under the contract's 10-minute `create` deadline, so the answer reaches
 * the client before it gives up. The SDK's own default, 60 s, is too short to restore a large
 * snapshot or pull a large image. Counting from the creation rather than from each call means a
 * product's retries of a `no_response` add no more waiting, so its own setup budget still bounds
 * them.
 */
export const START_WAIT_MS = 9 * 60 * 1000;

/** An egress rule: one HTTPS host, or anywhere. */
export type EgressRule = { dnsName: string } | { any: true };

/** CoreWeave's `NetworkOptions`, as far as the contract's three modes use it. */
export interface NetworkOptions {
  denyEgress?: boolean;
  denyIngress?: boolean;
  dnsEgress?: "allow" | "deny";
  egress?: EgressRule[];
}

/** The `create` options `methods.ts` sets, named as in CoreWeave's `SandboxRunOptions`. */
export interface CreateOptions {
  containerImage: string;
  resources: { cpu: string; memory: string };
  maxLifetimeSeconds: number;
  /** `ep-` and the SHA-256 of the idempotency key: unique among active sandboxes. */
  displayName: string;
  tags: string[];
  workingDir: string;
  /** A scratch volume at the workdir, which `snapshot` captures and `from_snapshot` restores. */
  fileSystemSnapshot: { mountPath: string; restoreFromSnapshotId?: string };
  network: NetworkOptions;
  secrets: { store: string; name: string }[];
}

export interface ExecOptions {
  cwd?: string;
  /**
   * Bytes to write to the command's stdin, which CoreWeave never sees closed: once it is, CoreWeave
   * fails a command that neither exits nor writes within 5 seconds. The command learns where its
   * input ends from the bytes themselves (see `stdinFrame` in `scripts.ts`).
   */
  stdin?: AsyncIterable<Uint8Array>;
  /** Each chunk of output, as the bytes the command wrote, in order. */
  onOutput: (stream: "stdout" | "stderr", data: Uint8Array) => void;
  /**
   * Aborting before the start is requested means the command never starts; after, it cancels the
   * SDK's stream, which sends the remote command no signal.
   */
  signal: AbortSignal;
  /** Called just before the SDK is asked to start the command, in the same tick as the check. */
  onStart?: () => void;
}

/** What `list` finds: a sandbox's id, tags, and CoreWeave status. */
export interface Listed {
  id: string;
  tags: string[];
  status: string;
}

/** What CoreWeave echoes of a sandbox's definition, for one this process didn't create. */
export interface Described {
  workdir?: string;
  secrets?: string[];
}

export interface Sandboxes {
  /** Succeeds when the key works. */
  check(): Promise<void>;
  /**
   * Creates a sandbox, waits until it runs, and returns its id. One that isn't running
   * `START_WAIT_MS` after its creation is `no_response`, and is left starting for `findByName`.
   */
  create(options: CreateOptions): Promise<string>;
  /**
   * The id of the active sandbox named `displayName`, waiting until it runs, or `undefined`. One
   * still starting `START_WAIT_MS` after its creation is `no_response`.
   */
  findByName(displayName: string): Promise<string | undefined>;
  describe(id: string): Promise<Described>;
  /** Runs `argv` and answers its exit code once all its output has gone to `onOutput`. */
  exec(id: string, argv: string[], options: ExecOptions): Promise<number>;
  /** Unpacks `tar` into the folder `path`, creating it. */
  writeFiles(id: string, path: string, tar: Uint8Array): Promise<void>;
  /** Packs `path` into a tar; `not_found` when nothing is there, `invalid` past 64 MiB. */
  readFiles(id: string, path: string): Promise<Uint8Array>;
  snapshot(id: string): Promise<string>;
  hasSnapshot(snapshotId: string): Promise<boolean>;
  deleteSnapshot(snapshotId: string): Promise<void>;
  delete(id: string): Promise<void>;
  list(tags: string[]): Promise<Listed[]>;
}

const TERMINAL = new Set(["completed", "failed", "terminated"]);

/**
 * A `Sandboxes` over CoreWeave, authenticated with the Forge API key `key` for the Forge team
 * `team` (the key's default team when `undefined`), through the SDK's W&B entry point, which Forge
 * secret injection needs.
 */
export function createSandboxes(key: string, team: string | undefined): Sandboxes {
  const client = createSandboxClient({ apiKey: key, ...(team === undefined ? {} : { entity: team }), env: {} });
  return sandboxesOver(client);
}

/** A `Sandboxes` over the SDK client `client`. */
export function sandboxesOver(client: SandboxClient): Sandboxes {
  return new CoreWeave(client);
}

/** A frame the SDK's transport hands its command process: output, an exit, or an error. */
interface Frame {
  type: string;
  data?: unknown;
}

/**
 * Takes the command's output frames before the SDK's command process decodes them as UTF-8 text,
 * which turns every byte that isn't UTF-8 into U+FFFD, and hands their bytes to `onOutput`. Other
 * frames go on to the process. The SDK (1.2.0 and 1.3.0) has no public way to read the bytes as
 * they come, but its transport looks up `dispatch` on the process for every frame, starting after
 * a network round trip, so replacing it as `commands.start` returns sees every frame. Returns false,
 * leaving the process as it was, when it has no `dispatch`.
 */
function takeOutput(command: object, onOutput: ExecOptions["onOutput"]): boolean {
  const target = command as { dispatch?: unknown };
  const dispatch = target.dispatch;
  if (typeof dispatch !== "function") return false;
  target.dispatch = (frame: Frame) => {
    if ((frame.type === "stdout" || frame.type === "stderr") && frame.data instanceof Uint8Array) {
      onOutput(frame.type, frame.data.slice());
      return Promise.resolve();
    }
    return dispatch.call(command, frame);
  };
  return true;
}

/**
 * Waits until `sandbox` runs, until `deadline` (in ms since the epoch). Past it the sandbox is
 * `no_response` and left as it is, starting, so a `create` with the same key finds it by name; the
 * caller's own cleanup, by its labels, or its lifetime ends it if none does.
 */
async function running(sandbox: Sandbox, deadline: number): Promise<void> {
  const left = deadline - Date.now();
  try {
    if (left > 0) {
      await sandbox.wait({ timeoutMs: left });
      return;
    }
  } catch (error) {
    if ((error as { code?: unknown }).code !== "timeout_error") throw error;
  }
  throw new ContractError(
    "no_response",
    `sandbox ${sandbox.sandboxId} didn't run within ${START_WAIT_MS / 60_000} minutes of its creation; ` +
      "it is left starting, and a create with the same idempotency key answers it once it runs",
  );
}

class CoreWeave implements Sandboxes {
  private readonly handles = new Map<string, Sandbox>();

  constructor(private readonly client: SandboxClient) {}

  private async sandbox(id: string): Promise<Sandbox> {
    const known = this.handles.get(id);
    if (known !== undefined) return known;
    const sandbox = await this.client.fromId(id);
    this.handles.set(id, sandbox);
    return sandbox;
  }

  async check(): Promise<void> {
    await this.client.list({ pageSize: 1 });
  }

  async create(options: CreateOptions): Promise<string> {
    const deadline = Date.now() + START_WAIT_MS;
    // Waiting here rather than in the SDK's `create`, which stops a sandbox whose wait runs out:
    // a retry with the same key then finds it by name instead of starting over.
    const sandbox = await this.client.create({ ...options, waitUntilRunning: false });
    this.handles.set(sandbox.sandboxId, sandbox);
    await running(sandbox, deadline);
    return sandbox.sandboxId;
  }

  async findByName(displayName: string): Promise<string | undefined> {
    let found;
    try {
      found = await this.client.get(displayName);
    } catch (error) {
      if (toKind(error).kind === "not_found") return undefined;
      throw error;
    }
    if (TERMINAL.has(found.status)) return undefined;
    const sandbox = await this.sandbox(found.sandboxId);
    if (found.status !== "running") {
      // `createdAt` comes from CoreWeave's clock; never wait past this call's own 9 minutes.
      const now = Date.now();
      const created = Math.min(found.createdAt?.getTime() ?? now, now);
      await running(sandbox, created + START_WAIT_MS);
    }
    return found.sandboxId;
  }

  async describe(id: string): Promise<Described> {
    const found = await this.client.get(id);
    if (TERMINAL.has(found.status)) {
      throw new ContractError("not_found", `sandbox ${id} has ended (${found.status})`);
    }
    const containers = found.containers ?? [];
    const primary = containers.find((container) => container.primary === true) ?? containers[0];
    const mount = primary?.volumeMounts?.find((mount) => mount.volume === "workspace");
    return {
      ...(mount === undefined ? {} : { workdir: mount.mountPath }),
      ...(primary?.secrets === undefined
        ? {}
        : { secrets: primary.secrets.map((secret) => secret.envVar ?? secret.name) }),
    };
  }

  async exec(id: string, argv: string[], options: ExecOptions): Promise<number> {
    const sandbox = await this.sandbox(id);
    if (options.signal.aborted) throw new ContractError("provider", "cancelled");
    options.onStart?.();
    // Always open stdin and never close it. SDK 1.2.0 asks the server for no stdin otherwise,
    // which hits a server bug that loses later output; and once stdin is closed, CoreWeave fails a
    // command that neither exits nor writes within 5 seconds (STDIN_CLOSE_GRACE_EXPIRED).
    const command = await sandbox.commands.start(argv, {
      ...(options.cwd === undefined ? {} : { cwd: options.cwd }),
      stdin: true,
    });
    // The SDK rejects this when the stream fails, even if nothing waits yet; handle it at once so
    // the rejection is never unhandled, which would end the process.
    const done = command.wait();
    done.catch(() => {});
    const raw = takeOutput(command, options.onOutput);
    const cancel = () => void command.cancel().catch(() => {});
    if (options.signal.aborted) cancel();
    options.signal.addEventListener("abort", cancel, { once: true });
    try {
      void (async () => {
        try {
          if (options.stdin !== undefined) {
            for await (const chunk of options.stdin) await command.stdin.write(chunk);
          }
        } catch {
          // The command ended or was cancelled; its stdin no longer matters.
        }
      })();
      if (!raw) {
        const encoder = new TextEncoder();
        const drain = async (stream: AsyncIterable<string>, name: "stdout" | "stderr") => {
          for await (const text of stream) options.onOutput(name, encoder.encode(text));
        };
        await Promise.all([drain(command.stdout, "stdout"), drain(command.stderr, "stderr")]);
      }
      return (await done).exitCode;
    } finally {
      options.signal.removeEventListener("abort", cancel);
    }
  }

  /** Runs a helper script, collecting its output. */
  private async run(id: string, argv: string[]): Promise<{ exitCode: number; stdout: string; stderr: string }> {
    const stdout: Uint8Array[] = [];
    const stderr: Uint8Array[] = [];
    const exitCode = await this.exec(id, argv, {
      onOutput: (stream, data) => (stream === "stdout" ? stdout : stderr).push(data),
      signal: new AbortController().signal,
    });
    return { exitCode, stdout: Buffer.concat(stdout).toString(), stderr: Buffer.concat(stderr).toString() };
  }

  async writeFiles(id: string, path: string, tar: Uint8Array): Promise<void> {
    const sandbox = await this.sandbox(id);
    const temporary = `/tmp/.eevee-${randomBytes(8).toString("hex")}.tar`;
    const parts: string[] = [];
    try {
      for (let at = 0; at === 0 || at < tar.length; at += PART_BYTES) {
        const part = `${temporary}.${parts.length}`;
        parts.push(part);
        await sandbox.files.write(part, tar.subarray(at, at + PART_BYTES));
      }
    } catch (error) {
      await this.run(id, removeTarArgv(temporary)).catch(() => {});
      throw error;
    }
    const ran = await this.run(id, extractArgv(path, parts));
    if (ran.exitCode !== 0) {
      throw new ContractError("provider", `can't unpack the tar into ${path}: ${ran.stderr.trim()}`);
    }
  }

  async readFiles(id: string, path: string): Promise<Uint8Array> {
    const sandbox = await this.sandbox(id);
    const temporary = `/tmp/.eevee-${randomBytes(8).toString("hex")}.tar`;
    try {
      const ran = await this.run(id, packArgv(path, temporary, PART_BYTES, MAX_TAR_BYTES));
      if (ran.exitCode === NOTHING_AT_PATH) throw new ContractError("not_found", `nothing at ${path}`);
      const size = Number(ran.stdout.trim());
      if (ran.exitCode !== 0 || ran.stdout.trim() === "" || !Number.isInteger(size)) {
        throw new ContractError("provider", `can't pack ${path}: ${ran.stderr.trim()}`);
      }
      if (size > MAX_TAR_BYTES) {
        throw new ContractError(
          "invalid",
          `the tar of ${path} is ${size} bytes, over the limit of 64 MiB (${MAX_TAR_BYTES} bytes)`,
        );
      }
      const parts: Uint8Array[] = [];
      for (let k = 0; k * PART_BYTES < size; k++) parts.push(await sandbox.files.read(`${temporary}.${k}`));
      const tar = Buffer.concat(parts);
      if (tar.length !== size) {
        throw new ContractError("provider", `the tar of ${path} came back ${tar.length} bytes long; it is ${size}`);
      }
      return tar;
    } finally {
      await this.run(id, removeTarArgv(temporary)).catch(() => {});
    }
  }

  async snapshot(id: string): Promise<string> {
    const sandbox = await this.sandbox(id);
    try {
      return (await sandbox.snapshot()).snapshotId;
    } catch (error) {
      // A failed snapshot stays listed, in state `failed`, until deleted.
      try {
        const left = await this.client.listSnapshots({ sourceSandboxId: id });
        for (const snapshot of left) {
          if (snapshot.state === "failed") await this.client.deleteSnapshot(snapshot.snapshotId, { missingOk: true });
        }
      } catch {
        // Only tidying; the snapshot's own failure is what the caller needs.
      }
      throw error;
    }
  }

  async hasSnapshot(snapshotId: string): Promise<boolean> {
    try {
      const found = await this.client.getSnapshot(snapshotId);
      return found.state !== "failed" && found.state !== "deleting";
    } catch (error) {
      const kind = toKind(error).kind;
      if (kind === "not_found" || kind === "invalid") return false;
      throw error;
    }
  }

  async deleteSnapshot(snapshotId: string): Promise<void> {
    await this.client.deleteSnapshot(snapshotId, { missingOk: true });
  }

  async delete(id: string): Promise<void> {
    this.handles.delete(id);
    await this.client.delete(id, { missingOk: true });
  }

  async list(tags: string[]): Promise<Listed[]> {
    const found = await this.client.listAll({ tags });
    return found.map((sandbox) => ({
      id: sandbox.sandboxId,
      tags: [...sandbox.tags],
      status: sandbox.status ?? "unspecified",
    }));
  }
}
