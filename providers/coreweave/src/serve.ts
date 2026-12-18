// The JSON-RPC loop: one message per line on stdin and stdout, many calls at once.

import { createInterface } from "node:readline";
import type { Readable, Writable } from "node:stream";
import { format } from "node:util";

import { toKind } from "./errors.js";
import type { Methods } from "./methods.js";

/**
 * Sends `console.log`, `info`, `warn`, `debug`, and `error` to `log`, so nothing the SDK or a
 * library prints reaches stdout, which carries only JSON-RPC lines. Returns a function that
 * restores them.
 */
export function routeConsoleTo(log: Writable): () => void {
  const names = ["log", "info", "warn", "debug", "error"] as const;
  const saved = names.map((name) => console[name]);
  for (const name of names) {
    console[name] = (...args: unknown[]) => {
      log.write(`${format(...args)}\n`);
    };
  }
  return () => names.forEach((name, i) => (console[name] = saved[i]!));
}

/**
 * Keeps the process running through a failure nothing caught: a promise rejected with no handler,
 * or an exception thrown from a callback. Node would end the process, failing every call in
 * flight; instead each is logged to `log` as a `provider` error, by its message only. `process`
 * is the Node process, or a stand-in in tests.
 */
export function keepRunning(process: NodeJS.EventEmitter, log: Writable): void {
  const report = (error: unknown) => {
    const message = error instanceof Error ? error.message : String(error);
    log.write(`coreweave-provider: a stray failure, ignored (provider): ${message}\n`);
  };
  process.on("unhandledRejection", report);
  process.on("uncaughtException", report);
}

/**
 * Serves the contract on `input` and `output` until `input` ends, then stops every running command
 * and resolves. `log` gets one line per failed call: the method, the error's kind, and its message.
 */
export async function serve(input: Readable, output: Writable, log: Writable, methods: Methods): Promise<void> {
  const send = (message: object) => output.write(`${JSON.stringify({ jsonrpc: "2.0", ...message })}\n`);
  const fail = (id: unknown, error: unknown, method: string | undefined) => {
    const mapped = toKind(error);
    const message = mapped.message === "" ? mapped.kind : mapped.message;
    log.write(`coreweave-provider: ${method ?? "a message"} failed (${mapped.kind}): ${message}\n`);
    send({
      id,
      error: {
        code: -32000,
        message,
        data: { kind: mapped.kind, retry_after_seconds: mapped.retry_after_seconds ?? null },
      },
    });
  };
  const notify = (method: string, params: unknown) => send({ method, params });
  const calls = new Set<Promise<void>>();

  for await (const line of createInterface({ input, crlfDelay: Infinity })) {
    if (line.trim() === "") continue;
    let message: { jsonrpc?: unknown; id?: unknown; method?: unknown; params?: unknown };
    try {
      message = JSON.parse(line);
    } catch {
      fail(null, invalid("a line isn't JSON"), undefined);
      continue;
    }
    if (typeof message !== "object" || message === null || message.jsonrpc !== "2.0" || typeof message.method !== "string") {
      fail(message?.id ?? null, invalid("a line isn't a JSON-RPC request or notification"), undefined);
      continue;
    }
    const { id, method } = message;
    const params = message.params ?? {};
    if (id === undefined || id === null) {
      try {
        methods.notification(method, params);
      } catch (error) {
        log.write(`coreweave-provider: ${method} notification ignored: ${toKind(error).message}\n`);
      }
      continue;
    }
    if (typeof id !== "number" || !Number.isInteger(id) || id < 0) {
      fail(id, invalid("a request id must be a non-negative integer"), method);
      continue;
    }
    // `call` registers an exec before its first await, so later lines find it.
    const call = methods.call(method, id, params, notify).then(
      (result) => void send({ id, result }),
      (error) => fail(id, error, method),
    );
    calls.add(call);
    void call.finally(() => calls.delete(call));
  }
  await methods.stopAll();
  await Promise.all(calls);
}

function invalid(message: string): Error {
  return Object.assign(new Error(message), { code: "validation_error" });
}
