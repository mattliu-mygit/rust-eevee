// The contract's methods over a `Sandboxes`: how each one maps onto CoreWeave Sandboxes.

import { createHash, randomBytes } from "node:crypto";

import {
  ContractError,
  MAX_TAR_BYTES,
  SNAPSHOT_RETRY_SECONDS,
  isNameInUse,
  isSnapshotTransportFailure,
  toKind,
} from "./errors.js";
import type { CreateOptions, NetworkOptions, Sandboxes } from "./sdk.js";
import { IMAGE_ENVIRON, STDIN_END, commandArgv, killArgv, stdinFrame } from "./scripts.js";

export const CAPABILITIES = {
  snapshots: true,
  network_allowlist: true,
  // Compose runs only through `runFromFile`, which takes no secrets, no workdir volume, and no
  // primary image of the definition's choosing.
  services: false,
  stdin: true,
  max_lifetime_seconds: 2592000,
  max_cpu: null,
  max_memory: null,
  // A CoreWeave snapshot has no tags, name, or other field to hold a label (SDK 1.3.0's
  // `FileSystemSnapshotResult` and `listSnapshots`), and a record kept here would be this
  // machine's alone, so a labeled snapshot and `list_snapshots` are `unsupported`.
  snapshot_labels: false,
} as const;

/** The Forge secret store that resolves secrets for the authenticated Forge team. */
const SECRET_STORE = "wandb";
/** Why a labeled snapshot and `list_snapshots` are refused. */
const NO_SNAPSHOT_LABELS =
  "CoreWeave snapshots carry no tags or names, so this provider has no snapshot labels (snapshot_labels: false)";
/** CoreWeave's limit on secrets per sandbox. */
const MAX_SECRETS = 50;
const LABEL_MAX_CHARS = 58;
const UUID = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i;
const ENV_NAME = /^[A-Za-z_][A-Za-z0-9_]*$/;
const BASE64 = /^[A-Za-z0-9+/]*={0,2}$/;
/** How long stopping a command's process group may take before the command is cancelled anyway. */
const KILL_WAIT_MS = 10_000;
/** The longest delay Node's `setTimeout` keeps (2^31-1 ms), in whole seconds; longer ones fire at once. */
const MAX_TIMER_SECONDS = 2147483;

/** Calls `fire` after `seconds`, re-arming for delays past `setTimeout`'s limit; returns a cancel. */
function after(seconds: number, fire: () => void): () => void {
  let timer: NodeJS.Timeout;
  const arm = (left: number) => {
    const now = Math.min(left, MAX_TIMER_SECONDS);
    timer = setTimeout(() => (left > now ? arm(left - now) : fire()), now * 1000);
  };
  arm(seconds);
  return () => clearTimeout(timer);
}

export type Notify = (method: string, params: unknown) => void;

export interface ProviderOptions {
  team?: string;
}

/** What this provider remembers of a sandbox it created. */
interface Known {
  workdir: string | undefined;
  secrets: string[] | undefined;
}

/** A command's stdin as `commandArgv`'s decoder reads it: each chunk framed, then the end frame. */
async function* framed(chunks: AsyncIterable<Uint8Array>): AsyncIterable<Uint8Array> {
  for await (const chunk of chunks) yield stdinFrame(chunk);
  yield STDIN_END;
}

/** An exec request until it answers. */
interface Running {
  envId: string | undefined;
  /** Bytes from `exec/stdin`, for a command started with `stdin: true`. */
  stdin: Queue | undefined;
  /** Set by a `cancel` that arrived before the command started. */
  cancelled: boolean;
  /** Stops the started command. */
  stop: ((why: "cancel" | "timeout") => Promise<void>) | undefined;
  /** Aborts the SDK call without stopping the process group, for a deleted sandbox. */
  abort: (() => void) | undefined;
  settled: Promise<void>;
}

/** An async queue of stdin chunks that ends when it is closed. */
class Queue implements AsyncIterable<Uint8Array> {
  private readonly chunks: Uint8Array[] = [];
  private closed = false;
  private wake: (() => void) | undefined;

  push(chunk: Uint8Array): void {
    if (this.closed) return;
    if (chunk.length > 0) this.chunks.push(chunk);
    this.wake?.();
  }

