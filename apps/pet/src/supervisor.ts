import type { PetEvent } from "@tokn/pet-client/protocol";
import { PetClient, withShutdown, type ClientOptions } from "@tokn/pet-client";

import type { PetConfig } from "./config";
import { RuleEngine } from "./rules";
import { WorkerRuntime } from "./runtime";
import { createWorker } from "./workers";

export interface SupervisorOptions extends ClientOptions {
  queue_capacity?: number;
}

interface NamedRuntime {
  name: string;
  type: "terminal" | "discord";
  runtime: WorkerRuntime;
}

export async function runSupervisor(
  config: PetConfig,
  options: SupervisorOptions
): Promise<void> {
  return withShutdown((shutdown) => supervise(config, options, shutdown));
}

async function supervise(config: PetConfig, options: SupervisorOptions, abort: AbortController) {
  const sessions = new PetClient(options);

  const rules = new RuleEngine(config.rules);
  const workers = new Map<string, NamedRuntime>();
  for (const [name, workerConfig] of Object.entries(config.workers)) {
    const created = await createWorker(name, workerConfig, () => abort.abort(), sessions.submit);
    workers.set(name, {
      name,
      type: created.type,
      runtime: new WorkerRuntime(created.worker, {
        ...(options.queue_capacity === undefined
          ? {}
          : { capacity: options.queue_capacity }),
        on_error: (error) => {
          process.stderr.write(
            `worker ${name} failed to handle an event: ${errorMessage(error)}\n`
          );
        }
      })
    });
  }

  const ordered = [...workers.values()].sort((left, right) => {
    return Number(left.type === "terminal") - Number(right.type === "terminal");
  });
  const started: NamedRuntime[] = [];
  try {
    for (const worker of ordered) {
      await worker.runtime.start();
      started.push(worker);
    }
    const terminal = ordered.some((worker) => worker.type === "terminal");
    await sessions.follow((event) => routeEvent(event, rules, workers), {
      interactive: terminal,
      diagnostics: terminal ? "ignore" : "inherit",
      on_status: (connected) => {
        for (const worker of started) worker.runtime.connectionChanged(connected);
      },
      signal: abort.signal
    });
  } finally {
    abort.abort();
    for (const worker of started.reverse()) {
      await worker.runtime.stop();
    }
  }
}

async function routeEvent(
  event: PetEvent,
  rules: RuleEngine,
  workers: Map<string, NamedRuntime>
): Promise<void> {
  await Promise.all(rules.targets(event).map(async (name) => {
    const worker = workers.get(name);
    if (!worker) {
      throw new Error(`rule selected unknown worker ${name}`);
    }
    await worker.runtime.enqueue(event);
  }));
}

function errorMessage(error: unknown): string {
  return error instanceof Error ? error.message : String(error);
}
