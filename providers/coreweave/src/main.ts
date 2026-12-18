// The `coreweave-provider` program: `cli.ts` over the process's stdio, CoreWeave, and `security`.

import { cli } from "./cli.js";
import { runCommand } from "./key.js";
import { createSandboxes } from "./sdk.js";
import { keepRunning, routeConsoleTo } from "./serve.js";

// Before anything else runs: stdout carries only JSON-RPC lines or a command's answer.
routeConsoleTo(process.stderr);
// No failure, however it escapes, ends the provider while calls are in flight.
keepRunning(process, process.stderr);

cli(
  process.argv.slice(2),
  { stdin: process.stdin, stdout: process.stdout, stderr: process.stderr, env: process.env },
  { connect: createSandboxes, run: runCommand },
).then(
  // The SDK's connections would keep Node running; exit once stdout has drained.
  (code) => process.stdout.write("", () => process.exit(code)),
  (error) => {
    process.stderr.write(`coreweave-provider: ${error instanceof Error ? error.message : String(error)}\n`);
    process.exit(1);
  },
);
