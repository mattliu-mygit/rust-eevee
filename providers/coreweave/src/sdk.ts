// The only file that imports CoreWeave's SDK. `Sandboxes` is what `methods.ts` needs from
// CoreWeave, each method a thin call into `@coreweave/cwsandbox`; tests replace it with an
// in-memory double. Keep to API that SDK 1.2.0 and 1.3.0 both have.

import { randomBytes } from "node:crypto";

import type { Sandbox, SandboxClient } from "@coreweave/cwsandbox";
import { createSandboxClient } from "@coreweave/cwsandbox/wandb";

import { ContractError, MAX_TAR_BYTES, toKind } from "./errors.js";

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
  /** Bytes for the command's stdin; it closes when the iteration ends. */
  stdin?: AsyncIterable<Uint8Array>;
  /** Each chunk of output, as the SDK's UTF-8 text, in order per stream. */
  onOutput: (stream: "stdout" | "stderr", text: string) => void;
  /** Aborting cancels the command. */
  signal: AbortSignal;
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
  /** Creates a sandbox, waits until it runs, and returns its id. */
  create(options: CreateOptions): Promise<string>;
  /** The id of the active sandbox named `displayName`, waiting until it runs, or `undefined`. */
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

/** Unpacks the tar at `$2` into `$1`, keeping modes, then removes it. */
const EXTRACT = 'mkdir -p "$1" && tar -x -p -o -f "$2" -C "$1"; s=$?; rm -f "$2"; exit $s';

/**
 * Packs `$1` into the tar `$2` (a folder's contents, or one file by its name) and prints its size;
 * exits 4 when nothing is at `$1`.
 */
const PACK = [
  'p=$1; t=$2',
  'if [ -d "$p" ]; then tar -c -f "$t" -C "$p" . || exit 5',
  'elif [ -e "$p" ] || [ -L "$p" ]; then tar -c -f "$t" -C "$(dirname "$p")" -- "$(basename "$p")" || exit 5',
  "else exit 4; fi",
  'wc -c <"$t"',
].join("\n");

/**
 * A `Sandboxes` over CoreWeave, authenticated with the Forge API key `key` for the Forge team
 * `team` (the key's default team when `undefined`), through the SDK's W&B entry point, which Forge
 * secret injection needs.
 */
export function createSandboxes(key: string, team: string | undefined): Sandboxes {
  const client = createSandboxClient({ apiKey: key, ...(team === undefined ? {} : { entity: team }), env: {} });
  return new CoreWeave(client);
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
    const sandbox = await this.client.create(options);
    this.handles.set(sandbox.sandboxId, sandbox);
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
    if (found.status !== "running") await sandbox.wait();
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
    // Always open stdin, closing it when the caller has none: SDK 1.2.0 asks the server for no
    // stdin otherwise, which hits a server bug that loses later output. The caller's command
    // reads /dev/null when it has no stdin.
    const command = await sandbox.commands.start(argv, {
      ...(options.cwd === undefined ? {} : { cwd: options.cwd }),
      stdin: true,
    });
    const cancel = () => void command.cancel().catch(() => {});
    if (options.signal.aborted) cancel();
    options.signal.addEventListener("abort", cancel, { once: true });
    try {
      void (async () => {
        try {
          if (options.stdin !== undefined) {
            for await (const chunk of options.stdin) await command.stdin.write(chunk);
          }
          await command.stdin.close();
        } catch {
          // The command ended or was cancelled; its stdin no longer matters.
        }
      })();
      const drain = async (stream: AsyncIterable<string>, name: "stdout" | "stderr") => {
        for await (const text of stream) options.onOutput(name, text);
      };
      await Promise.all([drain(command.stdout, "stdout"), drain(command.stderr, "stderr")]);
      const result = await command.wait();
      return result.exitCode;
    } finally {
      options.signal.removeEventListener("abort", cancel);
    }
  }

  /** Runs a helper script, collecting its output. */
  private async run(id: string, argv: string[]): Promise<{ exitCode: number; stdout: string; stderr: string }> {
    let stdout = "";
    let stderr = "";
    const exitCode = await this.exec(id, argv, {
      onOutput: (stream, text) => {
        if (stream === "stdout") stdout += text;
        else stderr += text;
      },
      signal: new AbortController().signal,
    });
    return { exitCode, stdout, stderr };
  }

  async writeFiles(id: string, path: string, tar: Uint8Array): Promise<void> {
    const sandbox = await this.sandbox(id);
    const temporary = `/tmp/.execution-provider-${randomBytes(8).toString("hex")}.tar`;
    await sandbox.files.writeStream(temporary, tar);
    const ran = await this.run(id, ["sh", "-c", EXTRACT, "sh", path, temporary]);
    if (ran.exitCode !== 0) {
      throw new ContractError("provider", `can't unpack the tar into ${path}: ${ran.stderr.trim()}`);
    }
  }

  async readFiles(id: string, path: string): Promise<Uint8Array> {
    const sandbox = await this.sandbox(id);
    const temporary = `/tmp/.execution-provider-${randomBytes(8).toString("hex")}.tar`;
    try {
      const ran = await this.run(id, ["sh", "-c", PACK, "sh", path, temporary]);
      if (ran.exitCode === 4) throw new ContractError("not_found", `nothing at ${path}`);
      const size = Number(ran.stdout.trim());
      if (ran.exitCode !== 0 || !Number.isInteger(size)) {
        throw new ContractError("provider", `can't pack ${path}: ${ran.stderr.trim()}`);
      }
      if (size > MAX_TAR_BYTES) {
        throw new ContractError(
          "invalid",
          `the tar of ${path} is ${size} bytes, over the limit of 64 MiB (${MAX_TAR_BYTES} bytes)`,
        );
      }
      const chunks: Uint8Array[] = [];
      for await (const chunk of sandbox.files.readStream(temporary)) chunks.push(chunk);
      return Buffer.concat(chunks);
    } finally {
      await this.run(id, ["rm", "-f", temporary]).catch(() => {});
    }
  }

  async snapshot(id: string): Promise<string> {
    const sandbox = await this.sandbox(id);
    return (await sandbox.snapshot()).snapshotId;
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
