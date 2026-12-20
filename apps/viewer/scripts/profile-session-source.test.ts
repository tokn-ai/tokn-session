import { appendFile, lstat, mkdir, mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterEach, expect, it, vi } from "vitest";
import { profileOptions, withProfileSource } from "./profile-session-source";

const directories: string[] = [];
afterEach(async () => {
  await Promise.all(directories.splice(0).map((dir) => rm(dir, { recursive: true, force: true })));
});

async function fixture(text: string) {
  const dir = await mkdtemp(join(tmpdir(), "session-profile-test-"));
  directories.push(dir);
  const file = join(dir, "fixture.jsonl");
  await writeFile(file, text);
  return file;
}

it("requires an explicit file and source together and bounds work before launch", async () => {
  for (const args of [
    ["--source", "pi"], ["--file", "a"], ["--source", "constructor", "--file", "a"],
    ["--source", "dsh", "--file", "a.zst", "--replay-lines", "1"],
    ["--source", "zcode", "--file", "a.jsonl", "--replay-lines", "1"],
    ["--runs", "0"], ["--pages", "-1"], ["--row", "1.5"], ["--pages", "1001"],
  ]) await expect(profileOptions(args)).rejects.toThrow();
  const settings = await profileOptions(["--source", "codex", "--file", "rollout.jsonl", "--pages", "1000"]);
  expect(settings.pages).toBe(1_000);
});

it("replays only the private copy and removes the directory after the run", async () => {
  const text = "header\nfirst\nsecond 你好\nthird\n";
  const file = await fixture(text);
  const settings = await profileOptions(["--source", "pi", "--file", file, "--replay-lines", "2"]);
  let path = "";
  await withProfileSource(settings, async ({ home, copy, source_bytes, tail }) => {
    path = home;
    expect(source_bytes).toBe(Buffer.byteLength(text));
    expect(await readFile(copy, "utf8")).toBe("header\nfirst\n");
    expect(await readFile(file, "utf8")).toBe(text);
    expect(tail?.toString()).toBe("second 你好\nthird\n");
    await appendFile(copy, tail!);
    expect(await readFile(copy, "utf8")).toBe(text);
  });
  expect(path).not.toBe("");
  await expect(lstat(path)).rejects.toMatchObject({ code: "ENOENT" });
  expect(await readFile(file, "utf8")).toBe(text);
});

it("copies the SQLite WAL and cleans up on a failed run", async () => {
  const file = await fixture("database");
  await writeFile(file + "-wal", "uncheckpointed");
  const settings = await profileOptions(["--source", "opencode", "--file", file]);
  let path = "";
  await expect(withProfileSource(settings, async ({ home, copy, tail }) => {
    path = home;
    expect(tail).toBeUndefined();
    expect(await readFile(copy + "-wal", "utf8")).toBe("uncheckpointed");
    throw new Error("interrupted");
  })).rejects.toThrow("interrupted");
  expect(path).not.toBe("");
  await expect(lstat(path)).rejects.toMatchObject({ code: "ENOENT" });
  expect(await readFile(file + "-wal", "utf8")).toBe("uncheckpointed");
});

it("copies the Grok summary beside its log and preserves the discovered layout", async () => {
  const dir = await mkdtemp(join(tmpdir(), "session-profile-test-"));
  directories.push(dir);
  const parent = join(dir, "project", "thread");
  await mkdir(parent, { recursive: true });
  const file = join(parent, "updates.jsonl");
  const settings = await profileOptions(["--source", "grok", "--file", file]);
  await writeFile(file, "updates");
  await expect(withProfileSource(settings, vi.fn())).rejects.toThrow();
  await writeFile(join(parent, "summary.json"), "summary");
  await withProfileSource(settings, async ({ home, copy }) => {
    const target = join(home, ".grok", "sessions", "project", "thread");
    expect(copy).toBe(join(target, "updates.jsonl"));
    expect(await readFile(join(target, "summary.json"), "utf8")).toBe("summary");
  });
});

it("refuses to replay the header or an incomplete last record", async () => {
  for (const text of ["header\n", "header\npartial"]) {
    const file = await fixture(text);
    const settings = await profileOptions(["--source", "codex", "--file", file, "--replay-lines", "1"]);
    const visit = vi.fn();
    await expect(withProfileSource(settings, visit)).rejects.toThrow();
    expect(visit).not.toHaveBeenCalled();
    expect(await readFile(file, "utf8")).toBe(text);
  }
});
