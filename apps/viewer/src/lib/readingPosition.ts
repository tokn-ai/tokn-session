import { viewerStorageScope } from "./transport";
import type { SessionView, TimelineItem } from "./types";
import type { OpenSessionRequest } from "./types";
export type WindowRequest = Pick<OpenSessionRequest, "session_key" | "history_cursor">;

export interface ReadingAnchor {
  slot_key: string;
  type: string;
  timestamp: string | null;
  top: number;
}

export interface ReadingPosition {
  anchors: ReadingAnchor[];
  last_event: string;
  at_end: boolean;
  window_cursor?: string;
}

const STORAGE_KEY = "tokn.viewer.reading-positions.v1";
const MAX_POSITIONS = 200;
const pendingPositions = new Map<string, ReadingPosition>();
let flushTimer: number | undefined;

function positionKey(session_key: string) {
  return JSON.stringify([viewerStorageScope(), session_key]);
}

function positions(): Record<string, ReadingPosition> {
  try {
    const value: unknown = JSON.parse(localStorage.getItem(STORAGE_KEY) ?? "{}");
    return value && typeof value === "object" && !Array.isArray(value)
      ? value as Record<string, ReadingPosition> : {};
  }
  catch { return {}; }
}

export function readReadingPosition(session_key: string): ReadingPosition | null {
  try {
    const key = positionKey(session_key);
    const value = pendingPositions.get(key) ?? positions()[key];
    if (!value || typeof value.last_event !== "string" || typeof value.at_end !== "boolean"
      || (value.window_cursor !== undefined && (typeof value.window_cursor !== "string"
        || !/^at\.history\.v1\.(?:[0-9a-f]{2}){1,128}\.[0-9a-f]{1,16}$/.test(value.window_cursor)))
      || !Array.isArray(value.anchors) || !value.anchors.length
      || !value.anchors.every((anchor) => typeof anchor.slot_key === "string"
        && typeof anchor.type === "string" && (anchor.timestamp === null || typeof anchor.timestamp === "string")
        && Number.isFinite(anchor.top))) return null;
    return value;
  } catch { return null; }
}

export function saveReadingPosition(session_key: string, position: ReadingPosition) {
  // Capture the machine now. A switch can retire its transport before cleanup.
  const key = positionKey(session_key);
  pendingPositions.delete(key);
  pendingPositions.set(key, position);
  flushTimer ??= window.setTimeout(flushReadingPositions, 200);
}

export function flushReadingPositions() {
  window.clearTimeout(flushTimer);
  flushTimer = undefined;
  if (!pendingPositions.size) return;
  try {
    const all = positions();
    let changed = false;
    for (const [key, position] of pendingPositions) {
      if (JSON.stringify(all[key]) === JSON.stringify(position)) continue;
      delete all[key];
      all[key] = position;
      changed = true;
    }
    if (changed) localStorage.setItem(STORAGE_KEY, JSON.stringify(Object.fromEntries(Object.entries(all).slice(-MAX_POSITIONS))));
  } catch { /* Reading remains usable with disabled or full storage. */ }
  pendingPositions.clear();
}

export function readingEventKey(event: TimelineItem): string {
  return JSON.stringify([event.slot_key ?? event.event_key, event.type, event.timestamp]);
}

export function matchesReadingAnchor(event: TimelineItem, anchor: ReadingAnchor): boolean {
  return (event.slot_key ?? event.event_key) === anchor.slot_key
    && event.type === anchor.type && event.timestamp === anchor.timestamp;
}

/** Recover retained history before publishing a replacement page to the UI. */
export async function loadReadingWindow<T extends SessionView>(
  session_key: string,
  position: Pick<ReadingPosition, "anchors"> | null,
  load: (request: WindowRequest) => Promise<T>,
  is_current: () => boolean,
  initial_page?: T,
): Promise<T> {
  let page = initial_page ?? await load({ session_key });
  let fallback = page;
  const cursors = new Set<string>();
  while (position && is_current() && page.previous_cursor
    && !page.timeline.some((event) => matchesReadingAnchor(event, position.anchors[0]))) {
    const cursor = page.previous_cursor;
    if (cursors.has(cursor)) break;
    cursors.add(cursor);
    page = await load({ session_key, history_cursor: cursor });
    if (position.anchors.some((anchor) => page.timeline.some((event) => matchesReadingAnchor(event, anchor)))) {
      fallback = page;
    }
  }
  if (position && !page.timeline.some((event) => matchesReadingAnchor(event, position.anchors[0]))) {
    // A rollback, changed projection, or removed row can invalidate a bookmark.
    // Never publish the whole backfilled history merely because the search
    // exhausted it: that turns a missing anchor into a jump to session start.
    return fallback;
  }
  return page;
}
