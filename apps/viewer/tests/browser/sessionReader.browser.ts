import { createServer } from "node:net";
import { mkdir, writeFile } from "node:fs/promises";
import { join } from "node:path";
import { expect, type Page } from "@playwright/test";
import { promptEnd, replyEnd, test, title } from "./sessionFixture";

async function openSession(page: Page, url: string) {
  await page.goto(url, { waitUntil: "domcontentloaded" });
  await page.getByRole("main", { name: "Session workspace" }).getByRole("button", { name: new RegExp(title) }).click();
}

async function makePng(page: Page) {
  return page.evaluate(() => {
    const canvas = document.createElement("canvas");
    canvas.width = canvas.height = 8;
    canvas.getContext("2d")!.fillRect(0, 0, 8, 8);
    return canvas.toDataURL();
  });
}

test("opens web links separately and previews only referenced files on demand", async ({ page, viewer, fixture_home }, info) => {
  await mkdir(join(fixture_home, "src"));
  const source = Array.from({ length: 80 }, (_, i) => `// Line ${i + 1}`);
  source.splice(53, 5, "", "pub fn is_empty(input: &str) -> bool {", "  input.trim().is_empty()", "}", "");
  await writeFile(join(fixture_home, "src", "parser.rs"), source.join("\n"));
  await writeFile(join(fixture_home, "result.png"), Buffer.from((await makePng(page)).split(",")[1], "base64"));
  await writeFile(join(fixture_home, "notes.md"), "# Parser notes\n\n![tracking](https://tracker.test/pixel.png)\n\n**Done.**");
  await viewer.appendTurn("Where did the parser change?", [
    "The [empty input check](src/parser.rs#L55-L57) now ignores spaces. See `notes.md` and the [screenshot](result.png).",
    "Read the [guide](https://docs.example.test/guide) or check [missing file](unknown.txt).",
  ].join("\n\n"));
  const requests: string[] = [];
  page.on("request", request => {
    if (request.url().endsWith("/load_session_file")) requests.push(request.postData() ?? "");
  });
  let tracker = 0;
  await page.route("https://tracker.test/**", route => { tracker++; return route.abort(); });
  await page.context().route("https://docs.example.test/**", route => route.fulfill({ body: "Documentation" }));
  await openSession(page, viewer.url);
  const sourceLink = page.getByRole("button", { name: "empty input check" });
  await expect(sourceLink).toBeVisible();
  expect(requests).toEqual([]);
  await page.screenshot({ path: info.outputPath("file-links.png"), animations: "disabled" });
  await sourceLink.focus();
  await page.keyboard.press("Enter");
  const dialog = page.getByRole("dialog", { name: "File preview" });
  await expect(dialog.locator("mark")).toBeInViewport();
  await expect(dialog.locator("mark")).toContainText("input.trim().is_empty()");
  const markedLine = await dialog.locator("mark").evaluate(node => {
    const gutter = node.closest(".file-source")!.querySelector("pre")!;
    const style = getComputedStyle(gutter);
    const offset = node.getBoundingClientRect().top - gutter.getBoundingClientRect().top - parseFloat(style.paddingTop);
    return Math.round(offset / parseFloat(style.lineHeight)) + 1;
  });
  expect(markedLine).toBe(55);
  expect(await dialog.getByRole("region", { name: "File contents" }).evaluate(node => node.scrollLeft)).toBe(0);
  expect(requests).toHaveLength(1);
  expect(requests[0]).not.toContain("parser.rs");
  await page.screenshot({ path: info.outputPath("file-preview.png"), animations: "disabled" });
  await page.keyboard.press("Escape");
  await expect(sourceLink).toBeFocused();
  await page.getByRole("button", { name: "notes.md" }).click();
  await expect(dialog.getByRole("heading", { name: "Parser notes" })).toBeVisible();
  await dialog.getByRole("button", { name: "Source" }).click();
  await expect(dialog.getByRole("region", { name: "File contents" })).toContainText("# Parser notes");
  expect(tracker).toBe(0);
  await dialog.getByRole("button", { name: "Close file preview" }).click();
  await page.getByRole("button", { name: "screenshot" }).click();
  const image = dialog.getByRole("img", { name: "result.png" });
  await expect(image).toBeVisible();
  await expect(image).toHaveJSProperty("naturalWidth", 8);
  await page.keyboard.press("Escape");
  await page.getByRole("button", { name: "missing file" }).click();
  await expect(dialog.getByRole("alert")).toContainText("File unavailable");
  await writeFile(join(fixture_home, "unknown.txt"), "New file");
  await dialog.getByRole("button", { name: "Try again" }).click();
  await expect(dialog).toContainText("New file");
  await page.keyboard.press("Escape");
  const original = page.url();
  const opened = page.waitForEvent("popup");
  await page.getByRole("link", { name: "guide" }).click();
  const popup = await opened;
  await expect(popup).toHaveURL("https://docs.example.test/guide");
  expect(await popup.evaluate(() => window.opener)).toBeNull();
  await popup.close();
  expect(page.url()).toBe(original);
  expect(await page.evaluate(() => document.documentElement.scrollWidth)).toBeLessThanOrEqual(page.viewportSize()!.width);
});

