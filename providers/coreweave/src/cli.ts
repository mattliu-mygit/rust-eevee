// `coreweave-provider`'s commands: `serve`, which speaks the contract, and the one-shot `check`,
// `list`, `delete`, and `set-key`, which people run by hand.

import { createInterface } from "node:readline";
import type { Readable, Writable } from "node:stream";

import { toKind } from "./errors.js";
import { type Run, forgeKey, setKey } from "./key.js";
import { Methods } from "./methods.js";
import type { Sandboxes } from "./sdk.js";
import { serve } from "./serve.js";

export interface Io {
  stdin: Readable;
  stdout: Writable;
  stderr: Writable;
  env: Record<string, string | undefined>;
}

export interface Deps {
  /** The `Sandboxes` for a Forge key and team. */
  connect: (key: string, team: string | undefined) => Sandboxes;
  run: Run;
}

const USAGE = `usage: coreweave-provider serve
       coreweave-provider check [--team TEAM]
       coreweave-provider list [--team TEAM] [--label KEY=VALUE]...
       coreweave-provider delete [--team TEAM] ID
       coreweave-provider set-key          (reads the Forge API key from stdin)
`;

class Usage extends Error {}

/** Runs one command and answers its exit code: 0, 1 when it fails, 2 for a usage error. */
export async function cli(args: string[], io: Io, deps: Deps): Promise<number> {
  const methods = new Methods((options) => deps.connect(forgeKey(io.env, deps.run), options.team));
  try {
    const [command, ...rest] = args;
    switch (command) {
      case "serve":
        if (rest.length > 0) throw new Usage("serve takes no arguments");
        await serve(io.stdin, io.stdout, io.stderr, methods);
        return 0;
      case "check":
        await oneShot(methods, flags(rest, 0, false), "check", {});
        io.stdout.write("ok\n");
        return 0;
      case "list": {
        const parsed = flags(rest, 0, true);
        const result = (await oneShot(methods, parsed, "list", { labels: parsed.labels })) as {
          environments: { id: string; labels: Record<string, string>; state: string }[];
        };
        for (const environment of result.environments) {
          const labels = Object.entries(environment.labels)
            .sort(([a], [b]) => (a < b ? -1 : 1))
            .map(([key, value]) => `${key}=${value}`);
          io.stdout.write(`${[environment.id, environment.state, ...labels].join(" ")}\n`);
        }
        return 0;
      }
      case "delete": {
        const parsed = flags(rest, 1, false);
        await oneShot(methods, parsed, "delete", { id: parsed.positional[0] });
        return 0;
      }
      case "set-key":
        if (rest.length > 0) throw new Usage("set-key takes no arguments; it reads the key from stdin");
        setKey(await firstLine(io.stdin), deps.run);
        io.stderr.write("coreweave-provider: stored the Forge API key in the Keychain\n");
        return 0;
      case "help":
      case "--help":
      case "-h":
        io.stdout.write(USAGE);
        return 0;
      default:
        throw new Usage(command === undefined ? "no command" : `unknown command ${command}`);
    }
  } catch (error) {
    if (error instanceof Usage) {
      io.stderr.write(`coreweave-provider: ${error.message}\n${USAGE}`);
      return 2;
    }
    const mapped = toKind(error);
    io.stderr.write(`coreweave-provider: ${mapped.kind}: ${mapped.message}\n`);
    return 1;
  }
}

interface Flags {
  team: string | undefined;
  labels: Record<string, string>;
  positional: string[];
}

/**
 * `--team TEAM`, each `--label KEY=VALUE` when `labels`, and exactly `positionals` other arguments.
 * `list` itself checks the labels against the label rule.
 */
function flags(args: string[], positionals: number, labels: boolean): Flags {
  const parsed: Flags = { team: undefined, labels: {}, positional: [] };
  for (let i = 0; i < args.length; i++) {
    const arg = args[i]!;
    if (arg === "--team" || (labels && arg === "--label")) {
      const value = args[++i];
      if (value === undefined) throw new Usage(`${arg} needs a value`);
      if (arg === "--team") {
        parsed.team = value;
      } else {
        const eq = value.indexOf("=");
        if (eq < 0) throw new Usage(`the label ${value} isn't k=v`);
        parsed.labels[value.slice(0, eq)] = value.slice(eq + 1);
      }
    } else if (arg.startsWith("--")) {
      throw new Usage(`unknown flag ${arg}`);
    } else {
      parsed.positional.push(arg);
    }
  }
  if (parsed.positional.length !== positionals) {
    throw new Usage(`expected ${positionals === 0 ? "no" : positionals} argument${positionals === 1 ? "" : "s"} besides flags`);
  }
  return parsed;
}

/** Initializes `methods` with the team, as a client would, then makes one call. */
async function oneShot(methods: Methods, parsed: Flags, method: string, params: object): Promise<unknown> {
  const noNotifications = () => {};
  await methods.call(
    "initialize",
    0,
    { contract_versions: [1], options: parsed.team === undefined ? {} : { team: parsed.team } },
    noNotifications,
  );
  return methods.call(method, 1, params, noNotifications);
}

/** The first line of `input`, without its line break; "" when there is none. */
async function firstLine(input: Readable): Promise<string> {
  for await (const line of createInterface({ input, crlfDelay: Infinity })) return line.trim();
  return "";
}
