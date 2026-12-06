import { expect, type Page } from "@playwright/test";
import { promptEnd, replyEnd, test, title } from "./sessionFixture";

async function openSession(page: Page, url: string) {
  await page.goto(url, { waitUntil: "domcontentloaded" });
  await page.getByRole("main", { name: "Session workspace" }).getByRole("button", { name: new RegExp(title) }).click();
}

test("reads a clipped transcript and retries an interrupted detail request", async ({ page, viewer }) => {
  const errors: Error[] = [];
  page.on("pageerror", error => errors.push(error));
  let detailRequests = 0;
  await page.route("**/api/v1/load_event_detail", async route => {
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

test("retains earlier turns across host recovery and new output", async ({ page, viewer }) => {
  for (let i = 1; i <= 12; i++) await viewer.appendTurn(`Earlier-history prompt ${i}.`, `Earlier-history reply ${i}.`);
  await openSession(page, viewer.url);
  const timeline = page.getByRole("region", { name: "Conversation history" });
  const load = page.getByRole("button", { name: "Load earlier turns", exact: true });
  await timeline.hover();
  await page.mouse.wheel(0, -100_000);
  await expect(load).toBeInViewport();

  const count = await page.locator("[data-reading-prompt]").count();
  await load.click();
  await expect(page.locator("[data-reading-prompt]")).toHaveCount(count + 3);
  const earlier = await page.locator("[data-reading-prompt]").evaluateAll(rows => rows.map(row => row.getAttribute("data-scroll-key")));
  const backfilled = page.waitForResponse(response => response.url().endsWith("/api/v1/open_session")
    && response.request().postDataJSON().request.history_cursor);
  await viewer.restart();
  await backfilled;
  await expect(page.locator("[data-reading-prompt]")).toHaveCount(count + 3);

  await viewer.appendTurn("New output during history reading.", "Stay at the earlier reading position.");
  await expect(timeline.getByText("Stay at the earlier reading position.", { exact: true })).toBeAttached({ timeout: 15_000 });
  await expect(page.locator("[data-reading-prompt]")).toHaveCount(count + 4);
  expect(await page.locator("[data-reading-prompt]").evaluateAll(rows => rows.slice(0, -1).map(row => row.getAttribute("data-scroll-key")))).toEqual(earlier);
});

test("loads earlier prompts across work-only executions without dropping recent history", async ({ page, viewer }) => {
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
  await expect(prompts).toHaveCount(9);
  expect(await prompts.evaluateAll(rows => rows.slice(-3).map(row => row.getAttribute("data-scroll-key")))).toEqual(recent);
  await expect(load).toHaveCount(0);
  for (const work of completedWork) {
    await expect(page.locator(`[data-scroll-key=${JSON.stringify(work.key)}]`)
      .getByRole("button", { name: work.label, exact: true })).toHaveCount(1);
  }
});
