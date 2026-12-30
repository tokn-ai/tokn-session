#!/usr/bin/env bun

import { PetClient, withShutdown, type ClientOptions } from "@tokn/pet-client";
import { IMAGE_PROTOCOLS, type ImageProtocolOption } from "./image_protocol";
import { loadPetArt, selectPose } from "./art";
import { renderScreen } from "./renderer";
import { PET_STATES, type PetFocus, type PetSnapshot, type PetState } from "./state";
import { TerminalPetWorker } from "./worker";

interface Options extends ClientOptions {
  mode: "live" | "demo" | "snapshot";
  color: boolean;
  name: string;
  protocol: ImageProtocolOption;
  snapshot_state?: PetState;
}

try {
  const options = parseArgs(process.argv.slice(2));
  if (options.mode === "snapshot") {
    await writeSnapshot(options);
  } else {
    await withShutdown(async (shutdown) => {
      const client = new PetClient(options);
      const start = Date.now();
      const demo = options.mode === "demo";
      const worker = await TerminalPetWorker.create({
        color: options.color, protocol: options.protocol, name: options.name,
        source_label: demo ? "demo" : "Connecting to Tokn",
        on_quit: () => shutdown.abort(),
        ...(demo ? { demo: (now: number) => demoSnapshot(start, now) } : { send: client.submit })
      });
      try {
        await worker.start();
        const signal = shutdown.signal;
        if (demo) {
          if (!signal.aborted) await new Promise<void>((resolve) => signal.addEventListener("abort", () => resolve(), { once: true }));
        } else {
          await client.follow((event) => worker.handle(event), {
            signal, interactive: true, diagnostics: "ignore",
            on_status: (connected) => worker.connectionChanged(connected)
          });
        }
      } finally {
        await worker.stop();
      }
    });
  }
} catch (error) {
  process.stderr.write(sanitizeDiagnostic(errorMessage(error)) + "\n");
  process.exitCode = 1;
}

async function writeSnapshot(runOptions: Options): Promise<void> {
  const art = await loadPetArt();
  const nowMs = Date.now();
  const state = runOptions.snapshot_state ?? "running";
  const snapshot = syntheticSnapshot(state, nowMs);
  const pose = selectPose(state, nowMs, nowMs);
  const screen = renderScreen(snapshot, art[pose].ansi, {
    source_label: "snapshot",
    control_mode: "none"
  }, {
    columns: 64,
    rows: 22,
    color: runOptions.color,
    image_protocol: "ansi",
    name: runOptions.name,
    now_ms: nowMs
  });
  const output = trimBlankLines(screen.lines).join("\n");
  process.stdout.write(`${output}\n`);
}

function demoSnapshot(startedAt: number, nowMs: number): PetSnapshot {
  const states: PetState[] = [
    "idle",
    "running",
    "needs_input",
    "ready",
    "blocked"
  ];
  const duration = 3_000;
  const index = Math.floor((nowMs - startedAt) / duration) % states.length;
  const state = states[index] ?? "idle";
  const stateChangedAt = startedAt + Math.floor((nowMs - startedAt) / duration) * duration;
  return syntheticSnapshot(state, stateChangedAt);
}

function syntheticSnapshot(state: PetState, stateChangedAt: number): PetSnapshot {
  const completedAt = state === "ready"
    ? stateChangedAt
    : undefined;
  const root: PetFocus = {
    topic: "codex.demo",
    root_topic: "codex.demo",
    depth: 0,
    is_provisional: false,
    state: "idle",
    family_state: state,
    family_last_event_at: stateChangedAt,
    state_changed_at: stateChangedAt,
    last_event_at: stateChangedAt,
    label: state === "idle" ? "No active agents" : "Coordinating subagents",
    provider: "codex",
    project_label: "tokn-agent",
    title: "Terminal pet roster",
    session_id: "demo",
    agent: "root",
    recently_completed: false,
    descendant_count: state === "idle" ? 1 : 2,
    active_descendant_count: state === "idle" ? 0 : 1,
    urgent_descendant_count: state === "needs_input" || state === "blocked" ? 1 : 0,
    recent_descendant_count: 1
  };
  const worker: PetFocus = {
    topic: "codex.worker",
    parent_topic: root.topic,
    root_topic: root.topic,
    depth: 1,
    is_provisional: false,
    state,
    family_state: state,
    family_last_event_at: stateChangedAt,
    state_changed_at: stateChangedAt,
    last_event_at: stateChangedAt,
    label: demoLabel(state),
    provider: "codex",
    project_label: "tokn-agent",
    title: "Improve session show",
    session_id: "worker",
    agent: "Avicenna",
    completed_at: completedAt,
    recently_completed: completedAt !== undefined,
    outcome: completedAt === undefined ? undefined : "completed",
    descendant_count: 0,
    active_descendant_count: 0,
    urgent_descendant_count: 0,
    recent_descendant_count: 0
  };
  const recent: PetFocus = {
    topic: "codex.recent",
    parent_topic: root.topic,
    root_topic: root.topic,
    depth: 1,
    is_provisional: false,
    state: "idle",
    family_state: "idle",
    family_last_event_at: stateChangedAt - 45_000,
    state_changed_at: stateChangedAt - 45_000,
    last_event_at: stateChangedAt - 45_000,
    label: "Updated the SDK documentation",
    provider: "codex",
    project_label: "tokn-agent",
    title: "Document session activity",
    session_id: "recent",
    agent: "Meitner",
    completed_at: stateChangedAt - 45_000,
    recently_completed: true,
    outcome: "completed",
    descendant_count: 0,
    active_descendant_count: 0,
    urgent_descendant_count: 0,
    recent_descendant_count: 0
  };
  const sessions = state === "idle"
    ? [root, recent]
    : [root, worker, recent];
  const focus = state === "idle" ? recent : worker;
  return {
    state: focus.state,
    state_changed_at: focus.state_changed_at,
    active_sessions: state === "idle" ? 0 : 1,
    total_sessions: 3,
    sessions,
    focus
  };
}

