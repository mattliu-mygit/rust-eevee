import { createHash } from "node:crypto";

import { describe, expect, it, vi } from "vitest";

import { type Mapped, toKind } from "../src/errors.js";
import { Methods } from "../src/methods.js";
import { STDIN_END, stdinFrame } from "../src/scripts.js";
import type { ExecOptions } from "../src/sdk.js";
import { DoubleSandboxes, isKill, sdkError, userCommand } from "./double.js";

type Notification = { method: string; params: { request_id: number; stream: string; data_base64: string } };

async function started(double = new DoubleSandboxes()) {
  const methods = new Methods(() => double);
  const notifications: Notification[] = [];
  let next = 0;
  const call = (method: string, params: unknown, id = ++next) =>
    methods.call(method, id, params, (method, params) => notifications.push({ method, params } as Notification));
  await call("initialize", { contract_versions: [1], options: { team: "t" } });
  return { methods, double, call, notifications };
}

function definition(overrides: Record<string, unknown> = {}) {
  return {
    image: "python:3.12-slim",
    install: null,
    workdir: "/workspace",
    resources: { cpu: "2", memory: "4Gi" },
    lifetime_seconds: 3600,
    network: { mode: "off" },
    secrets: [],
    services: null,
    ...overrides,
  };
}

function createParams(def = definition(), more: Record<string, unknown> = {}) {
  return {
    definition: def,
    labels: { owner: "a1b2", product: "example-product" },
    idempotency_key: "example-product-3f9c2e7a",
    from_snapshot: null,
    ...more,
  };
}

/** The contract error a call fails with, as `serve` would answer it. */
async function refusal(promise: Promise<unknown>): Promise<Mapped> {
  try {
    await promise;
  } catch (error) {
    return toKind(error);
  }
  throw new Error("expected a refusal");
}

const sha256 = (text: string) => createHash("sha256").update(text).digest("hex");

describe("initialize", () => {
  it("reports what CoreWeave can do", async () => {
    const methods = new Methods(() => new DoubleSandboxes());
    const result = await methods.call("initialize", 1, { contract_versions: [1], options: {} }, () => {});
    expect(result).toEqual({
      contract_versions: [1],
      capabilities: {
        snapshots: true,
        network_allowlist: true,
        services: false,
        stdin: true,
        max_lifetime_seconds: 2592000,
        max_cpu: null,
        max_memory: null,
        snapshot_labels: false,
      },
    });
  });

  it("passes the team option to the SDK", async () => {
    const teams: (string | undefined)[] = [];
    const methods = new Methods((options) => {
      teams.push(options.team);
      return new DoubleSandboxes();
    });
    await methods.call("initialize", 1, { contract_versions: [1], options: { team: "forge" } }, () => {});
    await methods.call("check", 2, {}, () => {});
    expect(teams).toEqual(["forge"]);
  });
});