test("reads Codex history without connecting to the configured app-server", async ({ page, viewer }, info) => {
  let connections = 0;
  const endpoint = createServer(socket => { connections++; socket.destroy(); });
  await new Promise<void>((resolve, reject) => {
    endpoint.once("error", reject);
    endpoint.listen(0, "127.0.0.1", resolve);
  });
  try {
    const address = endpoint.address();
    if (!address || typeof address === "string") throw new Error("Missing loopback test endpoint");
    const url = new URL(viewer.url);
    const token = new URLSearchParams(url.hash.slice(1)).get("token");
    const headers = { Authorization: `Bearer ${token}` };
    const saved = await page.request.post(new URL("/api/v1/save_rpc_runtime_profile", url).href, {
      headers, data: { request: { expected_revision: 0, profile: {
        name: "Local app-server", provider: "codex", mode: "attached", is_default: true,
        endpoint: `ws://127.0.0.1:${address.port}`,
      } } },
    });
    expect(saved.ok()).toBe(true);
    await openSession(page, viewer.url);
    const composer = page.getByRole("form", { name: "Send a message to this session" });
    await expect(composer.getByText("History", { exact: true })).toBeVisible();
    await expect(composer.getByRole("textbox", { name: "Message this session" })).toBeEnabled();
    await expect(composer.getByRole("combobox", { name: "Codex connection" })).toHaveCount(0);
    await expect(composer.getByRole("button", { name: "Stop" })).toHaveCount(0);
    await expect(composer).not.toContainText(/RPC|Codex Desktop/);
    await page.screenshot({ path: info.outputPath("codex-history.png"), animations: "disabled" });
    const inventory = await page.request.post(new URL("/api/v1/list_rpc_runtimes", url).href, { headers, data: {} });
    expect(await inventory.json()).toMatchObject({ runtimes: [] });
    expect(connections).toBe(0);
  } finally {
    endpoint.close();
  }
});

test("reads a clipped transcript and retries an interrupted detail request", async ({ page, viewer }) => {
  const errors: Error[] = [];
  page.on("pageerror", error => errors.push(error));
  let detailRequests = 0;
  await page.route("**/api/v1/load_session_details", async route => {
    detailRequests++;
    if (detailRequests === 1) await route.fulfill({ status: 503, body: "Unavailable" });
    else await route.continue();
  });

  await openSession(page, viewer.url);
  const read = page.getByRole("button", { name: "Read full prompt" });
  await expect(read).toBeVisible();
  expect(detailRequests).toBe(0);

  // The timeline may still be at the live end when the disclosure receives focus.
  await read.evaluate(button => button.focus({ preventScroll: true }));
  await page.keyboard.press("Enter");
  const retry = page.getByRole("button", { name: "Retry full message" });
  await expect(retry).toBeFocused();
  await expect(retry).toBeInViewport();
  await page.keyboard.press("Enter");
  await expect(page.getByText(promptEnd, { exact: false })).toBeVisible();
  const collapse = page.getByRole("button", { name: "Show less" });
  await expect(collapse).toBeFocused();
  await collapse.click();
  await expect(page.getByText(promptEnd, { exact: false })).toHaveCount(0);

  await page.getByRole("button", { name: "Read full reply" }).click();
  await expect(page.getByText(replyEnd, { exact: false })).toBeVisible();
  expect(detailRequests).toBe(3);
  expect(await page.evaluate(() => document.documentElement.scrollWidth)).toBeLessThanOrEqual(page.viewportSize()!.width);
  expect(errors).toEqual([]);
});

