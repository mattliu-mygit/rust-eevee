import { PassThrough } from "node:stream";

import { describe, expect, it } from "vitest";

import { cli } from "../src/cli.js";
import type { Run } from "../src/key.js";
import type { CreateOptions } from "../src/sdk.js";
import { DoubleSandboxes } from "./double.js";

/** Runs `coreweave-provider <args>` over the double with `stdin` as its input. */
async function run(args: string[], options: { double?: DoubleSandboxes; env?: Record<string, string>; stdin?: string; keychain?: Run } = {}) {
  const double = options.double ?? new DoubleSandboxes();
  const stdin = new PassThrough();
  const stdout = new PassThrough();
  const stderr = new PassThrough();
  let out = "";
  let err = "";
  stdout.on("data", (chunk: Buffer) => (out += chunk.toString()));
  stderr.on("data", (chunk: Buffer) => (err += chunk.toString()));
  stdin.end(options.stdin ?? "");
  const connected: { key: string; team: string | undefined }[] = [];
  const keychain: Run = options.keychain ?? (() => ({ status: 44, stdout: "" }));
  const code = await cli(
    args,
    { stdin, stdout, stderr, env: options.env ?? { WANDB_API_KEY: "test-key" } },
    {
      connect: (key, team) => {
        connected.push({ key, team });
        return double;
      },
      run: keychain,
    },
  );
  return { code, out, err, connected, double };
}

function sandbox(tags: string[]): CreateOptions {
  return {
    containerImage: "python:3.12-slim",
    resources: { cpu: "1", memory: "1Gi" },
    maxLifetimeSeconds: 60,
    displayName: `ep-${tags.join("-")}`,
    tags,
    workingDir: "/workspace",
    fileSystemSnapshot: { mountPath: "/workspace" },
    network: { denyEgress: true },
    secrets: [],
  };
}

describe("list", () => {
  it("list prints one line per environment with its labels", async () => {
    const double = new DoubleSandboxes();
    const example = await double.create(sandbox(["product.example-product", "owner.a1b2"]));
    const another = await double.create(sandbox(["product.another-product", "owner.a1b2"]));
    await double.create(sandbox(["product.example-product", "owner.ffff"]));

    const all = await run(["list", "--label", "owner=a1b2"], { double });
    expect(all.code).toBe(0);
    expect(all.out).toBe(
      `${example} running owner=a1b2 product=example-product\n${another} running owner=a1b2 product=another-product\n`,
    );

    // `--label k=v` is the tag `k.v`, and several labels must all match.
    const one = await run(["list", "--label", "owner=a1b2", "--label", "product=example-product", "--team", "forge-team"], { double });
    expect(one.out).toBe(`${example} running owner=a1b2 product=example-product\n`);
    expect(one.connected).toEqual([{ key: "test-key", team: "forge-team" }]);
  });

  it("refuses a label outside the label rule, and one without =", async () => {
    const dotted = await run(["list", "--label", "owner=a.b"]);
    expect(dotted.code).toBe(1);
    expect(dotted.err).toContain("invalid");
    expect(dotted.out).toBe("");

    const bare = await run(["list", "--label", "owner"]);
    expect(bare.code).toBe(2);
    expect(bare.err).toContain("k=v");
  });
});

describe("delete and check", () => {
  it("delete removes an environment and check creates none", async () => {
    const double = new DoubleSandboxes();
    const id = await double.create(sandbox(["product.example-product"]));
    const deleted = await run(["delete", id], { double });
    expect(deleted.code).toBe(0);
    expect(double.deleted).toEqual([id]);

    const checked = await run(["check"], { double });
    expect(checked.code).toBe(0);
    expect(checked.out).toBe("ok\n");
    expect(double.created).toHaveLength(1);

    expect((await run(["delete"])).code).toBe(2);
    expect((await run(["delete", id, id])).code).toBe(2);
    expect((await run(["check", "extra"])).code).toBe(2);
    expect((await run(["check", "--label", "a=b"])).code).toBe(2);
  });

  it("without a key fails as auth naming set-key", async () => {
    const result = await run(["check"], { env: {} });
    expect(result.code).toBe(1);
    expect(result.err).toContain("auth");
    expect(result.err).toContain("coreweave-provider set-key");
    expect(result.connected).toEqual([]);
  });
});

describe("set-key", () => {
  it("stores the first line of stdin in the Keychain", async () => {
    const calls: { args: string[]; input: string | undefined }[] = [];
    const keychain: Run = (_command, args, input) => {
      calls.push({ args, input });
      return { status: 0, stdout: args[0] === "find-generic-password" ? "forge-key\n" : "" };
    };
    const result = await run(["set-key"], { stdin: "forge-key\n", keychain, env: {} });
    expect(result.code).toBe(0);
    expect(calls.map((call) => call.args[0])).toEqual(["add-generic-password", "find-generic-password"]);
    expect(calls[0]!.input).toBe("forge-key\nforge-key\n");
    expect(result.out).not.toContain("forge-key");
    expect(result.err).not.toContain("forge-key");
  });

  it("refuses an empty stdin", async () => {
    const result = await run(["set-key"], { stdin: "" });
    expect(result.code).toBe(1);
    expect(result.err).toContain("empty");
  });
});

describe("usage", () => {
  it("an unknown command prints usage and exits 2", async () => {
    const result = await run(["launch"]);
    expect(result.code).toBe(2);
    expect(result.err).toContain("usage: coreweave-provider");

    const help = await run(["--help"]);
    expect(help.code).toBe(0);
    expect(help.out).toContain("usage: coreweave-provider");
  });
});