  close(): void {
    this.closed = true;
    this.wake?.();
  }

  async *[Symbol.asyncIterator](): AsyncIterator<Uint8Array> {
    for (;;) {
      const chunk = this.chunks.shift();
      if (chunk !== undefined) {
        yield chunk;
      } else if (this.closed) {
        return;
      } else {
        await new Promise<void>((resolve) => (this.wake = resolve));
        this.wake = undefined;
      }
    }
  }
}

export class Methods {
  private options: ProviderOptions | undefined;
  private made: Sandboxes | undefined;
  private readonly known = new Map<string, Known>();
  private readonly deleted = new Set<string>();
  private readonly running = new Map<number, Running>();

  /** `connect` makes the `Sandboxes` for the options `initialize` passes, on first use. */
  constructor(private readonly connect: (options: ProviderOptions) => Sandboxes) {}

  private sandboxes(): Sandboxes {
    if (this.options === undefined) throw new ContractError("invalid", "call initialize first");
    this.made ??= this.connect(this.options);
    return this.made;
  }

  /** Answers one request, or throws the error to answer it with. */
  async call(method: string, requestId: number, params: unknown, notify: Notify): Promise<unknown> {
    switch (method) {
      case "initialize":
        return this.initialize(params);
      case "check":
        object(params, "params");
        await this.sandboxes().check();
        return {};
      case "create":
        return this.create(params);
      case "exec":
        return this.exec(requestId, params, notify);
      case "cancel":
        return this.cancel(params);
      case "put":
        return this.put(params);
      case "get":
        return this.get(params);
      case "snapshot":
        return this.snapshot(params);
      case "list_snapshots":
        object(params, "params");
        throw new ContractError("unsupported", NO_SNAPSHOT_LABELS);
      case "delete_snapshot":
        return this.deleteSnapshot(params);
      case "delete":
        return this.delete(params);
      case "list":
        return this.list(params);
      default:
        throw new ContractError("unsupported", `unknown method ${method}`);
    }
  }

  /** Handles a notification from the client; unknown ones are ignored. */
  notification(method: string, params: unknown): void {
    if (method !== "exec/stdin") return;
    const p = object(params, "params");
    const requestId = p.request_id;
    const running = typeof requestId === "number" ? this.running.get(requestId) : undefined;
    if (running?.stdin === undefined) return;
    const data = typeof p.data_base64 === "string" ? Buffer.from(p.data_base64, "base64") : Buffer.alloc(0);
    running.stdin.push(data);
    if (p.close === true) running.stdin.close();
  }

  /** Stops every running command, for when the client has gone. */
  async stopAll(): Promise<void> {
    const all = [...this.running.values()];
    for (const running of all) {
      running.cancelled = true;
      void running.stop?.("cancel");
    }
    await Promise.race([
      Promise.all(all.map((running) => running.settled)),
      new Promise((resolve) => setTimeout(resolve, 20_000).unref()),
    ]);
  }

  private initialize(params: unknown): unknown {
    const p = object(params, "params");
    if (!Array.isArray(p.contract_versions)) throw new ContractError("invalid", "contract_versions must be a list");
    const options = object(p.options ?? {}, "options");
    if (options.team !== undefined && typeof options.team !== "string") {
      throw new ContractError("invalid", "the option team must be a string");
    }
    this.options = options.team === undefined ? {} : { team: options.team };
    this.made = undefined;
    return { contract_versions: [1], capabilities: { ...CAPABILITIES } };
  }