function demoLabel(state: PetState): string {
  switch (state) {
    case "idle":
      return "Waiting for session activity";
    case "running":
      return "Editing the session renderer";
    case "needs_input":
      return "Approval required";
    case "ready":
      return "Task complete";
    case "blocked":
      return "Session reported an error";
  }
}

function parseArgs(args: string[]): Options {
  const parsed: Options = {
    mode: "live",
    color: !process.env.NO_COLOR && process.env.TERM !== "dumb",
    name: "Hachiware",
    protocol: "auto"
  };

  for (let index = 0; index < args.length; index += 1) {
    const argument = args[index]!;
    switch (argument) {
      case "--demo":
        parsed.mode = "demo";
        break;
      case "--snapshot": {
        const value = args[++index];
        if (!value || !PET_STATES.includes(value as PetState)) {
          fail(`--snapshot expects one of: ${PET_STATES.join(", ")}`);
        }
        parsed.mode = "snapshot";
        parsed.snapshot_state = value as PetState;
        break;
      }
      case "--client-bin":
        parsed.client_bin = nextValue(args, ++index, "--client-bin");
        break;
      case "--session-bin":
        parsed.session_bin = nextValue(args, ++index, "--session-bin");
        break;
      case "--protocol": {
        const value = nextValue(args, ++index, "--protocol");
        if (!IMAGE_PROTOCOLS.includes(value as ImageProtocolOption)) {
          fail(`--protocol expects one of: ${IMAGE_PROTOCOLS.join(", ")}`);
        }
        parsed.protocol = value as ImageProtocolOption;
        break;
      }
      case "--name":
        parsed.name = nextValue(args, ++index, "--name");
        break;
      case "--no-color":
        parsed.color = false;
        break;
      case "--help":
      case "-h":
        process.stdout.write(`${help()}\n`);
        process.exit(0);
      default:
        fail(`unknown option: ${argument}`);
    }
  }
  return parsed;
}

function nextValue(args: string[], index: number, option: string): string {
  const value = args[index];
  if (!value) {
    fail(`${option} requires a value`);
  }
  return value;
}

function fail(message: string): never {
  process.stderr.write(`${message}\n\n${help()}\n`);
  process.exit(2);
}

function help(): string {
  return `tokn terminal pet

Usage:
  bun run start
  bun run start -- --demo
  bun run start -- --snapshot <state>

Options:
  --demo                  Cycle through every pet state
  --snapshot <state>      Print one ANSI frame and exit
  --client-bin <path>     Prebuilt tokn-pet-client executable
  --session-bin <path>    Prebuilt tokn-session executable
  --protocol <mode>       auto, ansi, kitty, or kitty_file
  --name <name>           Change the displayed pet name
  --no-color              Disable truecolor output
  -h, --help              Show this help

The pet follows the local daemon. Press Enter to send a message. Use
Up/Down or j/k to select a session, a for automatic focus, c to clear its
notification, and q or Escape to quit.`;
}

function trimBlankLines(lines: string[]): string[] {
  const copy = [...lines];
  while (copy[0]?.trim().length === 0) {
    copy.shift();
  }
  while (copy.at(-1)?.trim().length === 0) {
    copy.pop();
  }
  return copy;
}

function errorMessage(error: unknown): string {
  return error instanceof Error ? error.message : String(error);
}

function sanitizeDiagnostic(value: string): string {
  return Bun
    .stripANSI(value)
    .replaceAll(/[\u0000-\u0008\u000b\u000c\u000e-\u001f\u007f-\u009f]/g, "")
    .replaceAll(/\s+/g, " ")
    .trim();
}
