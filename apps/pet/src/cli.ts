import { defaultConfigPath } from "./config";

export interface Options {
  config: string;
  client_bin?: string;
  session_bin?: string;
  queue_capacity?: number;
}

export type ParseResult =
  | { kind: "run"; options: Options }
  | { kind: "help" };

export function parseArgs(args: string[]): ParseResult {
  const options: Options = {
    config: defaultConfigPath()
  };
  for (let index = 0; index < args.length; index += 1) {
    const argument = args[index]!;
    switch (argument) {
      case "--config":
        options.config = nextValue(args, ++index, argument);
        break;
      case "--client-bin":
        options.client_bin = nextValue(args, ++index, argument);
        break;
      case "--session-bin":
        options.session_bin = nextValue(args, ++index, argument);
        break;
      case "--queue-capacity": {
        const value = Number(nextValue(args, ++index, argument));
        if (!Number.isInteger(value) || value < 1) {
          throw new Error("--queue-capacity must be a positive integer");
        }
        options.queue_capacity = value;
        break;
      }
      case "-h":
      case "--help":
        return { kind: "help" };
      default:
        throw new Error(`unknown option: ${argument}`);
    }
  }
  return { kind: "run", options };
}

export function help(): string {
  return `tokn pet supervisor

Usage:
  bun run start [options]

Options:
  --config <path>         Router config (default: ~/.tokn/pet/pet.yaml)
  --client-bin <path>     Prebuilt tokn-pet-client executable
  --session-bin <path>    Prebuilt tokn-session executable
  --queue-capacity <n>    Per-worker bounded queue size (default: 256)
  -h, --help              Show this help`;
}

function nextValue(args: string[], index: number, option: string): string {
  const value = args[index];
  if (!value) {
    throw new Error(`${option} requires a value`);
  }
  return value;
}