test("keeps the reading position when a new turn arrives", async ({ page, viewer }) => {
  await openSession(page, viewer.url);
  await page.getByRole("button", { name: "Read full prompt" }).click();
  await expect(page.getByText(promptEnd, { exact: false })).toBeVisible();
  await page.getByRole("button", { name: "Jump to prompt" }).click();
  await page.getByRole("region", { name: "Prompts in this session" }).getByRole("button", { name: /Review empty inputs/ }).click();
  const prompt = page.locator("[data-reading-prompt]").first();
  await expect(prompt).toBeInViewport();
  const top = await prompt.evaluate(el => el.getBoundingClientRect().top);

  const reply = "The new parser report is ready.";
  await viewer.appendTurn("Run the parser again.", reply);
  const incoming = page.getByLabel("Session event timeline").getByText(reply, { exact: true });
  await expect(incoming).toBeAttached({ timeout: 15_000 });
  await expect(incoming).not.toBeInViewport();
  expect(Math.abs(await prompt.evaluate(el => el.getBoundingClientRect().top) - top)).toBeLessThanOrEqual(2);
  await page.getByRole("button", { name: /Jump to latest/ }).click();
  await expect(incoming).toBeInViewport();
});

test("automatically pages in both directions and keeps the reading line across recovery", async ({ page, viewer }) => {
  for (let i = 1; i <= 12; i++) await viewer.appendTurn(`Earlier-history prompt ${i}.`, `Earlier-history reply ${i}.`);
  await openSession(page, viewer.url);
  const timeline = page.getByRole("region", { name: "Conversation history" });
  const prompts = timeline.locator("[data-reading-prompt]");
  const prompt = (i: number) => timeline.getByText(`Earlier-history prompt ${i}.`, { exact: true });
  await expect(prompts).toHaveCount(3);
  await timeline.hover();
  await page.mouse.wheel(0, -100_000);
  await expect(prompts).toHaveCount(6);
  await expect(prompt(7)).toBeAttached();
  await page.mouse.wheel(0, -100_000);
  await expect(prompt(4)).toBeAttached();
  await expect(prompts).toHaveCount(6);
  await expect(prompt(12)).not.toBeAttached();
  await expect(prompt(7)).toBeInViewport();
  const top = await prompt(7).evaluate(el => el.getBoundingClientRect().top);
  const backfilled = page.waitForResponse(response => response.url().endsWith("/api/v1/open_session")
    && response.request().postDataJSON().request.history_cursor);
  await viewer.restart();
  await backfilled;
  await expect(prompts).toHaveCount(6);
  await expect.poll(async () => Math.abs(await prompt(7).evaluate(el => el.getBoundingClientRect().top) - top)).toBeLessThanOrEqual(2);

  await viewer.appendTurn("New output during history reading.", "Stay at the earlier reading position.");
  const incoming = timeline.getByText("Stay at the earlier reading position.", { exact: true });
  await expect(timeline.getByRole("button", { name: "Load newer events" })).toBeAttached({ timeout: 15_000 });
  await expect(incoming).not.toBeAttached();
  await expect(prompts).toHaveCount(6);
  await timeline.hover();
  await page.mouse.wheel(0, 100_000);
  await expect(prompt(12)).toBeAttached();
  await expect(prompt(4)).not.toBeAttached();
  await page.getByRole("button", { name: /Jump to latest/ }).click();
  await expect(incoming).toBeInViewport();
  await expect(timeline.getByRole("button", { name: "Load newer events" })).not.toBeAttached();
});

