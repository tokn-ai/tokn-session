import { List, Map as ImmutableMap } from "immutable";
import type { EventSummary, SessionUpdate, SessionUpdateItem } from "./types";

function equal(left: unknown, right: unknown): boolean {
  if (left === right) return true;
  if (!left || !right || typeof left !== "object" || typeof right !== "object") return false;
  if (Array.isArray(left)) {
    if (!Array.isArray(right) || left.length !== right.length) return false;
    for (let i = 0; i < left.length; ++i) if (!equal(left[i], right[i])) return false;
    return true;
  }
  if (Array.isArray(right)) return false;
  const keys = Object.keys(left);
  if (keys.length !== Object.keys(right).length) return false;
  for (const key of keys) {
    if (!Object.prototype.hasOwnProperty.call(right, key)
      || !equal((left as Record<string, unknown>)[key], (right as Record<string, unknown>)[key])) return false;
  }
  return true;
}

function weight(value: unknown): number {
  if (typeof value === "string") return value.length * 2;
  if (Array.isArray(value)) return value.reduce((size, item) => size + weight(item), 24);
  if (value && typeof value === "object") return Object.values(value).reduce<number>((size, item) => size + weight(item), 32);
  return 8;
}

interface SessionOrder {
  ids: List<string>;
  positions: ImmutableMap<string, number>;
  bytes: number;
}

// Orders are part of the same revision as the items. Updating a suffix shares
// the prefix, including its lookup index, with any previously displayed page.
function applyOrder(update: SessionUpdate, name: "item_order" | "semantic_order" | "event_order",
  previous: SessionOrder | undefined, items: SessionItems): SessionOrder | null {
  const complete = update[name];
  if (update.snapshot ? !Array.isArray(complete) || update.order_edits != null : complete != null || !previous) return null;
  if (complete) {
    // A matching order already has a unique position for every ID. The item
    // pass below checks every deletion or change of payload kind against it.
    if (previous && complete.length === previous.ids.size && previous.ids.every((id, i) => id === complete[i])) return previous;
    previous = undefined;
  }
  const edit = complete ? { start: 0, delete_count: 0, insert: complete } : update.order_edits?.[name];
  if (edit == null) return previous ?? null;
  const { start, delete_count, insert } = edit;
  const old = previous?.ids ?? List<string>();
  if (!Number.isSafeInteger(start) || start < 0 || start > old.size
    || !Number.isSafeInteger(delete_count) || delete_count < 0 || delete_count > old.size - start
    || !Array.isArray(insert)) return null;
  const positions = (previous?.positions ?? ImmutableMap<string, number>()).asMutable();
  const end = start + delete_count;
  let bytes = previous?.bytes ?? 0;
  for (let i = start; i < end; ++i) {
    const id = old.get(i)!;
    positions.delete(id);
    bytes -= id.length * 2 + 32;
  }
  const field = name === "event_order" ? "event" : "summary";
  for (let i = 0; i < insert.length; ++i) {
    const id = insert[i];
    if (!items.get(id)?.[field] || positions.has(id)) return null;
    positions.set(id, start + i);
    bytes += id.length * 2 + 32;
  }
  const ids = old.slice(0, start).concat(insert, old.slice(end));
  if (insert.length !== delete_count) {
    for (let i = start + insert.length; i < ids.size; ++i) positions.set(ids.get(i)!, i);
  }
  return { ids, positions: positions.asImmutable(), bytes };
}

function validItem(item: SessionUpdateItem, level: SessionUpdate["level"]): boolean {
  const id = item?.item_id;
  if (!id || typeof id !== "string") return false;
  if (item.event_key != null && (!item.event_key || typeof item.event_key !== "string"
    || (item.summary && item.event_key !== id))) return false;
  const fields = [item.summary, item.event, item.detail, item.notification].filter((field) => field != null);
  if (fields.length !== 1) return false;
  if ((item.event || item.detail) && (item.level !== "all" || level !== "all")) return false;
  switch (item.kind) {
    case "detail":
      return !!item.detail && !!item.event_key && item.event_key === item.detail.event_key && id === "detail:" + item.event_key;
    case "event":
      return !!item.event && !!item.event_key && item.event_key === item.event.event_key && id === "event:" + item.event_key;
    case "notification":
      if (item.notification) return id.startsWith("notification:");
      return item.summary?.event_key === id;
    case "user_message":
    case "assistant_message":
    case "work_summary":
    case "tool_summary":
      return item.summary?.event_key === id;
    default:
      return false;
  }
}

export type SessionItems = ImmutableMap<string, SessionUpdateItem>;

export interface SessionProjection {
  items: SessionItems;
  order: SessionOrder;
  semantic_order: SessionOrder;
  event_order: SessionOrder;
  bytes: number;
}