  private async create(params: unknown): Promise<{ id: string }> {
    const p = object(params, "params");
    const key = string(p.idempotency_key, "idempotency_key");
    const labels = checkLabels(p.labels);
    const sandboxes = this.sandboxes();
    const displayName = `ep-${createHash("sha256").update(key).digest("hex")}`;

    // A retry answers the first sandbox, whatever its new definition says.
    const existing = await sandboxes.findByName(displayName);
    if (existing !== undefined) return { id: existing };

    const definition = object(p.definition, "definition");
    const options = createOptions(definition, labels, displayName);
    const fromSnapshot = p.from_snapshot;
    if (fromSnapshot !== null && fromSnapshot !== undefined) {
      const snapshotId = string(fromSnapshot, "from_snapshot");
      if (!(await sandboxes.hasSnapshot(snapshotId))) {
        throw new ContractError("not_found", `no snapshot ${snapshotId}`);
      }
      options.fileSystemSnapshot.restoreFromSnapshotId = snapshotId;
    }

    let id: string;
    try {
      id = await sandboxes.create(options);
    } catch (error) {
      if (isNameInUse(error)) {
        // Another create with the same key won the name.
        const winner = await sandboxes.findByName(displayName);
        if (winner !== undefined) return { id: winner };
      }
      const mapped = toKind(error);
      const secrets = options.secrets.map((secret) => secret.name);
      if (secrets.length > 0 && /secret/i.test(mapped.message) && mapped.kind !== "auth" && mapped.kind !== "quota") {
        throw new ContractError(
          "invalid",
          `can't resolve the secret${secrets.length === 1 ? "" : "s"} ${secrets.join(", ")}: ${mapped.message}`,
        );
      }
      throw error;
    }
    this.known.set(id, {
      workdir: options.workingDir,
      secrets: options.secrets.map((secret) => secret.name),
    });
    return { id };
  }

  /** What this provider knows of sandbox `id`'s workdir and secrets; `not_found` when it's gone. */
  private async describe(id: string): Promise<Known> {
    const known = this.known.get(id);
    if (known !== undefined) return known;
    const described = await this.sandboxes().describe(id);
    return { workdir: described.workdir, secrets: described.secrets };
  }

  private async exec(requestId: number, params: unknown, notify: Notify): Promise<{ exit_code: number }> {
    // Everything up to the first `await` runs as the request is read, so `exec/stdin` and `cancel`
    // that follow it find it registered.
    const p = object(params, "params");
    const argv = stringList(p.argv, "argv");
    if (argv.length === 0) throw new ContractError("invalid", "argv is empty");
    const cwd = p.cwd === null || p.cwd === undefined ? undefined : absolute(p.cwd, "cwd");
    const env = stringMap(p.env, "env");
    for (const key of Object.keys(env)) {
      if (!ENV_NAME.test(key)) {
        throw new ContractError("invalid", `the env key ${JSON.stringify(key)} isn't a variable name`);
      }
    }
    const timeout = p.timeout_seconds;
    if (typeof timeout !== "number" || !Number.isInteger(timeout) || timeout < 1) {
      throw new ContractError("invalid", "timeout_seconds must be a whole number of seconds, at least 1");
    }
    const stdin = p.stdin === true;
    let settle: () => void = () => {};
    const running: Running = {
      envId: undefined,
      stdin: stdin ? new Queue() : undefined,
      cancelled: false,
      stop: undefined,
      abort: undefined,
      settled: new Promise((resolve) => (settle = resolve)),
    };
    this.running.set(requestId, running);
    try {
      const id = string(p.id, "id");
      running.envId = id;
      return await this.runCommand(requestId, running, { id, argv, cwd, env, timeout, stdin }, notify);
    } finally {
      this.running.delete(requestId);
      running.stdin?.close();
      settle();
    }
  }

