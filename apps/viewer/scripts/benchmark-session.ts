// Measure decoded updates through the same replica, resource and preview paths
// as the Viewer. No transport or component rendering is involved.
import assert from "node:assert/strict";
import { performance } from "node:perf_hooks";
import { SessionSubscriptions } from "../src/lib/sessionSubscriptions";
import type { SessionUpdate, SessionUpdateItem } from "../src/lib/types";

const session = "fixture";
const hash = (revision: number) => revision.toString(16).padStart(64, "0");

function reply(index: number, revision: number): SessionUpdateItem {
  const item_id = `event.v1.${index.toString(16)}`;
  return {
    item_id, kind: "assistant_message", level: "final",
    summary: {
      event_key: item_id, type: "message", provider: "codex", timestamp: null,
      phase: "finished", role: "assistant", delivery: "final", title: "Assistant",
      summary: `Reply ${index} at ${revision}`, summary_truncated: false, is_hidden: false,
      is_bookkeeping: false, is_error: null, tool: null, usage: null, reasoning: null,
      trajectory: null, agent_activity: null, compaction: null,
    },
  };
}

function reader(size: number) {
  const cache = new SessionSubscriptions("client");
  cache.select(session);
  const request = cache.request(session, "steps");
  let previous = 0;
  let first: unknown;
  return (snapshot: boolean) => {
    const revision = previous + 1;
    const latest = reply(size - 1, revision);
    // Recreate wire objects outside the timer. A fresh snapshot cannot share
    // any decoded objects with previously committed rows.
    const items = snapshot ? Array.from({ length: size }, (_, i) => i + 1 === size ? latest : reply(i, 1)) : [latest];
    const order = snapshot ? items.map((item) => item.item_id) : null;
    const update: SessionUpdate = {
      ...request, generation: "g", snapshot, items, groups: [], removed_items: [],
      revision: String(revision), state_hash: hash(revision),
      base_revision: snapshot ? null : String(previous),
      base_state_hash: snapshot ? null : hash(previous),
      item_order: order, semantic_order: order?.slice() ?? null, event_order: snapshot ? [] : null,
      resource_delta: snapshot ? undefined : {
        base_source_revision: `g:${previous}`, invalidated_keys: [latest.item_id],
      },
      state: {
        source_revision: `g:${revision}`, total_events: size, history_source: "storage", history_status: "complete",
        previous_cursor: null, next_cursor: null, outstanding_questions: [],
      },
    };
    const start = performance.now();
    const page = cache.apply(update, snapshot);
    assert(page);
    const changed = cache.commit(session, page);
    const preview = cache.assistantPreview(session);
    const elapsed = performance.now() - start;
    first ??= page.timeline[0];
    assert.equal(page.timeline.length, size);
    assert.equal(page.timeline[0], first);
    assert.equal(page.timeline.at(-1)?.summary, latest.summary?.summary);
    assert.equal(preview, latest.summary?.summary);
    if (!snapshot) assert.deepEqual([...(changed ?? [])], [latest.item_id]);
    previous = revision;
    return elapsed;
  };
}

function median(samples: number[]) {
  return samples.sort((a, b) => a - b)[Math.floor(samples.length / 2)].toFixed(3);
}

for (const size of [1_000, 10_000]) {
  const snapshot = reader(size);
  const delta = reader(size);
  snapshot(true);
  delta(true);
  const full: number[] = [];
  const incremental: number[] = [];
  for (let i = 0; i < 11; ++i) {
    const timings = i % 2 === 0 ? [snapshot(true), delta(false)] : [delta(false), snapshot(true)].reverse();
    if (i >= 2) {
      full.push(timings[0]);
      incremental.push(timings[1]);
    }
  }
  console.log(`${size} replies, nine trials, snapshot median ${median(full)} ms, delta median ${median(incremental)} ms`);
}
