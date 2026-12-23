// The Forge API key: from `WANDB_API_KEY`, else from the macOS Keychain, where `set-key` puts it.

import { type SpawnSyncOptionsWithStringEncoding, spawnSync } from "node:child_process";

import { ContractError } from "./errors.js";

/** Runs `command` with `args`, writing `input` to its stdin; `status` is `null` if it didn't run. */
export type Run = (
  command: string,
  args: string[],
  input?: string,
) => { status: number | null; stdout: string; stderr?: string };

const SERVICE = "eevee.coreweave";
const ITEM = ["-s", SERVICE, "-a", "forge-api-key"];

/**
 * Runs a program to completion in a session of its own. `security` reads a password from the
 * terminal when it has one, so without its own session it would ignore `input` and wait there.
 * Node's types leave `detached` out of `spawnSync`'s options, but `spawnSync` honors it.
 */
export const runCommand: Run = (command, args, input) => {
  const options: SpawnSyncOptionsWithStringEncoding & { detached: boolean } = {
    input: input ?? "",
    detached: true,
    encoding: "utf8",
    // A Keychain that asks the user something waits for them; this only stops a hang.
    timeout: 120_000,
  };
  const ran = spawnSync(command, args, options);
  return { status: ran.status, stdout: ran.stdout ?? "", stderr: ran.stderr ?? "" };
};

/** The Forge API key: `WANDB_API_KEY` when set, else the Keychain's; `auth` when neither has one. */
export function forgeKey(env: Record<string, string | undefined>, run: Run): string {
  const fromEnv = env.WANDB_API_KEY;
  if (fromEnv !== undefined && fromEnv !== "") return fromEnv;
  const stored = keychainKey(run);
  if (stored !== undefined) return stored;
  throw new ContractError(
    "auth",
    "no Forge API key: set WANDB_API_KEY, or store one in the Keychain with `coreweave-provider set-key`",
  );
}

function keychainKey(run: Run): string | undefined {
  const found = run("security", ["find-generic-password", ...ITEM, "-w"]);
  const key = found.stdout.trim();
  return found.status === 0 && key !== "" ? key : undefined;
}

/** Stores `key` in the Keychain, passing it on `security`'s stdin so no process list shows it. */
export function setKey(key: string, run: Run): void {
  if (key === "") throw new ContractError("invalid", "the key is empty");
  if (/\s/.test(key)) throw new ContractError("invalid", "the key has a space or line break in it");
  // With `-w` last, `security` reads the password from stdin, then again to confirm it.
  const added = run("security", ["add-generic-password", "-U", ...ITEM, "-w"], `${key}\n${key}\n`);
  if (added.status !== 0) {
    // Its stderr holds only its prompts and its reason, never the key.
    const reason = (added.stderr ?? "").trim().split("\n").pop() ?? "";
    throw new ContractError("provider", `security add-generic-password failed (exit ${added.status ?? "none"}): ${reason}`);
  }
  // When the two readings differ, `security` stores an empty password and still exits 0.
  if (keychainKey(run) !== key) throw new ContractError("provider", "the Keychain didn't store the key");
}