  private async runCommand(
    requestId: number,
    running: Running,
    p: { id: string; argv: string[]; cwd: string | undefined; env: Record<string, string>; timeout: number; stdin: boolean },
    notify: Notify,
  ): Promise<{ exit_code: number }> {
    const sandboxes = this.sandboxes();
    const gone = () => new ContractError("not_found", `no environment ${p.id}`);
    if (!UUID.test(p.id) || this.deleted.has(p.id)) throw gone();
    const known = await this.describe(p.id);
    for (const key of Object.keys(p.env)) {
      if (known.secrets?.includes(key)) {
        throw new ContractError("invalid", `the env key ${JSON.stringify(key)} names one of the environment's secrets`);
      }
    }
    const cancelled = () => new ContractError("provider", "cancelled");
    if (running.cancelled) throw cancelled();

    const pidfile = `/tmp/.eevee-${randomBytes(8).toString("hex")}.pid`;
    // The command gets the image's PATH, which the SDK's login shell resets (see IMAGE_ENVIRON),
    // unless the request's env sets PATH, or a secret is named PATH, whose value the image's
    // mustn't replace.
    const environ = known.secrets?.includes("PATH") === true ? null : IMAGE_ENVIRON;
    const argv = commandArgv(p.argv, p.env, pidfile, p.stdin, environ);

    const controller = new AbortController();
    let stopped: "cancel" | "timeout" | undefined;
    let stopping: Promise<void> | undefined;
    // Set once the SDK is about to ask CoreWeave to start the command: before then, aborting is
    // enough to keep it from ever starting; after, its process group must be killed.
    let startRequested = false;
    running.abort = () => controller.abort();
    running.stop = (why) => {
      if (stopping !== undefined) return stopping;
      stopped = why;
      if (!startRequested) {
        controller.abort();
        stopping = Promise.resolve();
        return stopping;
      }
      stopping = (async () => {
        try {
          // Stops the command even if it is still starting: see INNER and KILL in scripts.ts.
          await sandboxes.exec(p.id, killArgv(pidfile), {
            onOutput: () => {},
            signal: AbortSignal.timeout(KILL_WAIT_MS),
          });
        } catch {
          // The sandbox or command is gone, or the kill hung; cancelling the stream follows.
        }
        controller.abort();
      })();
      return stopping;
    };
    const cancelTimer = after(p.timeout, () => void running.stop?.("timeout"));
    const outcome = (error?: unknown) => {
      if (stopped === "timeout") {
        return new ContractError("command_timeout", `the command ran past its ${p.timeout}-second timeout and was stopped`);
      }
      if (stopped === "cancel") return cancelled();
      if (this.deleted.has(p.id)) return gone();
      return error;
    };
    try {
      const cwd = p.cwd ?? known.workdir;
      const exitCode = await sandboxes.exec(p.id, argv, {
        ...(cwd === undefined ? {} : { cwd }),
        ...(running.stdin === undefined ? {} : { stdin: framed(running.stdin) }),
        onOutput: (stream, data) =>
          notify("exec/output", {
            request_id: requestId,
            stream,
            data_base64: Buffer.from(data.buffer, data.byteOffset, data.byteLength).toString("base64"),
          }),
        signal: controller.signal,
        onStart: () => (startRequested = true),
      });
      const refused = outcome();
      if (refused !== undefined) throw refused;
      return { exit_code: exitCode };
    } catch (error) {
      throw outcome(error);
    } finally {
      cancelTimer();
      await stopping;
    }
  }

  private async cancel(params: unknown): Promise<{}> {
    const p = object(params, "params");
    const running = typeof p.request_id === "number" ? this.running.get(p.request_id) : undefined;
    if (running === undefined) return {};
    running.cancelled = true;
    await running.stop?.("cancel");
    await running.settled;
    return {};
  }

  private environment(value: unknown): string {
    const id = string(value, "id");
    if (!UUID.test(id) || this.deleted.has(id)) throw new ContractError("not_found", `no environment ${id}`);
    return id;
  }

  private async put(params: unknown): Promise<{}> {
    const p = object(params, "params");
    const id = this.environment(p.id);
    const path = absolute(p.path, "path");
    const encoded = string(p.tar_base64, "tar_base64");
    if (encoded.length > Math.ceil(MAX_TAR_BYTES / 3) * 4) throw overLimit(Math.floor((encoded.length * 3) / 4));
    if (encoded.length % 4 !== 0 || !BASE64.test(encoded)) {
      throw new ContractError("invalid", "tar_base64 isn't base64");
    }
    const tar = Buffer.from(encoded, "base64");
    if (tar.length > MAX_TAR_BYTES) throw overLimit(tar.length);
    await this.sandboxes().writeFiles(id, path, tar);
    return {};
  }

  private async get(params: unknown): Promise<{ tar_base64: string }> {
    const p = object(params, "params");
    const id = this.environment(p.id);
    const path = absolute(p.path, "path");
    const tar = await this.sandboxes().readFiles(id, path);
    if (tar.length > MAX_TAR_BYTES) throw overLimit(tar.length);
    return { tar_base64: Buffer.from(tar).toString("base64") };
  }

