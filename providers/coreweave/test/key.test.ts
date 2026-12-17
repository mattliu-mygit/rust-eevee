import { describe, expect, it } from "vitest";

import { toKind } from "../src/errors.js";
import { type Run, forgeKey, setKey } from "../src/key.js";

/** A `run` that records each call and answers from `answer`, so no test touches the Keychain. */
function recorder(answer: (args: string[]) => { status: number | null; stdout: string }) {
  const calls: { command: string; args: string[]; input: string | undefined }[] = [];
  const run: Run = (command, args, input) => {
    calls.push({ command, args, input });
    return answer(args);
  };
  return { calls, run };
}

const FIND = ["find-generic-password", "-s", "eevee.coreweave", "-a", "forge-api-key", "-w"];
const ADD = ["add-generic-password", "-U", "-s", "eevee.coreweave", "-a", "forge-api-key", "-w"];

describe("forgeKey", () => {
  it("the environment wins over the Keychain, and a missing key names set-key", () => {
    const keychain = recorder(() => ({ status: 0, stdout: "from-keychain\n" }));
    expect(forgeKey({ WANDB_API_KEY: "from-env" }, keychain.run)).toBe("from-env");
    expect(keychain.calls).toEqual([]);

    expect(forgeKey({ WANDB_API_KEY: "" }, keychain.run)).toBe("from-keychain");
    expect(keychain.calls).toEqual([{ command: "security", args: FIND, input: undefined }]);

    // `security` answers 44 when there is no such item, and `null` when it couldn't start.
    for (const status of [44, null]) {
      const missing = recorder(() => ({ status, stdout: "" }));
      let thrown: unknown;
      try {
        forgeKey({}, missing.run);
      } catch (error) {
        thrown = error;
      }
      const mapped = toKind(thrown);
      expect(mapped.kind).toBe("auth");
      expect(mapped.message).toContain("coreweave-provider set-key");
      expect(mapped.message).toContain("WANDB_API_KEY");
    }
  });
});

describe("forgeKey with a key left under the old name", () => {
  it("says to run set-key again, without reading the old key", () => {
    const OLD = ["find-generic-password", "-s", "execution-providers.coreweave", "-a", "forge-api-key"];
    const keychain = recorder((args) =>
      args.includes("execution-providers.coreweave")
        ? { status: 0, stdout: 'keychain: "/home/user/Library/Keychains/login.keychain-db"\n' }
        : { status: 44, stdout: "" },
    );
    let thrown: unknown;
    try {
      forgeKey({}, keychain.run);
    } catch (error) {
      thrown = error;
    }
    const mapped = toKind(thrown);
    expect(mapped.kind).toBe("auth");
    expect(mapped.message).toContain("execution-providers.coreweave");
    expect(mapped.message).toContain("eevee.coreweave");
    expect(mapped.message).toContain("coreweave-provider set-key");
    expect(keychain.calls).toEqual([
      { command: "security", args: FIND, input: undefined },
      // Only whether the item exists: no `-w` or `-g`, so `security` never prints its password.
      { command: "security", args: OLD, input: undefined },
    ]);

    // With the environment's key, neither item is looked at.
    const unused = recorder(() => ({ status: 0, stdout: "" }));
    expect(forgeKey({ WANDB_API_KEY: "from-env" }, unused.run)).toBe("from-env");
    expect(unused.calls).toEqual([]);
  });
});

describe("setKey", () => {
  it("set-key passes the key on stdin, never in argv", () => {
    const key = "forge-key-0123456789";
    const keychain = recorder((args) => ({ status: 0, stdout: args[0] === "find-generic-password" ? `${key}\n` : "" }));
    setKey(key, keychain.run);

    // `security` reads the key twice: once, and again to confirm it.
    expect(keychain.calls[0]).toEqual({ command: "security", args: ADD, input: `${key}\n${key}\n` });
    // It reads the key back, because `security` stores an empty password and exits 0 when the two
    // readings differ.
    expect(keychain.calls[1]).toEqual({ command: "security", args: FIND, input: undefined });
    for (const call of keychain.calls) {
      expect(call.args.join(" ")).not.toContain(key);
    }
  });

  it("refuses a key the Keychain didn't store, and an empty or spaced key", () => {
    const wrong = recorder(() => ({ status: 0, stdout: "" }));
    expect(() => setKey("forge-key", wrong.run)).toThrow(/didn't store/);

    const unused = recorder(() => ({ status: 0, stdout: "" }));
    expect(() => setKey("", unused.run)).toThrow(/empty/);
    expect(() => setKey("two words", unused.run)).toThrow(/space/);
    expect(unused.calls).toEqual([]);
  });
});