interface Previous extends SessionProjection {
  page: { events: EventSummary[] };
}

function resourceKey(id: string, item?: SessionUpdateItem) {
  return !item || item.kind === "event" ? null : item.event_key ?? id;
}

export function changedResources(before: SessionItems, after: SessionItems): Set<string> {
  const changed = new Set<string>();
  for (const [id, item] of after) {
    const key = resourceKey(id, item);
    if (key && !equal(before.get(id), item)) changed.add(key);
  }
  for (const [id, item] of before) {
    const key = resourceKey(id, item);
    if (key && !after.has(id)) changed.add(key);
  }
  return changed;
}

// A page may remain visible through several pushes, or be committed after
// another update. Build on a persistent map and publish only after validation.
export function projectSession(update: SessionUpdate, previous?: Previous) {
  if (!Array.isArray(update.items) || !Array.isArray(update.removed_items)
    || (update.snapshot && update.removed_items.length)
    || (update.groups != null && !Array.isArray(update.groups))) return null;
  const items = (previous?.items ?? ImmutableMap<string, SessionUpdateItem>()).asMutable();
  const changed = new Set<string>();
  const supplied = new Set<string>();
  const modified: string[] = [];
  let bytes = previous?.bytes ?? 0;
  let checkChildren = false;
  function remove(id: string, old: SessionUpdateItem) {
    const key = resourceKey(id, old);
    if (key) changed.add(key);
    checkChildren ||= !!old.summary;
    bytes -= weight(old);
    items.delete(id);
    modified.push(id);
  }
  for (const id of update.removed_items) {
    const old = items.get(id);
    if (!old) return null;
    supplied.add(id);
    remove(id, old);
  }

  const additions = update.groups?.length ? update.items.concat(update.groups) : update.items;
  let matched = 0;
  for (const item of additions) {
    if (!validItem(item, update.level)) return null;
    const id = item.item_id;
    if (supplied.has(id)) return null;
    supplied.add(id);
    const old = previous?.items.get(id);
    if (old) {
      ++matched;
      if (equal(old, item)) continue;
      bytes -= weight(old);
      checkChildren ||= !!old.summary && !item.summary;
      const key = resourceKey(id, old);
      if (key) changed.add(key);
    }
    const key = resourceKey(id, item);
    if (key) changed.add(key);
    items.set(id, item);
    modified.push(id);
    bytes += weight(item);
  }
  // A snapshot is authoritative even when its window shrinks or the provider
  // changes generation. Reuse only rows explicitly present in this snapshot.
  if (update.snapshot && previous && matched < previous.items.size) {
    for (const [id, item] of previous.items) if (!supplied.has(id)) remove(id, item);
  }

  const order = applyOrder(update, "item_order", previous?.order, items);
  const semantic_order = applyOrder(update, "semantic_order", previous?.semantic_order, items);
  const event_order = applyOrder(update, "event_order", previous?.event_order, items);
  if (!order || !semantic_order || !event_order) return null;
  for (const id of modified) {
    const item = items.get(id);
    if (!item?.summary && (order.positions.has(id) || semantic_order.positions.has(id))) return null;
    if (!item?.event && event_order.positions.has(id)) return null;
  }
  if (update.level === "all") {
    for (const item of checkChildren ? items.values() : additions) {
      const ids = item.summary?.child_keys;
      if (ids && (!Array.isArray(ids) || !ids.every((id) => items.get(id)?.summary))) return null;
    }
  }
  bytes += order.bytes + semantic_order.bytes + event_order.bytes;
  if (previous) bytes -= previous.order.bytes + previous.semantic_order.bytes + previous.event_order.bytes;

  const semantic = update.level === "messages" || update.level === "final";
  const display = semantic ? semantic_order : order;
  const edit = update.order_edits?.[semantic ? "semantic_order" : "item_order"];
  const unchangedOrder = display === (semantic ? previous?.semantic_order : previous?.order);
  const start = unchangedOrder ? display.ids.size : edit?.start ?? 0;
  let events = previous?.page.events ?? [];
  if (!unchangedOrder) {
    events = events.slice(0, start);
    for (let i = start; i < display.ids.size; ++i) events.push(items.get(display.ids.get(i)!)!.summary!);
  }
  for (const id of modified) {
    const i = display.positions.get(id);
    if (i === undefined || i >= start) continue;
    const summary = items.get(id)?.summary;
    if (!summary) return null;
    if (events[i] === summary) continue;
    if (events === previous?.page.events) events = events.slice();
    events[i] = summary;
  }
  return {
    projection: { items: previous && !modified.length ? previous.items : items.asImmutable(), order, semantic_order, event_order, bytes },
    events, changed,
  };
}
