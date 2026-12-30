// Run explicitly with bun run test:daemon on Unix. Exercise the actual
// SDK process, CLI, indexer and worker against isolated synthetic history.
import assert from "node:assert/strict";
import { appendFileSync, mkdirSync, mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { PetClient, petBinaries } from "@tokn/pet-client";
import { DiscordPet } from "@tokn/discord-pet/pet";

if (process.platform === "win32") throw new Error("Use a Unix host for isolated HOME discovery");
const [client_bin, session_bin] = petBinaries({});
const home = mkdtempSync(join(tmpdir(), "tokn-pet-"));
const env = { HOME: home, PATH: "/usr/bin:/bin", LANG: "C.UTF-8", TMPDIR: home };
const codexId = "12345678-1234-1234-1234-123456789012";
const pi = join(home, ".pi/agent/sessions/one.jsonl");
const codex = join(home, ".codex/sessions/2026/01/01/rollout-2026-01-01T00-00-00-" + codexId + ".jsonl");
const past = "2026-01-01T00:00:00.000Z";
function append(path: string, row: object) {
  appendFileSync(path, JSON.stringify(row) + "\n");
}
function prompt(text: string, timestamp: string | null) {
  append(pi, { type: "message", id: text, timestamp,
    message: { role: "user", content: [{ type: "text", text }] } });
}
function answer(text: string, timestamp: string) {
  append(codex, { type: "response_item", timestamp, payload: {
    type: "message", role: "assistant", phase: "final_answer", content: [{ type: "output_text", text }]
  } });
}
function stopDaemon() {
  return Bun.spawnSync([session_bin, "daemon", "stop"], { env, cwd: home, timeout: 10000 });
}

const controller = new AbortController();
const statuses: boolean[] = [];
const posts: string[] = [];
let observer: Promise<void> | undefined;
let failed: unknown;
let daemon: Bun.Subprocess | undefined;
async function until(predicate: () => boolean) {
  const deadline = Date.now() + 20000;
  while (!predicate()) {
    if (failed) throw failed;
    if (Date.now() >= deadline) throw new Error("Timed out " + JSON.stringify({ statuses, posts }));
    await Bun.sleep(50);
  }
}

try {
  mkdirSync(dirname(pi), { recursive: true });
  mkdirSync(dirname(codex), { recursive: true });
  append(pi, { type: "session", id: "one", cwd: home, timestamp: past });
  append(codex, { type: "session_meta", timestamp: past, payload: {
    id: codexId, cwd: home, timestamp: past, git: { repository_url: "https://user@example.test/org/work.git" }
  } });
  prompt("old prompt", past);
  answer("old answer", past);

  const worker = await DiscordPet.create({
    async createMessage(_channel, message) {
      posts.push(message.embeds[0]!.description);
      return "message-" + posts.length;
    },
    async createThread(_channel, message) { return "thread-" + message; }
  }, "test-channel", join(home, "threads.json"));

  observer = new PetClient({ client_bin, session_bin }).follow(async (event) => {
    if (event.session.provider === "codex") {
      assert.equal(event.session.project?.repository_name, "work");
      assert(!JSON.stringify(event.session).includes("user@example.test"));
    }
    await worker.process(event);
  }, {
    signal: controller.signal, env, on_status: (ready) => statuses.push(ready)
  }).catch((error) => { failed = error; });

  await until(() => statuses[0] === true);
  await Bun.sleep(100);
  prompt("new prompt", new Date().toISOString());
  await until(() => posts.includes("new prompt"));
  answer("new answer", new Date().toISOString());
  await until(() => posts.includes("new answer"));
  prompt("undated append", null);
  await until(() => posts.includes("undated append"));

  assert.equal(stopDaemon().exitCode, 0);
  await until(() => statuses.at(-1) === false);
  prompt("while disconnected", new Date().toISOString());
  daemon = Bun.spawn([session_bin, "daemon"], { env, cwd: home, stdin: "ignore", stdout: "ignore", stderr: "inherit" });
  await until(() => statuses.length >= 3 && statuses.at(-1) === true);
  await Bun.sleep(100);
  prompt("after reconnect", new Date().toISOString());
  await until(() => posts.includes("after reconnect"));
  assert.deepEqual(posts, ["new prompt", "new answer", "undated append", "after reconnect"]);
  console.log("Pet daemon smoke passed for Pi, Codex, undated appends and passive reconnect.");
} finally {
  controller.abort();
  await observer;
  stopDaemon();
  if (daemon && daemon.exitCode === null) {
    daemon.kill();
    await daemon.exited;
  }
  rmSync(home, { recursive: true, force: true });
}