test("reverses scrolling and jumps to a live reply without reopening the session", async ({ page, viewer }) => {
  for (let i = 1; i <= 12; i++) await viewer.appendTurn(`Window prompt ${i}.`, `Window reply ${i}.`);
  await openSession(page, viewer.url);
  const history = page.getByRole("region", { name: "Conversation history" });
  const prompt = (i: number) => history.getByText(`Window prompt ${i}.`, { exact: true });
  await expect(prompt(12)).toBeAttached();
  await history.hover();
  await page.mouse.wheel(0, -100_000);
  await expect(prompt(7)).toBeAttached();
  await page.mouse.wheel(0, -100_000);
  await expect(prompt(4)).toBeAttached();
  await expect(prompt(12)).not.toBeAttached();
  let opens = 0;
  page.on("request", request => {
    if (request.url().endsWith("/api/v1/open_session")) opens++;
  });
  await page.mouse.wheel(0, 100_000);
  await expect(prompt(12)).toBeAttached();
  await page.mouse.wheel(0, -100_000);
  await expect(prompt(4)).toBeAttached();
  const reply = "Live reply while reading history.";
  await viewer.appendTurn("Continue.", reply);
  const jump = page.locator(".conversation__jump");
  await expect(jump).toHaveText(/New activity/, { timeout: 15_000 });
  await expect(history.getByText(reply, { exact: true })).not.toBeAttached();
  await expect(prompt(4)).toBeAttached();
  await jump.click();
  await expect(history.getByText(reply, { exact: true })).toBeInViewport();
  expect(opens).toBe(0);
});

test("releases image bytes when a turn leaves the window and reloads it on return", async ({ page, viewer }) => {
  const image = await makePng(page);
  await viewer.appendTurn("Check the attachment", "Attachment received", [image]);
  for (let i = 1; i <= 9; i++) await viewer.appendTurn(`Follow-up ${i}`, `Answer ${i}`);
  await openSession(page, viewer.url);
  const history = page.getByRole("region", { name: "Conversation history" });
  const earlier = history.getByRole("button", { name: "Load earlier turns", exact: true });
  const newer = history.getByRole("button", { name: "Load newer events", exact: true });
  for (let i = 0; i < 3; i++) await earlier.click();
  const attachment = history.locator(".message-image");
  await attachment.scrollIntoViewIfNeeded();
  const thumbnail = attachment.getByRole("img");
  await expect(thumbnail).toBeVisible();
  const old = await thumbnail.evaluate((img: HTMLImageElement) => img.src);
  expect(old).toMatch(/^blob:/);
  const available = () => page.evaluate(async url => {
    try { return (await fetch(url)).ok; } catch { return false; }
  }, old);
  expect(await available()).toBe(true);
  await newer.click();
  await expect(attachment).not.toBeAttached();
  await expect.poll(available).toBe(false);
  await earlier.click();
  await attachment.scrollIntoViewIfNeeded();
  await expect(thumbnail).toBeVisible();
  expect(await thumbnail.evaluate((img: HTMLImageElement) => img.src)).not.toBe(old);
  await thumbnail.click();
  await expect(page.getByRole("dialog").getByRole("img")).toHaveJSProperty("naturalWidth", 8);
  await page.getByRole("button", { name: "Close image preview" }).click();
});