  /**
   * CoreWeave sometimes fails to move a snapshot to storage (`CWSANDBOX_FSS_TRANSPORT_FAILED`), as
   * it always does, after about two minutes, for a sandbox whose DNS is denied, which is why network
   * `off` allows DNS. That failure is tried once more; any other is answered at once.
   */
  private async snapshot(params: unknown): Promise<{ snapshot_id: string }> {
    const p = object(params, "params");
    const labels = p.labels === undefined ? {} : stringMap(p.labels, "labels");
    if (Object.keys(labels).length > 0) throw new ContractError("unsupported", NO_SNAPSHOT_LABELS);
    const id = this.environment(p.id);
    const sandboxes = this.sandboxes();
    let failure: unknown;
    for (let attempt = 0; attempt < 2; attempt++) {
      try {
        return { snapshot_id: await sandboxes.snapshot(id) };
      } catch (error) {
        if (!isSnapshotTransportFailure(error)) throw error;
        failure = error;
      }
    }
    throw new ContractError(
      "provider",
      `CoreWeave failed to store the snapshot twice: ${toKind(failure).message}`,
      SNAPSHOT_RETRY_SECONDS,
    );
  }

  private async deleteSnapshot(params: unknown): Promise<{}> {
    const p = object(params, "params");
    const snapshotId = string(p.snapshot_id, "snapshot_id");
    try {
      await this.sandboxes().deleteSnapshot(snapshotId);
    } catch (error) {
      const kind = toKind(error).kind;
      if (kind !== "not_found" && kind !== "invalid") throw error;
    }
    return {};
  }

  private async delete(params: unknown): Promise<{}> {
    const p = object(params, "params");
    const id = string(p.id, "id");
    if (!UUID.test(id)) return {};
    // From here, a command racing the delete fails as gone.
    this.deleted.add(id);
    this.known.delete(id);
    try {
      await this.sandboxes().delete(id);
    } catch (error) {
      const kind = toKind(error).kind;
      if (kind !== "not_found" && kind !== "invalid") {
        this.deleted.delete(id);
        throw error;
      }
    }
    for (const running of this.running.values()) {
      if (running.envId === id) {
        running.cancelled = true;
        running.abort?.();
      }
    }
    return {};
  }

  private async list(params: unknown): Promise<unknown> {
    const p = object(params, "params");
    const labels = checkLabels(p.labels);
    const found = await this.sandboxes().list(tags(labels));
    return {
      environments: found.map((sandbox) => ({
        id: sandbox.id,
        labels: labelsOf(sandbox.tags),
        state: sandbox.status,
      })),
    };
  }
}

/** CoreWeave's options for a definition, before `from_snapshot`. */
function createOptions(definition: Record<string, unknown>, labels: Record<string, string>, displayName: string): CreateOptions {
  const image = string(definition.image, "image");
  if (image === "") throw new ContractError("invalid", "image is empty");
  const workdir = absolute(definition.workdir, "workdir");
  if (workdir === "/") throw new ContractError("invalid", "workdir can't be /: CoreWeave mounts a volume there");
  const resources = object(definition.resources, "resources");
  const lifetime = definition.lifetime_seconds;
  if (
    typeof lifetime !== "number" ||
    !Number.isInteger(lifetime) ||
    lifetime < 1 ||
    lifetime > CAPABILITIES.max_lifetime_seconds
  ) {
    throw new ContractError(
      "invalid",
      `lifetime_seconds ${JSON.stringify(lifetime)} is outside 1 to ${CAPABILITIES.max_lifetime_seconds}`,
    );
  }
  const secrets = stringList(definition.secrets ?? [], "secrets");
  if (secrets.length > MAX_SECRETS) {
    throw new ContractError("invalid", `${secrets.length} secrets is over CoreWeave's limit of ${MAX_SECRETS}`);
  }
  for (const name of secrets) {
    if (!ENV_NAME.test(name)) throw new ContractError("invalid", `the secret name ${JSON.stringify(name)} isn't a variable name`);
  }
  if (definition.services !== null && definition.services !== undefined) {
    throw new ContractError("unsupported", "this provider can't run services");
  }
  return {
    containerImage: image,
    resources: { cpu: string(resources.cpu, "resources.cpu"), memory: string(resources.memory, "resources.memory") },
    maxLifetimeSeconds: lifetime,
    displayName,
    tags: tags(labels),
    workingDir: workdir,
    fileSystemSnapshot: { mountPath: workdir },
    network: network(definition.network),
    secrets: secrets.map((name) => ({ store: SECRET_STORE, name })),
  };
}

