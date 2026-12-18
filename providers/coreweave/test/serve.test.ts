import { EventEmitter } from "node:events";
import { PassThrough } from "node:stream";

import { afterEach, describe, expect, it } from "vitest";

import { Methods } from "../src/methods.js";
import { keepRunning, routeConsoleTo, serve } from "../src/serve.js";
import { DoubleSandboxes, sdkError } from "./double.js";

/** A provider session over in-memory stdio, served by `serve` over the double. */
function session(double = new DoubleSandboxes()) {
  const stdin = new PassThrough();
  const stdout = new PassThrough();
  const stderr = new PassThrough();
  const out: string[] = [];
  const err: string[] = [];
  let pending = "";
  stdout.on("data", (chunk: Buffer) => {
    pending += chunk.toString();
    const lines = pending.split("\n");
    pending = lines.pop()!;
    out.push(...lines);
  });
  stderr.on("data", (chunk: Buffer) => err.push(chunk.toString()));
  const done = serve(stdin, stdout, stderr, new Methods(() => double));
  const send = (message: unknown) => stdin.write(`${typeof message === "string" ? message : JSON.stringify(message)}\n`);
  const response = async (id: number) => {
    for (let i = 0; i < 500; i++) {
      const found = out.map((line) => JSON.parse(line)).find((message) => message.id === id);
      if (found !== undefined) return found;
      await new Promise((resolve) => setTimeout(resolve, 5));
    }
    throw new Error(`no response to ${id}; stdout: ${out.join("\n")}`);
  };
  const close = async () => {
    stdin.end();
    await done;
  };
  return { double, send, response, close, out, err };
}

const request = (id: number, method: string, params: unknown) => ({ jsonrpc: "2.0", id, method, params });

const create = {
  definition: {
    image: "python:3.12-slim",
    install: null,
    workdir: "/workspace",
    resources: { cpu: "1", memory: "1Gi" },
    lifetime_seconds: 600,
    network: { mode: "off" },
    secrets: ["DEVIN_TOKEN"],
    services: null,
  },
  labels: { owner: "a1b2", product: "example-product" },
  idempotency_key: "k1",
  from_snapshot: null,
};

let restore: (() => void) | undefined;
afterEach(() => {
  restore?.();
  restore = undefined;
});

describe("serve", () => {
  it("a session over stdio streams exec output and the exit code", async () => {
    const s = session();
    restore = routeConsoleTo(new PassThrough());
    s.double.onExec = async (_sandbox, _argv, options) => {
      console.log("SDK chatter on console.log");
      console.info("more chatter");
      options.onOutput("stdout", Buffer.from("out\n"));
      options.onOutput("stderr", Buffer.from("err\n"));
      return 3;
    };
    s.send(request(1, "initialize", { contract_versions: [1], options: {} }));
    expect((await s.response(1)).result.contract_versions).toEqual([1]);
    s.send(request(2, "create", create));
    const { id } = (await s.response(2)).result;
    s.send(request(3, "exec", { id, argv: ["sh", "-c", "x"], cwd: null, env: {}, timeout_seconds: 60, stdin: false }));
    expect((await s.response(3)).result).toEqual({ exit_code: 3 });
    await s.close();

    const messages = s.out.map((line) => JSON.parse(line));
    expect(messages.every((message) => message.jsonrpc === "2.0")).toBe(true);
    const forExec = messages.filter((message) => message.params?.request_id === 3 || message.id === 3);
    expect(forExec).toEqual([
      { jsonrpc: "2.0", method: "exec/output", params: { request_id: 3, stream: "stdout", data_base64: "b3V0Cg==" } },
      { jsonrpc: "2.0", method: "exec/output", params: { request_id: 3, stream: "stderr", data_base64: "ZXJyCg==" } },
      { jsonrpc: "2.0", id: 3, result: { exit_code: 3 } },
    ]);
  });

  it("a secret value never appears in a message or the log", async () => {
    const s = session();
    const log = new PassThrough();
    const logged: string[] = [];
    log.on("data", (chunk: Buffer) => logged.push(chunk.toString()));
    restore = routeConsoleTo(log);
    s.double.onExec = async (sandbox) => {
      console.log("sdk debug", sandbox.env);
      throw sdkError("exec failed: stream reset", {
        code: "transport_error",
        metadata: { env: `DEVIN_TOKEN=${sandbox.env.DEVIN_TOKEN}` },
        cause: { env: sandbox.env },
      });
    };
    s.send(request(1, "initialize", { contract_versions: [1], options: {} }));
    s.send(request(2, "create", create));
    const { id } = (await s.response(2)).result;
    expect(s.double.sandboxes.get(id)?.env.DEVIN_TOKEN).toBe("tok-123");
    s.send(request(3, "exec", { id, argv: ["true"], cwd: null, env: {}, timeout_seconds: 60, stdin: false }));
    const failed = await s.response(3);
    expect(failed.error).toEqual({
      code: -32000,
      message: "exec failed: stream reset",
      data: { kind: "provider", retry_after_seconds: null },
    });
    await s.close();

    expect(s.out.join("\n")).not.toContain("tok-123");
    expect(s.err.join("")).not.toContain("tok-123");
    expect(s.err.join("")).toContain("exec failed: stream reset");
    // The routed console is the SDK's log; this test's double printed the value there, which shows
    // where console output goes, not that the provider printed it.
    expect(logged.join("")).toContain("sdk debug");
  });

  it("a line that isn't JSON-RPC is invalid with id null, and errors carry kind and retry", async () => {
    const s = session();
    s.send("not json");
    s.send({ jsonrpc: "2.0", id: 9, method: "nope", params: {} });
    s.send(request(10, "check", {}));
    await s.response(9);
    await s.response(10);
    await s.close();
    const messages = s.out.map((line) => JSON.parse(line));
    expect(messages[0]).toEqual({
      jsonrpc: "2.0",
      id: null,
      error: { code: -32000, message: expect.any(String), data: { kind: "invalid", retry_after_seconds: null } },
    });
    expect(messages.find((m) => m.id === 9).error.data.kind).toBe("unsupported");
    expect(messages.find((m) => m.id === 10).error.data.kind).toBe("invalid");
  });

  it("routes console.log, info, warn, and debug to the log", () => {
    const log = new PassThrough();
    const logged: string[] = [];
    log.on("data", (chunk: Buffer) => logged.push(chunk.toString()));
    restore = routeConsoleTo(log);
    console.log("a");
    console.info("b");
    console.warn("c");
    console.debug("d");
    console.error("e");
    expect(logged.join("")).toBe("a\nb\nc\nd\ne\n");
  });
});

describe("keepRunning", () => {
  it("logs a stray rejection or exception as a provider error, never its fields, and keeps the process", () => {
    const process = new EventEmitter();
    const log = new PassThrough();
    const lines: string[] = [];
    log.on("data", (chunk: Buffer) => lines.push(chunk.toString()));
    keepRunning(process, log);
    const leak = sdkError("Streaming command failed: the sandbox is not running", {
      code: "transport_error",
      reason: "CWSANDBOX_SANDBOX_NOT_RUNNING",
      metadata: { echoed: "do-not-log" },
    });
    expect(process.emit("unhandledRejection", leak, Promise.resolve())).toBe(true);
    expect(process.emit("uncaughtException", new Error("boom"))).toBe(true);
    expect(lines).toEqual([
      "coreweave-provider: a stray failure, ignored (provider): Streaming command failed: the sandbox is not running\n",
      "coreweave-provider: a stray failure, ignored (provider): boom\n",
    ]);
    expect(lines.join("")).not.toContain("do-not-log");
  });
});