test("rolls a live burst of work without losing the preceding prompt", async ({ page, viewer }) => {
  test.slow();
  await openSession(page, viewer.url);
  const history = page.getByRole("region", { name: "Conversation history" });
  const first = history.getByRole("button", { name: "Read full prompt" });
  const earlier = history.getByRole("button", { name: "Load earlier turns", exact: true });
  const newer = history.getByRole("button", { name: "Load newer events", exact: true });
  await expect(first).toBeAttached();
  await expect(earlier).not.toBeAttached();
  for (let i = 1; i <= 3; i++) await viewer.appendWork(`Background execution ${i}`, 2048);
  await expect(earlier).toBeEnabled({ timeout: 30_000 });
  await expect(first).not.toBeAttached();
  await earlier.click();
  await expect(first).toBeAttached();
  await expect(earlier).not.toBeAttached();
  await newer.click();
  await expect(first).not.toBeAttached();
  await expect(newer).not.toBeAttached();
  // Loading the next page preserves the reading line. Scroll to the
  // physical end to resume live follow before the next execution starts.
  await history.hover();
  await page.mouse.wheel(0, 100_000);
  await expect(page.getByRole("button", { name: /Jump to latest/ })).not.toBeAttached();
  await viewer.appendTurn("Show the report", "The report is ready");
  await expect(history.getByText("The report is ready", { exact: true })).toBeAttached({ timeout: 15_000 });
});

test("scrolls through complete work-only pages in either direction", async ({ page, viewer }) => {
  test.slow();
  for (let i = 1; i <= 3; i++) await viewer.appendWork(`Background execution ${i}`, 2048);
  await viewer.appendTurn("Most recent prompt", "Most recent answer");
  await openSession(page, viewer.url);
  const history = page.getByRole("region", { name: "Conversation history" });
  const timeline = history.locator(".timeline");
  const recent = history.getByText("Most recent prompt", { exact: true });
  const earlier = history.getByRole("button", { name: "Load earlier turns", exact: true });
  const newer = history.getByRole("button", { name: "Load newer events", exact: true });
  const slots = () => timeline.locator("[data-reading-slot]").evaluateAll(rows => rows.map(row => row.getAttribute("data-reading-slot")));
  const pageBy = async (distance: number) => {
    const cursor = await timeline.getAttribute("data-reading-window");
    const before = await slots();
    await history.hover();
    await page.mouse.wheel(0, distance);
    await expect.poll(() => timeline.getAttribute("data-reading-window"), { timeout: 15_000 }).not.toBe(cursor);
    expect((await slots()).some(slot => before.includes(slot))).toBe(true);
  };
  await expect(recent).toBeAttached({ timeout: 15_000 });
  await expect(earlier).toBeAttached();
  // The newest window already contains two pages, one full execution
  // of work followed by the short prompt. The first move evicts the prompt.
  const latestSlots = await slots();
  await pageBy(-100_000);
  await expect(history.locator("[data-reading-prompt]")).toHaveCount(0);
  const workSlots = await slots();
  await pageBy(-100_000);
  await expect(history.locator("[data-reading-prompt]")).toHaveCount(0);
  await expect(earlier).toBeEnabled();
  await expect(newer).toBeEnabled();
  await pageBy(-100_000);
  await expect(earlier).not.toBeAttached();
  await expect(history.getByRole("button", { name: "Read full prompt" })).toBeAttached();
  await pageBy(100_000);
  await expect(history.locator("[data-reading-prompt]")).toHaveCount(0);
  await pageBy(100_000);
  expect(await slots()).toEqual(workSlots);
  await pageBy(100_000);
  expect(await slots()).toEqual(latestSlots);
  await expect(recent).toBeAttached();
  await expect(newer).not.toBeAttached();
});

