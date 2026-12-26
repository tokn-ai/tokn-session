// Profile the release host and production UI using an isolated copy. Only
// report measurements. Provider errors and browser diagnostics can contain
// transcript text, paths, or credentials and must never reach stdout/stderr.
import { execFile, spawn } from "node:child_process";
import { randomBytes } from "node:crypto";
import { appendFile } from "node:fs/promises";
import { join, resolve } from "node:path";
import { createInterface } from "node:readline";
import { setTimeout as wait } from "node:timers/promises";
import { fileURLToPath } from "node:url";
import { promisify } from "node:util";
import { firefox, type Browser, type Locator } from "@playwright/test";
import { installProbe, type Action } from "./profile-session-page";
import { profileOptions, withProfileSource, type ProfileSource, type Settings } from "./profile-session-source";
import { isolatedViewerEnvironment } from "./session-demo";

const viewer = fileURLToPath(new URL("../", import.meta.url));
const binary = resolve(viewer, "../..", process.env.CARGO_TARGET_DIR || "target", "release",
  process.platform === "win32" ? "tokn-viewer-api.exe" : "tokn-viewer-api");
const usage = "profile:session [--source codex|pi|dsh|qoder|grok|workbuddy|opencode|zcode --file PATH] [--row N] [--replay-lines N] [--pages N] [--runs N] [--native]";

let progress = "options";
const shutdown = new AbortController();
const runFile = promisify(execFile);

// Sample after the timed action so the measurement itself stays out of the
// critical path. A missing ps command or restricted process table is fine.
async function hostResidentBytes(pid: number | undefined): Promise<number | null> {
  if (!pid || (process.platform !== "darwin" && process.platform !== "linux")) return null;
  try {
    const { stdout } = await runFile("ps", ["-p", String(pid), "-o", "rss="], { timeout: 2_000 });
    const bytes = Number(stdout.trim()) * 1024;
    return Number.isSafeInteger(bytes) && bytes > 0 ? bytes : null;
  } catch {
    return null;
  }
}