describe("create", () => {
  it("create maps the definition onto CoreWeave's options", async () => {
    const { double, call } = await started();
    double.snapshots.set("s1", new Map());
    const result = await call(
      "create",
      createParams(
        definition({ network: { mode: "allow", hosts: ["api.devin.ai"] }, secrets: ["DEVIN_TOKEN"] }),
        { from_snapshot: "s1" },
      ),
    );
    expect(result).toEqual({ id: [...double.sandboxes.keys()][0] });
    expect(double.created).toEqual([
      {
        containerImage: "python:3.12-slim",
        resources: { cpu: "2", memory: "4Gi" },
        maxLifetimeSeconds: 3600,
        displayName: `ep-${sha256("example-product-3f9c2e7a")}`,
        tags: ["owner.a1b2", "product.example-product"],
        workingDir: "/workspace",
        fileSystemSnapshot: { mountPath: "/workspace", restoreFromSnapshotId: "s1" },
        network: { egress: [{ dnsName: "api.devin.ai" }] },
        secrets: [{ store: "wandb", name: "DEVIN_TOKEN" }],
      },
    ]);
  });

  it("network off denies egress and ingress but allows DNS, without which CoreWeave can't snapshot", async () => {
    const { double, call } = await started();
    await call("create", createParams(definition({ network: { mode: "off" } })));
    expect(double.created[0]?.network).toEqual({ denyEgress: true, denyIngress: true, dnsEgress: "allow" });
    expect(double.created[0]?.fileSystemSnapshot).toEqual({ mountPath: "/workspace" });
  });

  it("open grants any egress", async () => {
    const { double, call } = await started();
    await call("create", createParams(definition({ network: { mode: "open" } })));
    expect(double.created[0]?.network).toEqual({ egress: [{ any: true }] });
  });

  it("an allowlist naming no host is off, not CoreWeave's default", async () => {
    const { double, call } = await started();
    await call("create", createParams(definition({ network: { mode: "allow", hosts: [] } })));
    expect(double.created[0]?.network).toEqual({ denyEgress: true, denyIngress: true, dnsEgress: "allow" });
  });

  it("a reused idempotency key answers the first sandbox, whatever the new definition says", async () => {
    const { double, call } = await started();
    const first = await call("create", createParams());
    const again = await call("create", createParams(definition({ lifetime_seconds: 99999999, services: "x: 1" })));
    expect(again).toEqual(first);
    expect(double.created).toHaveLength(1);
  });

  it("a key whose create raced another answers the sandbox that won the name", async () => {
    const { double, call } = await started();
    let winner = "";
    double.beforeCreate = (options) => {
      // Another create with the same key won the name between the lookup and this create.
      winner = double.newId();
      double.sandboxes.set(winner, { id: winner, options, env: {}, files: new Map(), alive: true });
      double.beforeCreate = () => {};
    };
    expect(await call("create", createParams())).toEqual({ id: winner });
  });

  it("a key whose sandbox is gone creates a new one", async () => {
    const { double, call } = await started();
    const first = (await call("create", createParams())) as { id: string };
    await call("delete", { id: first.id });
    const second = (await call("create", createParams())) as { id: string };
    expect(second.id).not.toBe(first.id);
    expect(double.created).toHaveLength(2);
  });

  it("refuses what CoreWeave can't do or the contract forbids", async () => {
    const { double, call } = await started();
    const cases: [Record<string, unknown>, string, string][] = [
      [createParams(definition({ services: "services: {}" }), { idempotency_key: "a" }), "unsupported", "services"],
      [createParams(definition({ lifetime_seconds: 2592001 }), { idempotency_key: "b" }), "invalid", "2592000"],
      [createParams(definition({ lifetime_seconds: 0 }), { idempotency_key: "c" }), "invalid", "lifetime"],
      [createParams(definition({ workdir: "workspace" }), { idempotency_key: "d" }), "invalid", "workdir"],
      [createParams(definition({ workdir: "/" }), { idempotency_key: "e" }), "invalid", "workdir"],
      [createParams(definition(), { idempotency_key: "f", labels: { "a=b": "c" } }), "invalid", "a=b"],
      [createParams(definition(), { idempotency_key: "g", labels: { job: "x.y" } }), "invalid", "job"],
      [createParams(definition(), { idempotency_key: "h", from_snapshot: "never" }), "not_found", "never"],
      [createParams(definition({ secrets: ["NOPE"] }), { idempotency_key: "i" }), "invalid", "NOPE"],
      [{ definition: "x", labels: {}, idempotency_key: "j", from_snapshot: null }, "invalid", "definition"],
    ];
    for (const [params, kind, named] of cases) {
      const error = await refusal(call("create", params));
      expect([error.kind, error.message], JSON.stringify(params)).toEqual([kind, expect.stringContaining(named)]);
    }
    expect([...double.sandboxes.values()].filter((sandbox) => sandbox.alive)).toEqual([]);
  });
});