test("pages across work-only executions and restores the same recent work when scrolling back", async ({ page, viewer }) => {
  for (let i = 1; i <= 8; i++) {
    await viewer.appendTurn(`History prompt ${i}.`, `History reply ${i}.`);
    for (let work = 0; work < 4; work++) await viewer.appendWork(`Continuing work ${i}.${work}.`);
  }
  await openSession(page, viewer.url);
  const prompts = page.locator("[data-reading-prompt]");
  await expect(prompts).toHaveCount(3);
  const recent = await prompts.evaluateAll(rows => rows.map(row => row.getAttribute("data-scroll-key")));
  const completedWork = await page.getByRole("button", { name: /^Worked for / }).evaluateAll(buttons => buttons.map(button => ({
    key: button.closest("[data-scroll-key]")!.getAttribute("data-scroll-key"), label: button.getAttribute("aria-label")!,
  })));
  expect(completedWork.length).toBeGreaterThan(0);
  let appended = false;
  await page.route("**/api/v1/open_session", async route => {
    if (!appended && route.request().postDataJSON().request.history_cursor) {
      appended = true;
      await viewer.appendWork("Live output arriving during history backfill.");
    }
    await route.continue();
  });
  const load = page.getByRole("button", { name: "Load earlier turns", exact: true });
  await load.click();
  await expect(prompts).toHaveCount(6);
  expect(await prompts.evaluateAll(rows => rows.slice(-3).map(row => row.getAttribute("data-scroll-key")))).toEqual(recent);
  await load.click();
  await expect(load).toHaveCount(0);
  await expect(prompts).toHaveCount(6);
  await expect(page.getByRole("button", { name: "Read full prompt" })).toBeAttached();
  await page.getByRole("button", { name: "Load newer events" }).click();
  await expect(load).toBeAttached();
  await expect(prompts).toHaveCount(6);
  expect(await prompts.evaluateAll(rows => rows.slice(-3).map(row => row.getAttribute("data-scroll-key")))).toEqual(recent);
  for (const work of completedWork) {
    await expect(page.locator(`[data-scroll-key=${JSON.stringify(work.key)}]`)
      .getByRole("button", { name: work.label, exact: true })).toHaveCount(1);
  }
});

test("a tab can inspect evicted history while a second tab follows a rolling tail", async ({ page, context, viewer }) => {
  test.slow();
  const add = (i: number) => viewer.appendTurn(`Pinned prompt ${i}.`, `Pinned answer ${i}.`);
  for (let i = 1; i <= 18; ++i) await add(i);
  const live = await context.newPage();
  await openSession(live, viewer.url);
  const latest = live.getByRole("region", { name: "Conversation history" });
  await expect(latest.getByText("Pinned answer 18.", { exact: true })).toBeAttached();
  await openSession(page, viewer.url);
  const timeline = page.getByRole("region", { name: "Conversation history" });
  const prompts = timeline.locator("[data-reading-prompt]");
  const earlier = timeline.getByRole("button", { name: "Load earlier turns" });
  const newer = timeline.getByRole("button", { name: "Load newer events" });
  const slots = () => prompts.evaluateAll(rows => rows.map(row => row.getAttribute("data-reading-slot")));
  await expect(prompts).toHaveCount(3);
  const seen = new Set(await slots());
  for (let i = 0; i < 6; ++i) {
    const first = (await slots())[0];
    await earlier.click();
    await expect.poll(async () => (await slots())[0]).not.toBe(first);
    const current = await slots();
    expect(current.length).toBeLessThanOrEqual(6);
    expect(current).toContain(first);
    for (const slot of current) seen.add(slot);
  }
  expect(seen.size).toBe(19);
  await expect(earlier).not.toBeAttached();
  const oldest = await slots();
  for (let i = 19; i <= 24; ++i) await add(i);
  await expect(latest.getByText("Pinned answer 24.", { exact: true })).toBeInViewport({ timeout: 15_000 });
  await expect(latest.getByText("Pinned answer 18.", { exact: true })).not.toBeAttached();
  expect(await latest.locator("[data-reading-prompt]").count()).toBeLessThanOrEqual(6);
  expect(await slots()).toEqual(oldest);
  const inspect = timeline.getByRole("button", { name: "Read full prompt" });
  await inspect.click();
  await expect(timeline.getByText(promptEnd, { exact: false })).toBeVisible();
  await newer.click();
  await expect(inspect).not.toBeAttached();
  await earlier.click();
  await expect(inspect).toBeAttached();
  expect(await slots()).toEqual(oldest);
  await inspect.click();
  await expect(timeline.getByText(promptEnd, { exact: false })).toBeVisible();
  await page.getByRole("button", { name: /Jump to latest/ }).click();
  await expect(timeline.getByText("Pinned answer 24.", { exact: true })).toBeInViewport();
  await expect(newer).not.toBeAttached();
});
