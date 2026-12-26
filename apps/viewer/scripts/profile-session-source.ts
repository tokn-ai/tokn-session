import { copyFile, lstat, mkdir, mkdtemp, open, readdir, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { basename, dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { parseArgs } from "node:util";

const viewer = dirname(dirname(fileURLToPath(import.meta.url)));
const destinations = {
  codex: ".codex/sessions/2000/01/01",
  pi: ".pi/agent/sessions/profile",
  dsh: ".dsh/sessions/profile",
  qoder: ".qoder/projects/profile",
  grok: ".grok/sessions",
  workbuddy: ".workbuddy-ai/projects/profile",
  opencode: ".local/share/opencode/opencode.db",
  zcode: ".zcode/cli/db/db.sqlite",
} as const;
type Source = keyof typeof destinations;

function integer(text: string, min: number, max: number) {
  if (!/^\d+$/.test(text)) throw new Error();
  const value = Number(text);
  if (!Number.isSafeInteger(value) || value < min || value > max) throw new Error();
  return value;
}

export async function profileOptions(args: string[]) {
  const { values } = parseArgs({ args, options: {
    source: { type: "string" }, file: { type: "string" }, native: { type: "boolean" },
    row: { type: "string" }, pages: { type: "string" }, runs: { type: "string" },
    "replay-lines": { type: "string" },
  } });
  if (values.source === "" || values.file === "" || !!values.source !== !!values.file) throw new Error();
  const source = (values.source ?? "codex") as Source;
  if (!Object.hasOwn(destinations, source)) throw new Error();
  let file = values.file;
  if (!file) {
    const root = join(viewer, "fixtures/session-reader/sessions");
    const fixture = (await readdir(root, { recursive: true })).find((name) => name.endsWith(".jsonl"));
    if (!fixture) throw new Error();
    file = join(root, fixture);
  }
  const database = source === "opencode" || source === "zcode";
  if (source === "grok" && basename(file) !== "updates.jsonl") throw new Error();
  const replay = integer(values["replay-lines"] ?? (values.file ? "0" : "2"), 0, 1_000_000);
  if (replay && (database || !file.endsWith(".jsonl"))) throw new Error();
  return {
    source, file, database, replay,
    row: integer(values.row ?? "0", 0, 1_000),
    pages: integer(values.pages ?? "2", 0, 1_000),
    runs: integer(values.runs ?? "1", 1, 100),
    native: values.native ?? false,
  };
}

export type Settings = Awaited<ReturnType<typeof profileOptions>>;

async function version(path: string) {
  try {
    const info = await lstat(path, { bigint: true });
    if (!info.isFile()) throw new Error();
    return [info.dev, info.ino, info.size, info.mtimeNs, info.ctimeNs].join("-");
  } catch (error) {
    if ((error as NodeJS.ErrnoException).code === "ENOENT") return null;
    throw error;
  }
}

async function copySource(home: string, settings: Settings) {
  const { source, database } = settings;
  const file = resolve(settings.file);
  // Grok discovery verifies both directory names and the paired summary.
  // Preserve these names from the selected path, never from file contents.
  const parent = dirname(file);
  const layout = source === "grok" ? [basename(dirname(parent)), basename(parent)] : [];
  if (layout.some((segment) => !segment || segment === "." || segment === "..")) throw new Error();
  const target = join(home, destinations[source], ...layout, database ? "" : basename(file));
  await mkdir(dirname(target), { recursive: true });
  const files = [{ from: file, to: target, optional: false }];
  if (database) files.push({ from: file + "-wal", to: target + "-wal", optional: true });
  if (source === "grok") {
    files.push({ from: join(parent, "summary.json"), to: join(dirname(target), "summary.json"), optional: false });
  }
  const versions = await Promise.all(files.map(({ from }) => version(from)));
  for (const [index, { from, to, optional }] of files.entries()) {
    if (versions[index]) await copyFile(from, to);
    else if (!optional) throw new Error();
  }
  for (const [index, { from }] of files.entries()) {
    if (await version(from) !== versions[index]) throw new Error();
  }
  return target;
}

// Read only a bounded tail. Preserve the header and refuse partial records.
async function splitTail(copy: string, lines: number) {
  const file = await open(copy, "r+");
  try {
    const { size } = await file.stat();
    const bytes = Buffer.alloc(Math.min(size, 16 * 1024 * 1024));
    const offset = size - bytes.length;
    const { bytesRead } = await file.read(bytes, 0, bytes.length, offset);
    if (bytesRead !== bytes.length || bytes.at(-1) !== 10) throw new Error();
    let end = bytes.length - 1;
    for (let i = 0; i < lines; ++i) {
      if (end <= 0) throw new Error();
      end = bytes.lastIndexOf(10, end - 1);
    }
    if (end < 0) throw new Error();
    await file.truncate(offset + end + 1);
    return bytes.subarray(end + 1);
  } finally {
    await file.close();
  }
}

export interface ProfileSource {
  home: string;
  copy: string;
  source_bytes: number;
  tail?: Buffer;
}

export async function withProfileSource(settings: Settings, visit: (source: ProfileSource) => Promise<void>) {
  const home = await mkdtemp(join(tmpdir(), "tokn-session-profile-"));
  try {
    const copy = await copySource(home, settings);
    const source_bytes = (await lstat(copy)).size;
    const tail = settings.replay ? await splitTail(copy, settings.replay) : undefined;
    await visit({ home, copy, source_bytes, tail });
  } finally {
    await rm(home, { recursive: true, force: true, maxRetries: 3 });
  }
}
