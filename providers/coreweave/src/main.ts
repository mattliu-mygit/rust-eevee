// `coreweave-provider serve`: the contract on stdin and stdout, the log on stderr.

import { ContractError } from "./errors.js";
import { Methods } from "./methods.js";
import { createSandboxes } from "./sdk.js";
import { routeConsoleTo, serve } from "./serve.js";

async function main(args: string[]): Promise<number> {
  // Before anything else runs: stdout carries only JSON-RPC lines.
  routeConsoleTo(process.stderr);
  if (args[0] !== "serve") {
    process.stderr.write("usage: coreweave-provider serve\n");
    return 2;
  }
  const methods = new Methods((options) => {
    const key = process.env.WANDB_API_KEY;
    if (key === undefined || key === "") {
      throw new ContractError("auth", "no Forge API key: set WANDB_API_KEY");
    }
    return createSandboxes(key, options.team);
  });
  await serve(process.stdin, process.stdout, process.stderr, methods);
  return 0;
}

main(process.argv.slice(2)).then(
  // The SDK's connections would keep Node running; exit once stdout has drained.
  (code) => process.stdout.write("", () => process.exit(code)),
  (error) => {
    process.stderr.write(`coreweave-provider: ${error instanceof Error ? error.message : String(error)}\n`);
    process.exit(1);
  },
);
