// An in-memory stand-in for CoreWeave behind the `Sandboxes` interface: no test calls CoreWeave.

import type { CreateOptions, Described, ExecOptions, Listed, Sandboxes } from "../src/sdk.js";

/** A double of an SDK error: an `Error` with the fields `@coreweave/cwsandbox` errors carry. */
export function sdkError(message: string, fields: Record<string, unknown>): Error {
  return Object.assign(new Error(message), fields);
}

export interface Sandbox {
  id: string;
  options: CreateOptions;
  /** The secrets' values, as CoreWeave would inject them. */
  env: Record<string, string>;
  files: Map<string, Uint8Array>;
  alive: boolean;
}

/** Runs one command: the argv `Methods` built, and the options it passed. */
export type ExecHandler = (sandbox: Sandbox, argv: string[], options: ExecOptions) => Promise<number>;

export class DoubleSandboxes implements Sandboxes {
  readonly created: CreateOptions[] = [];
  readonly execs: { id: string; argv: string[]; cwd: string | undefined }[] = [];
  readonly sandboxes = new Map<string, Sandbox>();
  readonly snapshots = new Map<string, Map<string, Uint8Array>>();
  readonly deleted: string[] = [];
  /** Secrets the Forge team has. */
  readonly secretValues: Record<string, string> = { DEVIN_TOKEN: "tok-123" };
  /** How `exec` runs a command; by default it exits 0 with no output. */
  onExec: ExecHandler = async () => 0;
  /** Errors the next snapshots fail with, in order. */
  readonly snapshotFailures: Error[] = [];
  /** When set, `delete` fails with it. */
  deleteError: Error | undefined;
  /** Runs before `create` makes a sandbox; may throw. */
  beforeCreate: (options: CreateOptions) => void = () => {};
  private next = 0;

  newId(): string {
    this.next += 1;
    return `00000000-0000-4000-8000-${String(this.next).padStart(12, "0")}`;
  }

  async check(): Promise<void> {}

  async create(options: CreateOptions): Promise<string> {
    this.created.push(options);
    this.beforeCreate(options);
    for (const sandbox of this.sandboxes.values()) {
      if (sandbox.alive && sandbox.options.displayName === options.displayName) {
        throw sdkError(`create failed: display name ${options.displayName} is in use`, {
          code: "transport_error",
          reason: "CWSANDBOX_SANDBOX_DISPLAY_NAME_IN_USE",
        });
      }
    }
    const env: Record<string, string> = {};
    for (const secret of options.secrets) {
      const value = this.secretValues[secret.name];
      if (value === undefined) {
        throw sdkError("create failed: one or more W&B secrets not found", { code: "sandbox_failed" });
      }
      env[secret.name] = value;
    }
    const restore = options.fileSystemSnapshot.restoreFromSnapshotId;
    const files = new Map(restore === undefined ? [] : this.snapshots.get(restore) ?? []);
    const id = this.newId();
    this.sandboxes.set(id, { id, options, env, files, alive: true });
    return id;
  }

  async findByName(displayName: string): Promise<string | undefined> {
    for (const sandbox of this.sandboxes.values()) {
      if (sandbox.alive && sandbox.options.displayName === displayName) return sandbox.id;
    }
    return undefined;
  }

  private live(id: string): Sandbox {
    const sandbox = this.sandboxes.get(id);
    if (sandbox === undefined || !sandbox.alive) {
      throw sdkError(`sandbox ${id} not found`, { code: "not_found", reason: "CWSANDBOX_SANDBOX_NOT_FOUND" });
    }
    return sandbox;
  }

  async describe(id: string): Promise<Described> {
    const sandbox = this.live(id);
    return {
      workdir: sandbox.options.fileSystemSnapshot.mountPath,
      secrets: sandbox.options.secrets.map((secret) => secret.name),
      dnsDenied: sandbox.options.network.dnsEgress === "deny",
    };
  }

  /** When set, every `exec` waits for it first, like the SDK's round trips before a start. */
  startGate: Promise<void> | undefined;

  /** Like `sdk.ts`: a command whose signal aborted before its start is never started. */
  async exec(id: string, argv: string[], options: ExecOptions): Promise<number> {
    const sandbox = this.live(id);
    await this.startGate;
    if (options.signal.aborted) {
      throw sdkError("cancelled before it started", { code: "transport_error" });
    }
    options.onStart?.();
    this.execs.push({ id, argv, cwd: options.cwd });
    return this.onExec(sandbox, argv, options);
  }

  async writeFiles(id: string, path: string, tar: Uint8Array): Promise<void> {
    this.live(id).files.set(path, tar);
  }

  async readFiles(id: string, path: string): Promise<Uint8Array> {
    const tar = this.live(id).files.get(path);
    if (tar === undefined) throw sdkError(`nothing at ${path}`, { code: "not_found" });
    return tar;
  }

  async snapshot(id: string): Promise<string> {
    const sandbox = this.live(id);
    const failure = this.snapshotFailures.shift();
    if (failure !== undefined) throw failure;
    const snapshotId = `snap-${this.snapshots.size + 1}`;
    this.snapshots.set(snapshotId, new Map(sandbox.files));
    return snapshotId;
  }

  async hasSnapshot(snapshotId: string): Promise<boolean> {
    return this.snapshots.has(snapshotId);
  }

  async deleteSnapshot(snapshotId: string): Promise<void> {
    this.snapshots.delete(snapshotId);
  }

  async delete(id: string): Promise<void> {
    if (this.deleteError !== undefined) throw this.deleteError;
    this.deleted.push(id);
    const sandbox = this.sandboxes.get(id);
    if (sandbox !== undefined) sandbox.alive = false;
  }

  async list(tags: string[]): Promise<Listed[]> {
    return [...this.sandboxes.values()]
      .filter((sandbox) => sandbox.alive && tags.every((tag) => sandbox.options.tags.includes(tag)))
      .map((sandbox) => ({ id: sandbox.id, tags: [...sandbox.options.tags], status: "running" }));
  }
}

/** The command a user asked for, from the argv `Methods` wraps it in. */
export function userCommand(argv: string[]): string[] {
  // ["sh", "-c", <outer>, "sh", <inner>, <pidfile>, ...command]
  return argv.slice(6);
}

/** Whether `argv` is the command that stops another command's process group. */
export function isKill(argv: string[]): boolean {
  return argv[0] === "sh" && argv[2] !== undefined && argv[2].includes("kill");
}
