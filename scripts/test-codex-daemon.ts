// Run with `bun scripts/test-codex-daemon.ts` on a Unix host with Codex installed.
// Keep real user configuration, credentials and running daemons out of the test.
import { existsSync, mkdirSync, mkdtempSync, rmSync } from "node:fs";
import { dirname, join, resolve } from "node:path";

const codex = Bun.which(process.env.TOKN_SESSION_CODEX_EXECUTABLE || "codex");
if (!codex) throw new Error("Set TOKN_SESSION_CODEX_EXECUTABLE or install the Codex CLI.");

const build = Bun.spawnSync([
  "cargo", "build", "--locked", "--message-format=json-render-diagnostics",
  "-p", "tokn-session-cli", "--bin", "tokn-session",
  "-p", "tokn-interaction-tests", "--test", "sdk_codex",
], { cwd: resolve(import.meta.dir, ".."), stderr: "inherit" });
if (build.exitCode !== 0) throw new Error("Could not build the SDK test executables.");
const binaries = new Map<string, string>();
for (const line of build.stdout.toString().trim().split("\n")) {
  const item = JSON.parse(line);
  if (item.reason === "compiler-artifact" && item.executable) {
    binaries.set(item.target.name, item.executable);
  }
}
const cli = binaries.get("tokn-session");
const suite = binaries.get("sdk_codex");
if (!cli || !suite) throw new Error("Missing SDK test executables.");

for (const test of [
  "cli_daemon::observes_peer_threads_without_resuming_or_binding",
  "cli_daemon::inherits_native_tools_and_follows_a_second_client",
  "cli_reconnect::fresh_send_rejoins_the_same_daemon_after_losing_only_tokns_socket",
  "external_writer::cli_daemon_queues_once_for_an_external_writer",
  "external_writer::cli_daemon_sends_while_another_client_keeps_the_thread_open",
  "managed_history::sdk_follows_native_codex_history_across_ownership_changes",
]) {
  // Keep Unix socket paths short, including on macOS.
  const root = mkdtempSync("/tmp/tokn-codex-");
  const directory = (name: string) => {
    const path = join(root, name);
    mkdirSync(path, { mode: 0o700 });
    return path;
  };
  const env = {
    PATH: `${dirname(codex)}:/usr/bin:/bin`,
    LANG: "C.UTF-8",
    HOME: directory("home"),
    CODEX_HOME: directory("codex"),
    TMPDIR: directory("tmp"),
    XDG_DATA_HOME: directory("data"),
    XDG_CONFIG_HOME: directory("config"),
    XDG_CACHE_HOME: directory("cache"),
    XDG_STATE_HOME: directory("state"),
    TOKN_SDK_TEST_ROOT: root,
    TOKN_SDK_TEST_CLI: cli,
    TOKN_SESSION_CODEX_EXECUTABLE: codex,
    HTTP_PROXY: "http://127.0.0.1:9",
    HTTPS_PROXY: "http://127.0.0.1:9",
    NO_PROXY: "localhost,127.0.0.1",
  };
  const run = (args: string[], timeout = 15_000) => Bun.spawnSync(args, {
    env, cwd: root, timeout, stdin: "ignore", stdout: "inherit", stderr: "inherit",
  }).exitCode === 0;
  try {
    if (!run([codex, "--version"])) throw new Error("Cannot run Codex.");
    const list = Bun.spawnSync([suite, "--ignored", "--list"], { env, cwd: root });
    if (!list.stdout.toString().split("\n").includes(`${test}: test`)) throw new Error(`Missing test ${test}.`);
    if (!run([suite, "--ignored", "--exact", test, "--nocapture"], 140_000)) {
      throw new Error("Codex daemon test failed.");
    }
  } finally {
    run([cli, "daemon", "stop"]);
    if (existsSync(join(env.CODEX_HOME, "app-server-control/app-server-control.sock"))) {
      if (!run([codex, "app-server", "daemon", "stop"])) {
        throw new Error(`Could not stop the test daemon in ${root}`);
      }
    }
    rmSync(root, { recursive: true, force: true });
  }
}