describe("exec", () => {
  async function withSandbox(env: string[] = []) {
    const session = await started();
    const { id } = (await session.call("create", createParams(definition({ secrets: env })))) as { id: string };
    return { ...session, id };
  }

  const execParams = (id: string, more: Record<string, unknown> = {}) => ({
    id,
    argv: ["sh", "-c", "echo out; echo err >&2; exit 3"],
    cwd: null,
    env: {},
    timeout_seconds: 600,
    stdin: false,
    ...more,
  });

  it("streams output as base64 and answers the exit code", async () => {
    const { double, call, id, notifications } = await withSandbox();
    double.onExec = async (_sandbox, _argv, options) => {
      options.onOutput("stdout", Buffer.from("out\n"));
      options.onOutput("stderr", Uint8Array.of(0xff, 0x80, 10));
      return 3;
    };
    expect(await call("exec", execParams(id), 40)).toEqual({ exit_code: 3 });
    expect(notifications).toEqual([
      { method: "exec/output", params: { request_id: 40, stream: "stdout", data_base64: "b3V0Cg==" } },
      { method: "exec/output", params: { request_id: 40, stream: "stderr", data_base64: "/4AK" } },
    ]);
  });

  it("runs the command in a session of its own, with env, in the workdir, stdin empty", async () => {
    const { double, call, id } = await withSandbox();
    await call("exec", execParams(id, { argv: ["python", "x.py"], env: { A: "1", B: "two words" } }));
    const [run] = double.execs;
    expect(run?.cwd).toBe("/workspace");
    expect(userCommand(run!.argv)).toEqual(["env", "A=1", "B=two words", "python", "x.py"]);
    expect(run!.argv.slice(0, 2)).toEqual(["sh", "-c"]);
    expect(run!.argv[2]).toContain("setsid -w");
    expect(run!.argv[2]).toContain("</dev/null");
    expect(run!.argv[5]).toMatch(/^\/tmp\/\.eevee-[0-9a-f]+\.pid$/);

    await call("exec", execParams(id, { argv: ["cat"], cwd: "/tmp", stdin: true }), 50);
    const [, second] = double.execs;
    expect(second?.cwd).toBe("/tmp");
    expect(userCommand(second!.argv)).toEqual(["cat"]);
    expect(second!.argv[2]).not.toContain("</dev/null");
  });

  it("gives the command the image's PATH, unless a secret is named PATH", async () => {
    const { double, call, id } = await withSandbox();
    await call("exec", execParams(id));
    await call("exec", execParams(id, { stdin: true }), 41);
    for (const run of double.execs) expect(run.argv[2]).toContain("'/proc/1/environ'");

    const secret = await started();
    secret.double.secretValues.PATH = "/secret/bin";
    const made = (await secret.call("create", createParams(definition({ secrets: ["PATH"] })))) as { id: string };
    await secret.call("exec", execParams(made.id));
    expect(secret.double.execs[0]!.argv[2]).not.toContain("/proc/1/environ");
  });

  it("refuses an env key naming one of the environment's secrets, or one env can't set", async () => {
    const { call, id } = await withSandbox(["DEVIN_TOKEN"]);
    for (const key of ["DEVIN_TOKEN", "A=B", "-i", ""]) {
      const error = await refusal(call("exec", execParams(id, { env: { [key]: "x" } })));
      expect([error.kind, error.message]).toEqual(["invalid", expect.stringContaining(JSON.stringify(key))]);
    }
  });

  it("feeds stdin notifications as frames, then the end frame, including ones sent before the command starts", async () => {
    const { double, methods, call, id } = await withSandbox();
    const got: Uint8Array[] = [];
    double.onExec = async (_sandbox, _argv, options) => {
      for await (const chunk of options.stdin!) got.push(chunk);
      return 0;
    };
    const running = call("exec", execParams(id, { argv: ["cat"], stdin: true }), 60);
    methods.notification("exec/stdin", { request_id: 60, data_base64: "aGVsbG8K", close: false });
    methods.notification("exec/stdin", { request_id: 60, data_base64: "/w==", close: true });
    expect(await running).toEqual({ exit_code: 0 });
    expect(Buffer.concat(got)).toEqual(
      Buffer.concat([stdinFrame(Buffer.from("hello\n")), stdinFrame(Uint8Array.of(0xff)), STDIN_END]),
    );
  });

  /** A command that runs until its signal aborts. */
  function hang(options: ExecOptions): Promise<number> {
    return new Promise((resolve) => options.signal.addEventListener("abort", () => resolve(137)));
  }

  it("a timeout kills the command's process group and is command_timeout", async () => {
    const { double, call, id } = await withSandbox();
    const kills: string[][] = [];
    double.onExec = async (_sandbox, argv, options) => {
      if (isKill(argv)) {
        kills.push(argv);
        return 0;
      }
      return hang(options);
    };
    const error = await refusal(call("exec", execParams(id, { timeout_seconds: 1 })));
    expect(error.kind).toBe("command_timeout");
    const pidfile = double.execs[0]!.argv[5];
    expect(kills).toEqual([["sh", "-c", expect.stringContaining('kill -KILL -"$p"'), "sh", pidfile]]);
  });

  it("cancel stops the command, which fails as cancelled, and answers once it has stopped", async () => {
    const { double, call, id } = await withSandbox();
    double.onExec = async (_sandbox, argv, options) => (isKill(argv) ? 0 : hang(options));
    const running = refusal(call("exec", execParams(id), 70));
    await new Promise((resolve) => setTimeout(resolve, 10));
    expect(await call("cancel", { request_id: 70 })).toEqual({});
    const error = await running;
    expect([error.kind, error.message]).toEqual(["provider", "cancelled"]);
    expect(await call("cancel", { request_id: 70 })).toEqual({});
    expect(await call("cancel", { request_id: 999 })).toEqual({});
  });

  it("a cancel sent with the request means the command never starts", async () => {
    const { double, call, id } = await withSandbox();
    const running = refusal(call("exec", execParams(id), 80));
    expect(await call("cancel", { request_id: 80 })).toEqual({});
    expect((await running).message).toBe("cancelled");
    expect(double.execs).toEqual([]);
  });

  it("a cancel while the command's start is in flight never starts it, and runs no kill", async () => {
    const { double, call, id } = await withSandbox();
    let release: () => void = () => {};
    double.startGate = new Promise((resolve) => (release = resolve));
    const running = refusal(call("exec", execParams(id), 90));
    await new Promise((resolve) => setTimeout(resolve, 10));
    const cancelled = call("cancel", { request_id: 90 });
    release();
    expect(await cancelled).toEqual({});
    expect(await running).toEqual({ kind: "provider", message: "cancelled" });
    expect(double.execs).toEqual([]);
  });

  it("a timeout past setTimeout's limit of 2^31-1 ms waits its whole time", async () => {
    vi.useFakeTimers();
    try {
      const { double, call, id } = await withSandbox();
      double.onExec = async (_sandbox, argv, options) => (isKill(argv) ? 0 : hang(options));
      let settled = false;
      const running = refusal(call("exec", execParams(id, { timeout_seconds: 2592000 }))).finally(() => (settled = true));
      await vi.advanceTimersByTimeAsync(1000);
      expect(settled).toBe(false);
      await vi.advanceTimersByTimeAsync(2592000 * 1000 - 2000);
      expect(settled).toBe(false);
      expect(double.execs.some((exec) => isKill(exec.argv))).toBe(false);
      await vi.advanceTimersByTimeAsync(2000);
      expect((await running).kind).toBe("command_timeout");
    } finally {
      vi.useRealTimers();
    }
  });

  it("a command running when its environment is deleted is not_found", async () => {
    const { double, call, id } = await withSandbox();
    double.onExec = async (_sandbox, _argv, options) =>
      new Promise((_resolve, reject) =>
        options.signal.addEventListener("abort", () => reject(sdkError("stream reset", { code: "transport_error" }))),
      );
    const running = refusal(call("exec", execParams(id)));
    await new Promise((resolve) => setTimeout(resolve, 10));
    await call("delete", { id });
    expect((await running).kind).toBe("not_found");
  });
});