async function run(browser: Browser, settings: Settings, run: number, source: ProfileSource) {
  const { home, copy, source_bytes, tail } = source;
  const signal = shutdown.signal;
  signal.throwIfAborted();
  let context: import("@playwright/test").BrowserContext | undefined;
  let stop: (() => Promise<void>) | undefined;
  try {
    const token = randomBytes(32).toString("hex");
    progress = "start release host";
    const host = spawn(binary, [
      "--bind", "127.0.0.1:0", "--web-root", join(viewer, "dist"),
      "--index-path", join(home, "index.sqlite"), ...(settings.native ? ["--native"] : []),
    ], {
      cwd: home, signal, stdio: ["ignore", "ignore", "pipe"],
      env: { ...isolatedViewerEnvironment(home), TOKN_VIEWER_TOKEN: token, TOKN_VIEWER_PROFILE: "1" },
    });
    const closed = new Promise<void>((resolve) => host.once("close", () => resolve()));
    stop = async () => {
      host.kill();
      const kill = setTimeout(() => host.kill("SIGKILL"), 3_000);
      await closed;
      clearTimeout(kill);
    };
    const stages: Record<string, number[]> = Object.create(null);
    const endpoint = await new Promise<string>((resolve, reject) => {
      const timer = setTimeout(() => reject(new Error()), 20_000);
      host.once("error", reject);
      host.once("close", () => { clearTimeout(timer); reject(new Error()); });
      createInterface({ input: host.stderr }).on("line", (line) => {
        const url = /^Viewer listening on (http:\/\/127\.0\.0\.1:\d+)$/.exec(line);
        if (url) { clearTimeout(timer); resolve(url[1]); }
        const timing = /^viewer-stage ([a-z_]+) (\d+)$/.exec(line);
        if (timing) (stages[timing[1]] ??= []).push(Number(timing[2]) / 1000);
      });
    });
    context = await browser.newContext({ viewport: { width: 1366, height: 900 }, serviceWorkers: "block" });
    await context.route("**/*", (route) =>
      new URL(route.request().url()).origin === endpoint ? route.continue() : route.abort());
    const page = await context.newPage();
    let page_errors = 0;
    let failedRequests = 0;
    const failedImages: Promise<boolean>[] = [];
    page.on("pageerror", () => ++page_errors);
    page.on("response", (response) => {
      if (response.status() < 400) return;
      const path = new URL(response.url()).pathname;
      if (!path.startsWith("/api/v1/")) return;
      ++failedRequests;
      if (path === "/api/v1/load_session_image") {
        // Classify only the host's fixed local-file error. Never log the
        // response, which could include private session or provider data.
        failedImages.push(response.json().then((body) => body?.error === "Image file is unavailable").catch(() => false));
      }
    });
    await page.addInitScript(installProbe);
    progress = "inbox";
    await page.goto(endpoint + "/#token=" + token, { waitUntil: "domcontentloaded" });
    const measure = async (action: Action, button?: Locator) => {
      progress = action;
      if (button) {
        await button.evaluate((element, key) => {
          window.sessionProbe.begin(key, element);
          (element as HTMLElement).click();
        }, action);
      } else if (action === "replay" && tail) {
        await page.evaluate(() => window.sessionProbe.begin("replay"));
        await appendFile(copy, tail);
      }
      await page.waitForFunction(() => window.sessionProbe.ready(), null, { timeout: 30_000 });
      // Include follow-up reads and scope changes in the request count.
      await wait(250);
      const data = await page.evaluate(() => window.sessionProbe.report());
      const host_rss_bytes = await hostResidentBytes(host.pid);
      const api_errors = failedRequests;
      failedRequests = 0;
      const failures = await Promise.all(failedImages.splice(0));
      const image_errors = failures.length;
      const unavailable_image_files = failures.filter(Boolean).length;
      const errors = page_errors + api_errors;
      console.log(JSON.stringify({
        run, source: settings.source, source_bytes, ...data,
        stages_ms: stages, host_rss_bytes, page_errors, api_errors, image_errors, unavailable_image_files, errors,
      }));
      for (const key of Object.keys(stages)) delete stages[key];
      if (errors > image_errors) throw new Error();
      // Thumbnails load independently of the session update. A missing
      // local attachment still fails the run, but let the trace finish.
      if (image_errors) {
        if (!process.exitCode) console.error("A session image request failed. Continuing the trace.");
        process.exitCode = 1;
      }
    };
    await measure("inbox");
    await measure("open", page.locator(".inbox-row").nth(settings.row));
    if (tail) await measure("replay");
    const earlier = page.getByRole("button", { name: "Load earlier turns", exact: true });
    for (let i = 0; i < settings.pages && await earlier.isVisible(); ++i) await measure("earlier", earlier);
    const work = page.locator(".timeline .trajectory-section__toggle[aria-expanded=false]").last();
    if (await work.isVisible()) await measure("work", work);
    const inspect = page.locator('.timeline .message-event__inspect[aria-label^="Inspect"]').last();
    if (await inspect.isVisible()) {
      await measure("inspect", inspect);
      await page.keyboard.press("Escape");
    }
    const newer = page.getByRole("button", { name: "Load newer events", exact: true });
    for (let i = 0; i < settings.pages && await newer.isVisible(); ++i) await measure("newer", newer);
  } finally {
    await context?.close().catch(() => {});
    await stop?.();
  }
}

async function main() {
  const args = process.argv.slice(2);
  if (args.length === 1 && args[0] === "--help") {
    console.log(usage);
    return;
  }
  const settings = await profileOptions(args);
  progress = "launch Firefox";
  // Let the source scope clean up even if the user interrupts a run.
  let browser: Browser | undefined;
  const interrupt = () => {
    shutdown.abort();
    process.exitCode = 130;
    void browser?.close().catch(() => {});
  };
  const signals = ["SIGINT", "SIGTERM", "SIGHUP"] as const;
  for (const signal of signals) process.on(signal, interrupt);
  try {
    const instance = await firefox.launch({
      headless: true, handleSIGINT: false, handleSIGTERM: false, handleSIGHUP: false,
      firefoxUserPrefs: { "network.prefetch-next": false, "network.dns.disablePrefetch": true },
    });
    browser = instance;
    for (let i = 1; i <= settings.runs; ++i) {
      shutdown.signal.throwIfAborted();
      progress = "copy";
      await withProfileSource(settings, (source) => run(instance, settings, i, source));
    }
  } finally {
    await browser?.close().catch(() => {});
    for (const signal of signals) process.off(signal, interrupt);
  }
}

main().catch(() => {
  if (shutdown.signal.aborted) return;
  console.error(progress === "options" ? usage : `Session profile failed during ${progress}. No session data was logged.`);
  process.exitCode = 1;
});