function network(value: unknown): NetworkOptions {
  const n = object(value, "network");
  // CoreWeave can't snapshot a sandbox whose DNS is denied, and whether one will be snapshotted
  // isn't known at create, so off allows DNS lookups, which can carry data out (see the README).
  const off: NetworkOptions = { denyEgress: true, denyIngress: true, dnsEgress: "allow" };
  switch (n.mode) {
    case "off":
      return off;
    case "allow": {
      const hosts = stringList(n.hosts, "network.hosts");
      // An empty egress list would leave CoreWeave's default, not no network.
      if (hosts.length === 0) return off;
      return { egress: hosts.map((host) => ({ dnsName: host })) };
    }
    case "open":
      return { egress: [{ any: true }] };
    default:
      throw new ContractError("invalid", `network mode ${JSON.stringify(n.mode)} isn't off, allow, or open`);
  }
}

/** The labels, refusing any outside the contract's rule with `invalid` naming it. */
function checkLabels(value: unknown): Record<string, string> {
  const labels = stringMap(value, "labels");
  for (const [key, value] of Object.entries(labels)) {
    const problem = labelProblem(key, value);
    if (problem !== undefined) {
      throw new ContractError("invalid", `the label ${JSON.stringify(key)} = ${JSON.stringify(value)} is refused: ${problem}`);
    }
  }
  return labels;
}

function labelProblem(key: string, value: string): string | undefined {
  const allowed = /^[A-Za-z0-9_-]*$/;
  if (key === "") return "its key is empty";
  if (value === "") return "its value is empty";
  if (!allowed.test(key) || !allowed.test(value)) return "a label may use only letters, digits, '_', and '-'";
  if (!/[A-Za-z0-9]$/.test(value)) return "its value must end in a letter or digit";
  if (key.length + value.length > LABEL_MAX_CHARS) return "its key and value are over 58 characters together";
  return undefined;
}

/** Label `k` = `v` is the tag `k.v`. */
function tags(labels: Record<string, string>): string[] {
  return Object.entries(labels).map(([key, value]) => `${key}.${value}`);
}

/** The labels in `tags`, each split at its first `.`; a tag without one isn't a label. */
function labelsOf(tags: string[]): Record<string, string> {
  const labels: Record<string, string> = {};
  for (const tag of tags) {
    const dot = tag.indexOf(".");
    if (dot > 0) labels[tag.slice(0, dot)] = tag.slice(dot + 1);
  }
  return labels;
}

function overLimit(size: number): ContractError {
  return new ContractError("invalid", `the tar is ${size} bytes, over the limit of 64 MiB (${MAX_TAR_BYTES} bytes)`);
}

function object(value: unknown, what: string): Record<string, unknown> {
  if (typeof value !== "object" || value === null || Array.isArray(value)) {
    throw new ContractError("invalid", `${what} must be an object`);
  }
  return value as Record<string, unknown>;
}

function string(value: unknown, what: string): string {
  if (typeof value !== "string") throw new ContractError("invalid", `${what} must be a string`);
  return value;
}

function absolute(value: unknown, what: string): string {
  const path = string(value, what);
  if (!path.startsWith("/")) throw new ContractError("invalid", `${what} ${JSON.stringify(path)} isn't an absolute path`);
  return path;
}

function stringList(value: unknown, what: string): string[] {
  if (!Array.isArray(value) || !value.every((item) => typeof item === "string")) {
    throw new ContractError("invalid", `${what} must be a list of strings`);
  }
  return value;
}

function stringMap(value: unknown, what: string): Record<string, string> {
  const map = object(value, what);
  for (const [key, item] of Object.entries(map)) {
    if (typeof item !== "string") throw new ContractError("invalid", `${what}.${key} must be a string`);
  }
  return map as Record<string, string>;
}