describe("ids, files, snapshots, and list", () => {
  it("an id CoreWeave never made is not_found, and delete of it succeeds", async () => {
    const { call } = await started();
    for (const [method, params] of [
      ["exec", { id: "env-7d41", argv: ["true"], cwd: null, env: {}, timeout_seconds: 5, stdin: false }],
      ["put", { id: "../x", path: "/workspace", tar_base64: "" }],
      ["get", { id: "", path: "/workspace" }],
      ["snapshot", { id: "nope" }],
    ] as const) {
      expect((await refusal(call(method, params))).kind, method).toBe("not_found");
    }
    expect(await call("delete", { id: "env-7d41" })).toEqual({});
    expect(await call("delete_snapshot", { snapshot_id: "never" })).toEqual({});
  });

  it("put and get move tars, and refuse one over 64 MiB naming the limit", async () => {
    const { double, call } = await started();
    const { id } = (await call("create", createParams())) as { id: string };
    expect(await call("put", { id, path: "/workspace/in", tar_base64: "YS50eHQ=" })).toEqual({});
    expect(await call("get", { id, path: "/workspace/in" })).toEqual({ tar_base64: "YS50eHQ=" });
    expect((await refusal(call("get", { id, path: "/nothing" }))).kind).toBe("not_found");
    const big = Buffer.alloc(64 * 1024 * 1024 + 1).toString("base64");
    const error = await refusal(call("put", { id, path: "/workspace", tar_base64: big }));
    expect([error.kind, error.message]).toEqual(["invalid", expect.stringContaining("64 MiB")]);
    double.sandboxes.get(id)!.files.set("/big", new Uint8Array(64 * 1024 * 1024 + 1));
    expect((await refusal(call("get", { id, path: "/big" }))).message).toContain("64 MiB");
    expect((await refusal(call("put", { id, path: "relative", tar_base64: "" }))).kind).toBe("invalid");
  });

  it("delete of a sandbox whose lifetime has ended succeeds", async () => {
    const { double, call } = await started();
    const { id } = (await call("create", createParams())) as { id: string };
    double.deleteError = sdkError("the sandbox is not running", {
      code: "transport_error",
      transportCode: "FAILED_PRECONDITION",
      reason: "CWSANDBOX_SANDBOX_NOT_RUNNING",
    });
    expect(await call("delete", { id })).toEqual({});
  });

  const transportFailed = () =>
    sdkError("File-system snapshot 's-9' failed: CWSANDBOX_FSS_TRANSPORT_FAILED.", {
      code: "transport_error",
      reason: "CWSANDBOX_FSS_TRANSPORT_FAILED",
    });

  it.each([["off"], ["open"]])("a snapshot CoreWeave fails to move is tried once more, network %s", async (mode) => {
    const { double, call } = await started();
    const { id } = (await call("create", createParams(definition({ network: { mode } })))) as { id: string };
    double.snapshotFailures.push(transportFailed());
    expect(await call("snapshot", { id })).toEqual({ snapshot_id: expect.any(String) });
    double.snapshotFailures.push(transportFailed(), transportFailed());
    const error = await refusal(call("snapshot", { id }));
    expect(error).toEqual({ kind: "provider", message: expect.stringContaining("CWSANDBOX_FSS_TRANSPORT_FAILED"), retry_after_seconds: 60 });
    expect(double.snapshotFailures).toHaveLength(0);
  });

  it("a snapshot's other failure is answered at once, not tried again", async () => {
    const { double, call } = await started();
    const { id } = (await call("create", createParams())) as { id: string };
    double.snapshotFailures.push(sdkError("over quota", { code: "resource_exhausted", retryDelayMs: 5000 }), transportFailed());
    const error = await refusal(call("snapshot", { id }));
    expect(error).toEqual({ kind: "quota", message: "over quota", retry_after_seconds: 5 });
    expect(double.snapshotFailures).toHaveLength(1);
  });

  it("a snapshot restores into a new sandbox's workdir", async () => {
    const { double, call } = await started();
    const { id } = (await call("create", createParams())) as { id: string };
    const { snapshot_id } = (await call("snapshot", { id })) as { snapshot_id: string };
    await call("create", createParams(definition(), { idempotency_key: "other", from_snapshot: snapshot_id }));
    expect(double.created[1]?.fileSystemSnapshot).toEqual({ mountPath: "/workspace", restoreFromSnapshotId: snapshot_id });
    expect(await call("delete_snapshot", { snapshot_id })).toEqual({});
    expect(double.snapshots.has(snapshot_id)).toBe(false);
  });

  it("a labeled snapshot and list_snapshots are unsupported; labels {} is a plain snapshot", async () => {
    const { double, call } = await started();
    const { id } = (await call("create", createParams())) as { id: string };
    const labeled = await refusal(call("snapshot", { id, labels: { store: "deps" } }));
    expect(labeled.kind).toBe("unsupported");
    expect(labeled.message).toContain("snapshot_labels");
    expect(double.snapshots.size).toBe(0);
    expect((await refusal(call("list_snapshots", { labels: {} }))).kind).toBe("unsupported");
    expect((await refusal(call("snapshot", { id, labels: { store: 1 } }))).kind).toBe("invalid");
    const { snapshot_id } = (await call("snapshot", { id, labels: {} })) as { snapshot_id: string };
    expect(double.snapshots.has(snapshot_id)).toBe(true);
  });

  it("list filters by tags and reads labels back from them", async () => {
    const { double, call } = await started();
    const { id } = (await call("create", createParams())) as { id: string };
    // A sandbox someone else tagged without labels.
    const other = double.newId();
    double.sandboxes.set(other, {
      id: other,
      options: { ...double.created[0]!, tags: ["owner.a1b2", "plain-tag"] },
      env: {},
      files: new Map(),
      alive: true,
    });
    expect(await call("list", { labels: { owner: "a1b2", product: "example-product" } })).toEqual({
      environments: [{ id, labels: { owner: "a1b2", product: "example-product" }, state: "running" }],
    });
    expect(await call("list", { labels: { owner: "a1b2" } })).toEqual({
      environments: [
        { id, labels: { owner: "a1b2", product: "example-product" }, state: "running" },
        { id: other, labels: { owner: "a1b2" }, state: "running" },
      ],
    });
    expect((await refusal(call("list", { labels: { "a.b": "c" } }))).kind).toBe("invalid");
  });

  it("an unknown method is unsupported, and calls before initialize are refused", async () => {
    const { call } = await started();
    expect((await refusal(call("frobnicate", {}))).kind).toBe("unsupported");
    const fresh = new Methods(() => new DoubleSandboxes());
    expect((await refusal(fresh.call("check", 1, {}, () => {}))).kind).toBe("invalid");
  });
});
