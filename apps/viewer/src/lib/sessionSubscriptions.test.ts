import { groupMembers } from "./sessionReplica";
import { afterEach, describe, expect, it, vi } from "vitest";
import { SessionSubscriptions } from "./sessionSubscriptions";
import { ReadingWindows } from "./readingWindows";
import type { TimelineItem, OpenSessionRequest, SessionUpdate } from "./types";

function summary(id: string, text = id): TimelineItem {
  return { event_key: id, type: "message", provider: "codex", timestamp: null, phase: "finished", role: "assistant", title: "Assistant", summary: text, summary_truncated: false, is_hidden: false, is_bookkeeping: false, is_error: null, tool: null, usage: null, reasoning: null, trajectory: null, agent_activity: null, compaction: null };
}
function delta(base_revision: string, revision: string) {
  return { snapshot: false, base_revision, revision, state_hash: revision.padStart(64, "0"),
    base_state_hash: base_revision.padStart(64, "0"), item_order: null, semantic_order: null, event_order: null };
}
function snapshot(cache: SessionSubscriptions, key: string, ids = ["a"]): SessionUpdate {
  const request = cache.request(key);
  return { ...request, generation: "source", revision: "1", base_revision: null, base_state_hash: null, state_hash: "1".padStart(64, "0"), snapshot: true,
    items: ids.map((id) => ({ item_id: id, kind: "assistant_message", level: "final", summary: summary(id) })), groups: [], item_order: ids, semantic_order: ids, event_order: [],
    removed_items: [], state: { total_events: ids.length, history_source: "storage", history_status: "complete", previous_cursor: null, next_cursor: null, outstanding_questions: [] } };
}

describe("reading windows", () => {
  it("retains window positions across delivery changes and rejects stale drafts", () => {
    const active = new SessionSubscriptions();
    const first = snapshot(active, "one");
    first.state.scope = { history: "retained", window_cursor: "at.p2", group_keys: [] };
    expect(active.apply(first, true)).toBeTruthy();
    const second = snapshot(active, "two");
    expect(active.apply(second, true)).toBeTruthy();
    active.release("two", "all");
    expect(active.setMessageDelivery("completed")).toEqual([{ session_key: "one", subscription_id: first.subscription_id }]);
    expect(active.get("one")).toBeNull();
    expect(active.get("two")).toBeNull();
    const current = active.request("one");
    expect(current.subscription_id).not.toBe(first.subscription_id);
    expect(current.resume).toBeUndefined();
    expect(current.scope).toEqual({ ...first.state.scope, message_delivery: "completed" });
    expect(active.apply(first)).toBeNull();
    expect(active.apply({ ...first, subscription_id: current.subscription_id }, true)).toBeNull();
    expect(active.apply({ ...first, subscription_id: current.subscription_id,
      state: { ...first.state, scope: current.scope } }, true)).toBeTruthy();
    expect(active.createWindow().request("one").scope?.message_delivery).toBe("completed");
    active.setMessageDelivery("streaming");
    expect(active.request("one").scope).toEqual(first.state.scope);
  });

  function fixture() {
    const active = new SessionSubscriptions();
    const update = (request: OpenSessionRequest, position: number, source_revision = "rollout:1") => {
      const base = snapshot(new SessionSubscriptions(), "one", [`turn-${position}`]);
      return { ...base, ...request, state: { ...base.state, source_revision,
        previous_cursor: `p${position}`, next_cursor: position === 4 ? null : `next.p${position + 1}`,
        scope: { ...request.scope!, ...(position === 4 ? {} : { window_cursor: `at.p${position}` }) },
      } };
    };
    const tail = active.request("one", "messages");
    const initial = active.apply(update(tail, 4), true)!;
    active.commit("one", initial);
    const open = vi.fn(async (request: OpenSessionRequest): Promise<SessionUpdate> =>
      update(request, Number(request.history_cursor!.slice(-1)) - (request.history_cursor!.startsWith("next.") ? 0 : 1)));
    const release = vi.fn(async () => {});
    const windows = new ReadingWindows(active, open, release);
    const move = async (cursor: string) => {
      const page = await windows.move("one", "messages", cursor, !cursor.startsWith("next."), () => true);
      if (page) active.commit("one", page);
      return page;
    };
    return { active, windows, initial, open, release, tail, move, update };
  }

  it("shares prefetch with a move and reverses to the live subscription without another open", async () => {
    const { active, windows, initial, open, tail, move, update } = fixture();
    windows.prefetch("one", "messages", "p4");
    windows.prefetch("one", "messages", "next.p3");
    expect(open).toHaveBeenCalledTimes(1);
    expect(active.get("one", "messages")).toBe(initial);
    const pinned = await move("p4");
    expect(pinned?.previous_cursor).toBe("p3");
    expect(open).toHaveBeenCalledTimes(1);
    expect(windows.ids()).toEqual([tail.subscription_id]);
    const next = update(tail, 4, "rollout:2");
    next.items[0].summary = summary("turn-4", "New reply");
    const push = { ...next, revision: "2", state_hash: "2".padStart(64, "0") };
    expect(windows.push(push)).toBe("live");
    expect(windows.push(push)).toBe("handled");
    expect(windows.liveCache("one").liveAssistantPreview("one")).toBe("New reply");
    expect(active.get("one", "messages")).toBe(pinned);
    expect((await move("next.p4"))?.source_revision).toBe("rollout:2");
    expect(active.request("one", "messages").subscription_id).toBe(tail.subscription_id);
    expect(open).toHaveBeenCalledTimes(1);
  });

  it("does not skip intervening turns when the live window has advanced", async () => {
    const { windows, open, tail, move, update } = fixture();
    await move("p4");
    const next = update(tail, 4, "rollout:2");
    next.state.previous_cursor = "p7";
    expect(windows.push({ ...next, revision: "2", state_hash: "2".padStart(64, "0") })).toBe("live");
    expect((await move("next.p4"))?.previous_cursor).toBe("p4");
    expect(open).toHaveBeenCalledTimes(2);
    expect(windows.latest("one", "messages")?.previous_cursor).toBe("p7");
  });

  it("only parks acknowledged, bounded windows from the selected level", () => {
    const { windows, active, tail } = fixture();
    expect(windows.canPrepare("one", "messages")).toBe(true);
    expect(windows.canPrepare("one", "steps")).toBe(false);
    expect(windows.canPrepare("one", "all")).toBe(false);
    expect(active.canKeepWindow("one", "messages", 0)).toBe(false);
    active.suspendLive([tail.subscription_id]);
    expect(windows.canPrepare("one", "messages")).toBe(false);
  });

  it("bounds history and keeps Jump to latest available after deeper paging", async () => {
    const { windows, open, release, move, initial } = fixture();
    await move("p4");
    await move("p3");
    await move("p2");
    expect(windows.ids()).toHaveLength(2);
    expect(release).toHaveBeenCalledTimes(1);
    expect((await move("next.p2"))?.previous_cursor).toBe("p2");
    expect(windows.latest("one", "messages")).toBe(initial);
    expect(open).toHaveBeenCalledTimes(3);
    windows.clear();
    expect(windows.ids()).toEqual([]);
    expect(release).toHaveBeenCalledTimes(3);
  });

  it("drops stale or suspended previews and releases an open completed after navigation", async () => {
    const { windows, active, initial, open, release, update, move } = fixture();
    open.mockImplementationOnce(async (request) => update(request, 3, "replacement:1"));
    expect(await move("p4")).toBeNull();
    expect(active.get("one", "messages")).toBe(initial);
    expect(release).toHaveBeenCalledTimes(1);
    const pending = move("p4");
    windows.clear();
    expect(await pending).toBeNull();
    expect(release).toHaveBeenCalledTimes(2);
    expect(active.get("one", "messages")).toBe(initial);
    await move("p4");
    windows.clear(windows.ids());
    expect(windows.latest("one", "messages")).toBeNull();
    expect(release).toHaveBeenCalledTimes(3);
  });
});

describe("session display replicas", () => {
  it("evicts payloads on both moves, preserves the overlap and keeps an inbox preview from the live edge", () => {
    const cache = new SessionSubscriptions();
    const initial = snapshot(cache, "one", ["middle", "latest"]);
    cache.commit("one", cache.apply(initial, true)!);
    const detail = (event_key: string) => ({ event_key, event: { output: event_key }, native: null,
      is_hidden: false, tool_output: null });
    const shared = detail("middle");
    cache.resources.set("one", "tool", "middle", { status: "complete" }, shared);
    cache.resources.set("one", "inspect", "latest", { status: "complete" }, detail("latest"));
    const earlier = snapshot(cache, "one", ["oldest", "middle"]);
    const pinned = { history: "retained" as const, window_cursor: "at.history.v1.61.0", group_keys: [] };
    const page = cache.apply({ ...earlier, revision: "2", state: { ...earlier.state,
      scope: pinned, next_cursor: "next.history.v1.61.1" } }, true)!;
    cache.commit("one", page);
    expect(cache.resources.detail("one", "tool", "middle")).toBe(shared);
    expect(cache.resources.detail("one", "inspect", "latest")).toBeNull();
    expect(cache.request("one", "messages").scope).toEqual(pinned);
    expect(cache.assistantPreview("one")).toBe("latest");
    cache.resources.set("one", "inspect", "oldest", { status: "complete" }, detail("oldest"));
    cache.followLatest("one");
    expect(cache.request("one").scope?.window_cursor).toBeUndefined();
    cache.commit("one", cache.apply({ ...initial, revision: "3" }, true)!);
    expect(cache.resources.detail("one", "inspect", "oldest")).toBeNull();
    expect(cache.resources.detail("one", "tool", "middle")).toBe(shared);
  });

  it("applies order splices to the matching hashed revision and resumes with the result", () => {
    const cache = new SessionSubscriptions();
    const initial = snapshot(cache, "one", ["a", "b"]);
    const first = cache.apply(initial)!;
    const edit = { start: 2, delete_count: 0, insert: ["c"] };
    const append = { ...initial, ...delta("1", "2"),
      order_edits: { item_order: edit, semantic_order: edit },
      items: [{ ...initial.items[0], item_id: "c", summary: summary("c") }] };
    const next = cache.apply(append)!;
    expect(next.timeline.map((event) => event.event_key)).toEqual(["a", "b", "c"]);
    expect(next.timeline[0]).toBe(first.timeline[0]);
    expect(cache.request("one").resume?.state_hash).toBe(append.state_hash);
    const reordered = cache.apply({ ...append, ...delta("2", "3"), items: [],
      order_edits: { item_order: { start: 0, delete_count: 2, insert: ["b", "a"] } } })!;
    expect(reordered.timeline.map((event) => event.event_key)).toEqual(["b", "a", "c"]);
  });

  it("keeps independent semantic order on display-only edits", () => {
    const cache = new SessionSubscriptions();
    const initial = { ...snapshot(cache, "one", ["a", "b"]), ...cache.request("one", "messages"),
      item_order: ["b"], semantic_order: ["a", "b"] };
    cache.apply(initial);
    const next = cache.apply({ ...initial, ...delta("1", "2"), items: [],
      order_edits: { item_order: { start: 0, delete_count: 1, insert: ["a"] } } })!;
    expect(next.timeline.map((event) => event.event_key)).toEqual(["a", "b"]);
  });

  it("drops a conflicting hash on a delta, duplicate revision, or unchanged acknowledgement", () => {
    for (const mode of ["delta", "duplicate", "ack"] as const) {
      const cache = new SessionSubscriptions();
      const initial = snapshot(cache, "one");
      cache.apply(initial);
      const update = { ...initial, ...delta("1", mode === "delta" ? "2" : "1"), items: [] };
      if (mode === "duplicate") update.state_hash = "a".repeat(64);
      else update.base_state_hash = "b".repeat(64);
      if (mode === "duplicate") expect(cache.stale(update)).toBe(false);
      expect(cache.apply(update, mode === "ack")).toBeNull();
      expect(cache.request("one").resume).toBeUndefined();
    }
  });

  it.each([
    { start: -1, delete_count: 0, insert: [] },
    { start: 2, delete_count: 0, insert: [] },
    { start: 0, delete_count: 2, insert: [] },
    { start: 0.5, delete_count: 0, insert: [] },
    { start: 1, delete_count: 0, insert: ["unknown"] },
    { start: 1, delete_count: 0, insert: ["a"] },
  ])("recovers from invalid order edits without publishing a partial page", (edit) => {
    const cache = new SessionSubscriptions();
    const initial = snapshot(cache, "one");
    cache.apply(initial);
    expect(cache.apply({ ...initial, ...delta("1", "2"), items: [], order_edits: { semantic_order: edit } })).toBeNull();
    expect(cache.request("one").resume).toBeUndefined();
  });

  it.each(["0", "01", "+1", "18446744073709551616"])("rejects invalid snapshot revision %s", (revision) => {
    const cache = new SessionSubscriptions();
    const initial = snapshot(cache, "one");
    expect(cache.apply({ ...initial, revision })).toBeNull();
    expect(cache.request("one").resume).toBeUndefined();
  });

  it("rejects skipped revisions even if the base hash and revision match", () => {
    const cache = new SessionSubscriptions();
    const initial = snapshot(cache, "one");
    const page = cache.apply(initial)!;
    expect(cache.apply({ ...initial, ...delta("1", "3"), items: [] })).toBeNull();
    expect(cache.request("one").resume).toBeUndefined();
    expect(page.timeline[0].event_key).toBe("a");
  });

  it("rejects item and payload identity mismatches before publishing", () => {
    const cache = new SessionSubscriptions();
    const initial = snapshot(cache, "one");
    const page = cache.apply(initial)!;
    expect(cache.apply({ ...initial, ...delta("1", "2"),
      items: [{ ...initial.items[0], summary: summary("other") }] })).toBeNull();
    expect(page.timeline[0].event_key).toBe("a");
  });

  it("requires an unchanged acknowledgement to contain no edits", () => {
    const cache = new SessionSubscriptions();
    const initial = snapshot(cache, "one");
    cache.apply(initial);
    const malformed = { ...initial, ...delta("1", "1"), items: [],
      order_edits: { item_order: { start: 0, delete_count: 1, insert: [] } } };
    expect(cache.apply(malformed, true)).toBeNull();
    expect(cache.request("one").resume).toBeUndefined();
  });

  it("retains current model across levels and rejects older history/context", () => {
    const cache = new SessionSubscriptions();
    const model = (model_id: string) => ({ model: { model_provider: "openai", model_id, display_name: null }, source: "recorded" as const, revision: model_id });
    const initial = snapshot(cache, "one");
    initial.state = { ...initial.state, source_revision: "source:10", current_model: model("latest") };
    cache.apply(initial, true);
    expect(cache.currentModel("one")?.model?.model_id).toBe("latest");
    const final = cache.request("one", "final");
    cache.apply({ ...initial, ...final, revision: "2", state: { ...initial.state, source_revision: "source:9", current_model: model("old") } }, true);
    expect(cache.currentModel("one")?.model?.model_id).toBe("latest");
    cache.apply({ ...initial, ...final, revision: "3", state: { ...initial.state, source_revision: "source:11", current_model: undefined } }, true);
    expect(cache.currentModel("one")?.model?.model_id).toBe("latest");
    cache.apply({ ...initial, ...final, revision: "4", state: { ...initial.state, source_revision: "source:12", current_model: model("newer") } }, true);
    expect(cache.currentModel("one")?.model?.model_id).toBe("newer");
    cache.invalidate("one");
    expect(cache.currentModel("one")).toBeUndefined();
  });
  afterEach(() => vi.useRealTimers());

  it.each([false, true])("suspends running=%s ownership until an acknowledged healthy baseline", (is_running) => {
    const cache = new SessionSubscriptions();
    const initial = snapshot(cache, "one");
    initial.state = { ...initial.state, is_running, source_revision: "source:1" };
    cache.apply(initial);
    cache.suspendLive([initial.subscription_id]);
    expect(cache.get("one")).not.toBeNull();
    expect(cache.liveRunning("one")).toBeUndefined();
    cache.apply({ ...initial, revision: "2", state: { ...initial.state, is_running: !is_running, source_revision: "source:2" } });
    cache.acknowledgeRenewal([initial.subscription_id]);
    expect(cache.liveRunning("one")).toBeUndefined();
    expect(cache.needsBaseline([initial.subscription_id])).toBe(true);
    cache.apply({ ...initial, revision: "3", state: { ...initial.state, source_revision: "source:3" } }, true);
    expect(cache.liveRunning("one")).toBe(is_running);
    expect(cache.needsBaseline([initial.subscription_id])).toBe(false);
  });

  it("keeps existing request identities and requires an accepted snapshot before ownership", () => {
    const cache = new SessionSubscriptions();
    const initial = snapshot(cache, "one");
    initial.state.is_running = true;
    expect(cache.requests([initial.subscription_id])).toEqual([cache.request("one")]);
    expect(cache.liveRecoveryRequests()).toEqual([cache.request("one")]);
    expect(cache.liveRunning("one")).toBeUndefined();
    cache.apply({ ...initial, ...delta("1", "2") });
    expect(cache.liveRunning("one")).toBeUndefined();
    cache.apply(initial);
    expect(cache.liveRunning("one")).toBe(true);
  });

  it.each([false, true])("expires running=%s ownership without counting live frames as lease renewals", (is_running) => {
    vi.useFakeTimers(); vi.setSystemTime(0);
    const cache = new SessionSubscriptions();
    const initial = snapshot(cache, "one");
    initial.state = { ...initial.state, is_running, source_revision: "source:1" };
    cache.apply(initial);
    vi.setSystemTime(80_000);
    cache.apply({ ...initial, ...delta("1", "2"), state: { ...initial.state, source_revision: "source:2" } });
    expect(cache.liveRunning("one")).toBe(is_running);
    vi.setSystemTime(90_001);
    expect(cache.liveRunning("one")).toBeUndefined();
    cache.acknowledgeRenewal([initial.subscription_id]);
    expect(cache.liveRunning("one")).toBeUndefined();
    expect(cache.liveRecoveryRequests().map((request) => request.subscription_id)).toEqual([initial.subscription_id]);
    expect(cache.get("one")).not.toBeNull();
    cache.apply({ ...initial, revision: "3", state: { ...initial.state, source_revision: "source:3" } }, true);
    expect(cache.liveRunning("one")).toBe(is_running);
  });

  it("extends a healthy lease only after a verified renewal", () => {
    vi.useFakeTimers(); vi.setSystemTime(0);
    const cache = new SessionSubscriptions();
    const initial = snapshot(cache, "one"); initial.state.is_running = true;
    cache.apply(initial);
    vi.setSystemTime(80_000);
    cache.acknowledgeRenewal([initial.subscription_id]);
    vi.setSystemTime(100_000);
    expect(cache.liveRunning("one")).toBe(true);
    vi.setSystemTime(170_001);
    expect(cache.liveRunning("one")).toBeUndefined();
  });

  it("recovers an identical acknowledged snapshot but rejects older source baselines", () => {
    const cache = new SessionSubscriptions();
    const initial = snapshot(cache, "one");
    initial.state = { ...initial.state, is_running: false, source_revision: "source:10" };
    cache.apply(initial);
    cache.suspendLive();
    const older = { ...initial, state: { ...initial.state, is_running: true, source_revision: "source:9" } };
    expect(cache.acceptsSnapshot(older, "source")).toBe(false);
    expect(cache.apply(older, true)).toBeNull();
    expect(cache.liveRunning("one")).toBeUndefined();
    cache.apply(initial, true);
    expect(cache.liveRunning("one")).toBe(false);
  });

  it("does not retire the accepted source when a suspended subscription receives a late unknown generation", () => {
    const cache = new SessionSubscriptions();
    const initial = snapshot(cache, "one");
    initial.state = { ...initial.state, is_running: true, source_revision: "current:10" };
    cache.apply(initial);
    cache.suspendLive();
    cache.apply({ ...initial, generation: "late", state: { ...initial.state, is_running: false, source_revision: "unseen-old:99" } });
    expect(cache.sourceGeneration("one")).toBe("current");
    expect(cache.liveRunning("one")).toBeUndefined();
    cache.apply(initial, true);
    expect(cache.sourceGeneration("one")).toBe("current");
    expect(cache.liveRunning("one")).toBe(true);
  });

  it.each([false, true])("recovers rather than accepting an unseen queued source while current running=%s", (is_running) => {
    const cache = new SessionSubscriptions();
    const initial = snapshot(cache, "one");
    initial.state = { ...initial.state, is_running, source_revision: "current:10" };
    const previous = cache.apply(initial);
    const queued = { ...initial, generation: "queued", state: { ...initial.state, is_running: !is_running, source_revision: "unseen-old:99" } };
    expect(cache.apply(queued)).toBeNull();
    expect(cache.get("one")).toBe(previous);
    expect(cache.sourceGeneration("one")).toBe("current");
    expect(cache.liveRunning("one")).toBeUndefined();
    expect(cache.needsBaseline([initial.subscription_id])).toBe(true);
    cache.apply(initial, true);
    expect(cache.liveRunning("one")).toBe(is_running);
  });

  it.each([false, true])("relinquishes running=%s ownership on source errors across delivery levels", (is_running) => {
    const cache = new SessionSubscriptions();
    const initial = snapshot(cache, "one"); initial.state.is_running = is_running;
    cache.apply(initial);
    const final = cache.request("one", "final");
    cache.apply({ ...initial, ...final });
    cache.apply({ ...initial, revision: "2", state: { ...initial.state, error: "Source history is unavailable" } });
    expect(cache.liveRunning("one")).toBeUndefined();
    cache.acknowledgeRenewal(cache.subscriptionIds());
    expect(cache.liveRunning("one")).toBeUndefined();
    expect(cache.liveRecoveryRequests()).toHaveLength(2);
    cache.apply({ ...initial, revision: "3" }, true);
    expect(cache.liveRunning("one")).toBe(is_running);
  });

  it("does not establish an initial live baseline from an error or follow failure", () => {
    for (const failure of [{ error: "Unavailable history" }, { follow_error: "Interrupted source follow" }]) {
      const cache = new SessionSubscriptions();
      const initial = snapshot(cache, "one"); initial.state.is_running = true;
      cache.apply({ ...initial, state: { ...initial.state, ...failure } });
      expect(cache.liveRunning("one")).toBeUndefined();
      cache.apply({ ...initial, revision: "2" });
      expect(cache.liveRunning("one")).toBeUndefined();
      cache.apply({ ...initial, revision: "3" }, true);
      expect(cache.liveRunning("one")).toBe(true);
    }
  });

  it.each([false, true])("fences retired source generations across levels when current running=%s", (is_running) => {
    const cache = new SessionSubscriptions();
    const initial = snapshot(cache, "one");
    initial.state = { ...initial.state, is_running: !is_running, source_revision: "old:10" };
    cache.apply(initial);
    cache.apply({ ...initial, generation: "replacement", revision: "1", state: { ...initial.state, is_running, source_revision: "new:1" } }, true);
    const final = cache.request("one", "final");
    const delayed = { ...initial, ...final, state: { ...initial.state, source_revision: "old:99" } };
    expect(cache.stale(delayed)).toBe(true);
    expect(cache.acceptsSnapshot(delayed, "new")).toBe(false);
    expect(cache.apply(delayed)).toBeNull();
    expect(cache.sourceGeneration("one")).toBe("new");
    expect(cache.liveRunning("one")).toBe(is_running);
    cache.invalidate("one");
    expect(cache.stale(delayed)).toBe(true);
  });

  it("fences unseen late request generations across levels", () => {
    const cache = new SessionSubscriptions();
    const started = cache.sourceGeneration("one");
    const initial = snapshot(cache, "one");
    cache.apply({ ...initial, state: { ...initial.state, is_running: true, source_revision: "new:1" } });
    const final = cache.request("one", "final");
    const delayed = { ...initial, ...final, state: { ...initial.state, is_running: false, source_revision: "unseen-old:99" } };
    expect(cache.acceptsSnapshot(delayed, started)).toBe(false);
    expect(cache.acceptsSnapshot({ ...delayed, state: { ...delayed.state, source_revision: "new:1" } }, started)).toBe(true);
    expect(cache.sourceGeneration("one")).toBe("new");
    expect(cache.liveRunning("one")).toBe(true);
  });

  it("clears orphan running, pending updates, and resource payloads after a gap and invalidation", () => {
    const cache = new SessionSubscriptions();
    const initial = snapshot(cache, "one"); initial.state.is_running = true;
    cache.apply(initial);
    cache.resources.set("one", "group", "group", { status: "complete" });
    cache.apply({ ...initial, ...delta("missing", "3") });
    expect(cache.liveRunning("one")).toBeUndefined();
    expect(cache.resources.coverage("one", "group", "group").status).toBe("stale");
    cache.apply({ ...initial, ...delta("1", "2"), items: [{ ...initial.items[0], summary: summary("a", "stale pending") }] });
    cache.invalidate("one");
    expect(cache.resources.coverage("one", "group", "group").status).toBe("missing");
    const page = cache.apply({ ...initial, state: { ...initial.state, is_running: undefined } }, true)!;
    expect(page.timeline[0].summary).toBe("a");
    expect(cache.liveRunning("one")).toBeUndefined();
  });

  it("uses semantic message order to expose folded commentary at Messages level", () => {
    const cache = new SessionSubscriptions();
    const request = cache.request("one", "messages");
    const message = summary("commentary", "Intermediate progress.");
    const final = summary("final", "Final reply.");
    const page = cache.apply({ ...snapshot(cache, "one", []), ...request,
      items: [ { item_id: "commentary", kind: "assistant_message", level: "messages", summary: message },
        { item_id: "final", kind: "assistant_message", level: "final", summary: final } ],
      item_order: ["final"], semantic_order: ["commentary", "final"] })!;
    expect(page.timeline).toEqual([message, final]);
    expect(page.total_events).toBe(2);
  });

  it.each([false, true])("recovers Messages running=%s and preview authority after lease expiry or error", (is_running) => {
    vi.useFakeTimers(); vi.setSystemTime(0);
    const cache = new SessionSubscriptions();
    const initial = snapshot(cache, "one");
    cache.release("one", "all");
    const request = cache.request("one", "messages");
    const update = { ...initial, ...request, state: { ...initial.state, is_running, source_revision: "source:1" } };
    cache.apply(update);
    expect(cache.liveRunning("one")).toBe(is_running);
    expect(cache.liveAssistantPreview("one")).toBe("a");
    vi.setSystemTime(90_001);
    expect(cache.liveRunning("one")).toBeUndefined();
    expect(cache.liveAssistantPreview("one")).toBeUndefined();
    expect(cache.assistantPreview("one")).toBe("a");
    expect(cache.liveRecoveryRequests()).toEqual([cache.request("one", "messages")]);
    cache.apply(update, true);
    expect(cache.liveRunning("one")).toBe(is_running);
    expect(cache.liveAssistantPreview("one")).toBe("a");
    cache.apply({ ...update, revision: "2", state: { ...update.state, error: "Unavailable source" } });
    expect(cache.liveRunning("one")).toBeUndefined();
    expect(cache.liveAssistantPreview("one")).toBeUndefined();
    expect(cache.assistantPreview("one")).toBe("a");
  });

  it("retains independent resource coverage and history across same-source level changes", () => {
    const cache = new SessionSubscriptions();
    const steps = cache.request("one", "steps");
    const initial = { ...snapshot(cache, "one"), ...steps, state: { ...snapshot(cache, "one").state,
      source_revision: "source:1", scope: { history: "recent_turns" as const, turn_key: "turn", group_keys: [] } } };
    cache.commit("one", cache.apply(initial)!);
    const detail = { event_key: "a", event: { output: "retained" }, native: null, is_hidden: false, tool_output: null };
    cache.resources.set("one", "tool", "a", { status: "complete" }, detail);
    cache.resources.set("one", "inspect", "a", { status: "complete" }, detail);
    cache.resources.set("one", "group", "activity:a", { status: "complete" });
    const pinned = { history: "retained" as const, window_cursor: "at.history.v1.61.10", group_keys: [] };
    cache.restoreScope("one", pinned);
    cache.includeGroups("one", ["activity:a"]);
    cache.release("one", "steps");
    const final = cache.request("one", "final");
    expect(final.scope).toEqual({ ...pinned, group_keys: ["activity:a"] });
    expect([...cache.commit("one", cache.apply({ ...initial, ...final, items: [], item_order: [], semantic_order: [] })!)!]).toEqual([]);
    expect(cache.resources.detail("one", "tool", "a")).toBe(detail);
    expect(cache.resources.detail("one", "inspect", "a")).toBe(detail);
    expect(cache.resources.coverage("one", "group", "activity:a").status).toBe("complete");
  });
  it("uses fresh All groups and details instead of a released complete Steps replica", () => {
    const cache = new SessionSubscriptions();
    const steps = cache.request("one", "steps");
    const group = { ...summary("activity:group"), type: "activity_group", child_keys: ["a"] };
    const detail = { event_key: "a", event: { output: "old" }, native: null, is_hidden: false, tool_output: null };
    const initial: SessionUpdate = { ...snapshot(cache, "one"), ...steps,
      items: [ { item_id: group.event_key, kind: "work_summary", level: "steps", summary: group },
        { item_id: "a", kind: "tool_summary", level: "steps", summary: summary("a", "old row") } ],
      item_order: [group.event_key], state: { ...snapshot(cache, "one").state, is_running: true, source_revision: "source:1" } };
    cache.apply(initial);
    cache.resources.set("one", "tool", "a", { status: "complete" }, detail);
    cache.release("one", "steps");
    const all = cache.request("one", "all");
    const fresh = { ...detail, event: { output: "new" } };
    cache.apply({ ...initial, ...all, items: [
      { item_id: group.event_key, kind: "work_summary", level: "steps", summary: { ...group, child_keys: ["a", "b"] } },
      { item_id: "a", kind: "tool_summary", level: "steps", summary: summary("a", "new row") },
      { item_id: "b", kind: "tool_summary", level: "steps", summary: summary("b") },
      { item_id: "detail:a", kind: "detail", level: "all", event_key: "a", detail: fresh } ],
      state: { ...initial.state, source_revision: "source:2" } });
    expect(groupMembers(cache.get("one"), group.event_key)?.map((event) => event.summary)).toEqual(["new row", "b"]);
    expect(cache.activityGroupForEvent("one", "b")).toBe(group.event_key);
    expect(cache.detail("one", "a")).toEqual(fresh);
  });

  it("orders running state by source revision across delivery levels and releases ownership", () => {
    const cache = new SessionSubscriptions();
    const initial = snapshot(cache, "one");
    cache.apply({ ...initial, state: { ...initial.state, is_running: true, source_revision: "source:10" } });
    expect(cache.liveRunning("one")).toBe(true);
    const final = cache.request("one", "final");
    cache.apply({ ...initial, ...final, state: { ...initial.state, is_running: false, source_revision: "source:9" } });
    expect(cache.liveRunning("one")).toBe(true);
    cache.apply({ ...initial, ...final, revision: "2", state: { ...initial.state, is_running: false, source_revision: "source:11" } });
    expect(cache.liveRunning("one")).toBe(false);
    cache.release("one", "all");
    cache.release("one", "final");
    expect(cache.liveRunning("one")).toBeUndefined();
    cache.request("one", "final");
    expect(cache.liveRunning("one")).toBeUndefined();
    cache.invalidate("one");
    expect(cache.liveRunning("one")).toBeUndefined();
  });
  it("accepts commentary previews and running state from messages coverage and releases live authority", () => {
    const cache = new SessionSubscriptions();
    const request = cache.request("one", "messages");
    const initial = { ...snapshot(cache, "one", ["event.v1.2"]), ...request };
    initial.items[0] = { item_id: "event.v1.2", kind: "assistant_message", level: "messages",
      summary: { ...summary("event.v1.2", "Newest commentary.\nDetails"), delivery: "commentary" } };
    initial.state.is_running = true;
    initial.state.source_revision = "source:10";
    cache.apply(initial);
    expect(cache.assistantPreview("one")).toBe("Newest commentary.");
    expect(cache.liveAssistantPreview("one")).toBe("Newest commentary.");
    expect(cache.liveRunning("one")).toBe(true);
    const all = cache.request("one", "all");
    cache.apply({ ...initial, ...all, items: [{ ...initial.items[0], summary: summary("event.v1.2", "Older full coverage.") }],
      state: { ...initial.state, is_running: false, source_revision: "source:9" } });
    expect(cache.assistantPreview("one")).toBe("Newest commentary.");
    expect(cache.liveRunning("one")).toBe(true);
    cache.release("one", "all");
    cache.release("one", "messages");
    expect(cache.liveAssistantPreview("one")).toBeUndefined();
    expect(cache.liveRunning("one")).toBeUndefined();
    expect(cache.assistantPreview("one")).toBe("Newest commentary.");
  });

  it.each(["codex", "dsh", "opencode", "zcode"] as const)("uses the engine’s streaming preview for %s", (provider) => {
    const cache = new SessionSubscriptions();
    const initial = snapshot(cache, "one", ["event.v1.1", "event.v1.2"]);
    initial.items[0].summary = { ...summary("event.v1.1", "Last full response."), provider };
    initial.items[1].summary = { ...summary("event.v1.2", "Still working"), provider, phase: "delta" };
    cache.apply(initial);
    expect(cache.assistantPreview("one")).toBe("Still working");
    const update = { ...initial, ...delta("1","2"), items: [{ ...initial.items[1],
      summary: { ...initial.items[1].summary, summary: "Still working..." } }] };
    const next = cache.apply(update)!;
    expect(next.timeline).toHaveLength(2);
    expect(cache.liveAssistantPreview("one")).toBe("Still working...");
  });

  it("evicts the preview with its last replica and invalidates it on reset", () => {
    const cache = new SessionSubscriptions();
    for (let i = 0; i < 9; i++) cache.apply(snapshot(cache, String(i), ["answer-" + i]));
    expect(cache.assistantPreview("0")).toBeNull();
    expect(cache.assistantPreview("8")).toBe("answer-8");
    cache.invalidate("8");
    expect(cache.assistantPreview("8")).toBeNull();
  });

  it("previews this session intermediate messages even when its work is folded", () => {
    const cache = new SessionSubscriptions();
    const initial = snapshot(cache, "one", ["event.v1.2"]);
    initial.items[0].summary = summary("event.v1.2", "Main conversation reply.");
    const message = summary("window.v1.source.event.v1.5", "Latest intermediate reply.\nMore detail");
    initial.items.push({ item_id: message.event_key, kind: "assistant_message", level: "steps", summary: message });
    initial.semantic_order = ["event.v1.2", message.event_key];
    const page = cache.apply(initial)!;
    expect(page.timeline).toHaveLength(1);
    expect(page.timeline[0].event_key).toBe("event.v1.2");
    expect(cache.assistantPreview("one")).toBe("Latest intermediate reply.");
    const child = snapshot(cache, "child", ["event.v1.9"]);
    child.items[0].summary = summary("event.v1.9", "Subagent reply");
    cache.apply(child);
    expect(cache.assistantPreview("one")).toBe("Latest intermediate reply.");
    expect(cache.assistantPreview("child")).toBe("Subagent reply");
  });

  it("uses cached assistant summaries across levels without adding subscriptions", () => {
    const cache = new SessionSubscriptions();
    const initial = snapshot(cache, "one", ["event.v1.2", "event.v1.5"]);
    initial.items[0].summary = { ...summary("event.v1.2", "Earlier final"), delivery: "final" };
    initial.items[1].summary = { ...summary("event.v1.5", "\nChecking schema.\nMore detail"), delivery: "commentary" };
    initial.state.is_running = true; initial.state.source_revision = "source:10";
    cache.apply(initial);
    const subscriptions = cache.subscriptionIds();
    expect(cache.assistantPreview("one")).toBe("Checking schema.");
    expect(cache.assistantPreview("unopened")).toBeNull();
    expect(cache.subscriptionIds()).toEqual(subscriptions);
    const final = cache.request("one", "final");
    cache.apply({ ...initial, ...final, items: [initial.items[0]], item_order: ["event.v1.2"], semantic_order: ["event.v1.2"],
      state: { ...initial.state, source_revision: "source:9" } });
    expect(cache.assistantPreview("one")).toBe("Checking schema.");
    cache.release("one", "all");
    expect(cache.assistantPreview("one")).toBe("Checking schema.");
    cache.apply({ ...initial, ...final, generation: "replacement", revision: "1", items: [], item_order: [], semantic_order: [],
      state: { ...initial.state, source_revision: "replacement:1" } }, true);
    expect(cache.assistantPreview("one")).toBeNull();
    cache.invalidate("one");
    expect(cache.assistantPreview("one")).toBeNull();
  });

  it("does not resurrect a removed message from an older final replica", () => {
    const cache = new SessionSubscriptions();
    const initial = snapshot(cache, "one", ["event.v1.1"]);
    initial.state.is_running = false; initial.state.source_revision = "source:1";
    cache.apply(initial);
    const final = cache.request("one", "final");
    cache.apply({ ...initial, ...final });
    cache.apply({ ...initial, revision: "2", items: [], item_order: [], semantic_order: [], state: { ...initial.state, source_revision: "source:2" } });
    expect(cache.assistantPreview("one")).toBeNull();
  });

  it("excludes user and hidden summaries and bounds preview characters", () => {
    const cache = new SessionSubscriptions();
    const initial = snapshot(cache, "one", ["event.v1.1", "event.v1.2", "event.v1.3"]);
    initial.items[0].summary = summary("event.v1.1", "界".repeat(300));
    initial.items[1].summary = { ...summary("event.v1.2", "User prompt"), role: "user" };
    initial.items[2].summary = { ...summary("event.v1.3", "Hidden answer"), is_hidden: true };
    cache.apply(initial);
    expect([...cache.assistantPreview("one")!]).toHaveLength(240);
  });

  it("applies changed items while retaining unchanged references", () => {
    const cache = new SessionSubscriptions(); const initial = snapshot(cache, "one", ["a", "b"]);
    const first = cache.apply(initial)!;
    const next = cache.apply({ ...initial, ...delta("1", "2"),
      items: [{ ...initial.items[1], summary: summary("b", "updated") }] })!;
    expect(next.timeline[0]).toBe(first.timeline[0]); expect(next.timeline[1].summary).toBe("updated");
  });

  it("requires a snapshot after a revision gap and ignores foreign subscriptions", () => {
    const cache = new SessionSubscriptions(); const initial = snapshot(cache, "one"); cache.apply(initial);
    expect(cache.apply({ ...initial, subscription_id: "other" })).toBeNull();
    expect(cache.get("one")).not.toBeNull();
    expect(cache.apply({ ...initial, ...delta("missing", "3") })).toBeNull();
    expect(cache.get("one")).toBeNull(); expect(cache.apply({ ...initial, revision: "4" })).not.toBeNull();
  });

  it("buffers updates that arrive before the initial snapshot response", () => {
    const cache = new SessionSubscriptions(); const initial = snapshot(cache, "one");
    cache.apply({ ...initial, ...delta("1", "2"),
      items: [{ ...initial.items[0], summary: summary("a", "newest") }] });
    expect(cache.apply(initial)?.timeline[0].summary).toBe("newest");
  });

  it("does not regress a newer push when an older request completes", () => {
    const cache = new SessionSubscriptions(); const initial = snapshot(cache, "one"); cache.apply(initial);
    cache.apply({ ...initial, ...delta("1", "2"),
      items: [{ ...initial.items[0], summary: summary("a", "newest") }] });
    expect(cache.apply(initial)?.timeline[0].summary).toBe("newest");
  });

  it("keeps final coverage separate from all coverage", () => {
    const cache = new SessionSubscriptions(); const initial = snapshot(cache, "one"); cache.apply(initial);
    const final = cache.request("one", "final");
    cache.apply({ ...initial, ...final, revision: "9", items: [], item_order: [], semantic_order: [] });
    expect(cache.request("one").resume?.revision).toBe("1"); expect(cache.request("one", "final").resume?.revision).toBe("9");
  });

  it("preserves references when a catch-up snapshot contains identical messages", () => {
    const cache = new SessionSubscriptions(); const initial = snapshot(cache, "one"); const first = cache.apply(initial)!;
    const next = cache.apply({ ...initial, items: [{ ...initial.items[0], summary: { ...initial.items[0].summary! } }] })!;
    expect(next.timeline).toBe(first.timeline);
  });

  it("replaces only changed rows on a fresh snapshot and retires omitted rows", () => {
    const cache = new SessionSubscriptions();
    const initial = snapshot(cache, "one", ["a", "b", "c"]);
    const first = cache.apply(initial)!;
    cache.commit("one", first);
    const second = structuredClone(initial);
    second.revision = "2";
    second.state_hash = "2".padStart(64, "0");
    second.items[1].summary = summary("b", "new b");
    const updated = cache.apply(second)!;
    expect([...cache.commit("one", updated)!]).toEqual(["b"]);
    expect(updated.timeline[0]).toBe(first.timeline[0]);
    expect(updated.timeline[1].summary).toBe("new b");
    expect(first.timeline[1].summary).toBe("b");
    const reduced = { ...snapshot(cache, "one", ["c", "a"]), generation: "next" };
    const last = cache.apply(reduced, true)!;
    expect([...cache.commit("one", last)!]).toEqual(["b"]);
    expect(last.timeline.map((row) => row.event_key)).toEqual(["c", "a"]);
    expect(last.timeline[0]).toBe(first.timeline[2]);
    const edit = { start: 2, delete_count: 0, insert: ["b"] };
    expect(cache.apply({ ...reduced, ...delta("1", "2"), items: [], order_edits: { item_order: edit } })).toBeNull();
  });

  it("rejects a snapshot with an unchanged order that references an omitted row", () => {
    const cache = new SessionSubscriptions();
    const initial = snapshot(cache, "one", ["a", "b"]);
    const first = cache.apply(initial)!;
    expect(cache.apply({ ...initial, revision: "2", items: [initial.items[0]] })).toBeNull();
    expect(first.timeline.map((row) => row.event_key)).toEqual(["a", "b"]);
    expect(cache.request("one").resume).toBeUndefined();
  });

  it("counts a reply once when it first reaches the final view", () => {
    const cache = new SessionSubscriptions();
    const initial = { ...snapshot(cache, "one"), ...cache.request("one", "final") };
    expect(cache.newFinalCount(initial)).toBe(0);
    cache.apply(initial);
    const edit = { start: 1, delete_count: 0, insert: ["b"] };
    const updated = { ...initial, ...delta("1", "2"), order_edits: { item_order: edit, semantic_order: edit },
      items: [{ ...initial.items[0], summary: summary("a", "edited") },
        { ...initial.items[0], item_id: "b", summary: summary("b") }] };
    expect(cache.newFinalCount(updated)).toBe(1);
    cache.apply(updated);
    expect(cache.newFinalCount(updated)).toBe(0);
  });

  it("evicts recent sessions by user access rather than background activity", () => {
    const cache = new SessionSubscriptions(); cache.select("selected"); cache.apply(snapshot(cache, "selected"));
    for (let i = 0; i < 7; i++) cache.apply(snapshot(cache, `session-${i}`));
    const old = snapshot(cache, "session-0"); cache.apply({ ...old, revision: "2" });
    cache.apply(snapshot(cache, "new"));
    expect(cache.get("selected")).not.toBeNull(); expect(cache.get("session-0")).toBeNull(); expect(cache.get("new")).not.toBeNull();
  });

  it("queues every evicted active level once with its original identity and scope", () => {
    const cache = new SessionSubscriptions();
    const initial = snapshot(cache, "old");
    cache.apply(initial);
    cache.restoreScope("old", { history: "retained", window_cursor: "at.history.v1.61.10", group_keys: ["group-old"] });
    const steps = cache.request("old", "steps"), final = cache.request("old", "final"), messages = cache.request("old", "messages");
    cache.apply({ ...initial, ...steps });
    cache.apply({ ...initial, ...final });
    // A pending interest has no replica yet and still needs remote release.
    cache.apply({ ...initial, ...messages, ...delta("1", "2") });
    const expected = cache.requests().map(({ session_key, subscription_id }) => ({ session_key, subscription_id }));
    cache.select("retained");
    cache.apply(snapshot(cache, "retained"));
    for (let index = 0; index < 7; index++) cache.apply(snapshot(cache, `next-${index}`));
    const retained = cache.subscriptionIds();
    expect(cache.get("old")).toBeNull();
    expect(cache.takeEvictedSubscriptions()).toEqual(expected);
    expect(cache.takeEvictedSubscriptions()).toEqual([]);
    expect(cache.subscriptionIds()).toEqual(retained);
    expect(retained.some((id) => expected.some((request) => request.subscription_id === id))).toBe(false);
    cache.invalidate("retained");
    expect(cache.takeEvictedSubscriptions()).toEqual([]);
    expect(cache.subscriptionIds()).toEqual(retained);
  });

  it("can drop a subscription while retaining display content", () => {
    const cache = new SessionSubscriptions(); const initial = snapshot(cache, "one"); cache.apply(initial);
    const release = cache.release("one", "all"); expect(release?.subscription_id).toBe(initial.subscription_id);
    expect(cache.accepts(initial)).toBe(false); expect(cache.get("one")).not.toBeNull();
    expect(cache.request("one").subscription_id).not.toBe(initial.subscription_id);
  });
  it("compares committed snapshots correctly across coalesced pushes", () => {
    const cache = new SessionSubscriptions(); const initial = snapshot(cache, "one", ["a", "b"]);
    const first = cache.apply(initial)!; cache.commit("one", first);
    const second = cache.apply({ ...initial, ...delta("1", "2"),
      items: [{ ...initial.items[0], summary: summary("a", "updated a") }] })!;
    const third = cache.apply({ ...initial, ...delta("2", "3"),
      items: [{ ...initial.items[1], summary: summary("b", "updated b") }] })!;
    expect([...cache.commit("one", second)!]).toEqual(["a"]);
    expect([...cache.commit("one", third)!]).toEqual(["b"]);
  });

  it("rejects a full detail item in a Steps update", () => {
    const cache = new SessionSubscriptions();
    const initial = { ...snapshot(cache, "one"), ...cache.request("one", "steps") };
    const detail = { event_key: "a", event: {}, native: null, is_hidden: false, tool_output: null };
    initial.items.push({ item_id: "detail:a", kind: "detail", level: "all", event_key: "a", detail });
    expect(cache.apply(initial)).toBeNull();
    expect(cache.request("one", "steps").resume).toBeUndefined();
  });

  it("retains full source records separately from display groups and invalidates detail-only changes", () => {
    const cache = new SessionSubscriptions();
    const initial = snapshot(cache, "one");
    const detail = { event_key: "a", event: { output: "first" }, native: null, is_hidden: false, tool_output: null };
    initial.items.push({ item_id: "detail:a", kind: "detail", level: "all", event_key: "a", detail },
      { item_id: "event:result", kind: "event", level: "all", event_key: "result", event: { ...detail, event_key: "result", event: { type: "tool_result", text: "full output" } } });
    initial.event_order = ["event:result"];
    const first = cache.apply(initial)!; cache.commit("one", first);
    expect(first.timeline).toHaveLength(1);
    expect(cache.sourceEvents("one")[0].event).toEqual({ type: "tool_result", text: "full output" });
    const next = cache.apply({ ...initial, ...delta("1", "2"),
      items: [{ item_id: "detail:a", kind: "detail", level: "all", event_key: "a", detail: { ...detail, event: { output: "updated" } } }] })!;
    expect(next.timeline[0]).toBe(first.timeline[0]);
    expect(cache.detail("one", "a")?.event).toEqual({ output: "updated" });
    expect([...cache.commit("one", next)!]).toEqual(["a"]);
    const removed = cache.apply({ ...initial, ...delta("2", "3"),
      order_edits: { event_order: { start: 0, delete_count: 1, insert: [] } }, items: [], removed_items: ["event:result"] })!;
    expect(removed.timeline).toHaveLength(1);
    expect(cache.sourceEvents("one")).toEqual([]);
  });

  it("loads complete work membership locally and updates children without replacing unchanged rows", () => {
    const cache = new SessionSubscriptions();
    const initial = snapshot(cache, "one", Array.from({ length: 125 }, (_, i) => `child-${i}`));
    const group = { ...summary("work"), type: "trajectory", child_keys: initial.items.map((item) => item.item_id) };
    initial.groups = [{ item_id: "work", kind: "work_summary", level: "steps", summary: group }];
    initial.item_order = ["work"];
    cache.apply(initial);
    const first = groupMembers(cache.get("one"), "work")!;
    expect(first).toHaveLength(125);
    cache.apply({ ...initial, ...delta("1", "2"), groups: [],
      items: [{ ...initial.items[0], summary: summary("child-0", "finished") }] });
    const updated = groupMembers(cache.get("one"), "work")!;
    expect(updated[0].summary).toBe("finished");
    expect(updated[1]).toBe(first[1]);
    cache.apply({ ...initial, ...delta("2", "3"),
      items: [{ item_id: "child-125", kind: "tool_summary", level: "steps", summary: summary("child-125") }],
      groups: [{ ...initial.groups[0], summary: { ...group, child_keys: [...group.child_keys, "child-125"] } }] });
    const appended = groupMembers(cache.get("one"), "work")!;
    expect(appended).toHaveLength(126);
    expect(appended[125].event_key).toBe("child-125");
    expect(appended[1]).toBe(first[1]);
    cache.apply({ ...initial, generation: "replacement", revision: "4" });
    expect(groupMembers(cache.get("one"), "work")).toHaveLength(125);
  });

  it.each(["steps", "all"] as const)("skips a late %s detail read after its work row disappears", (level) => {
    const cache = new SessionSubscriptions();
    const initial = { ...snapshot(cache, "one"), ...cache.request("one", level),
      groups: [{ item_id: "work", kind: "work_summary", level: "steps",
        summary: { ...summary("work"), type: "trajectory", child_keys: ["a"] } }], item_order: ["work"] } satisfies SessionUpdate;
    expect(cache.apply(initial)).not.toBeNull();
    expect(cache.supersededWork("one", level, "work")).toBe(false);
    expect(cache.apply({ ...initial, ...delta("1", "2"), groups: [], items: [],
      removed_items: ["work"], order_edits: { item_order: { start: 0, delete_count: 1, insert: ["a"] } } })).not.toBeNull();
    expect(cache.supersededWork("one", level, "work")).toBe(true);
    expect(cache.supersededWork("another", level, "work")).toBe(false);
    expect(cache.supersededWork("one", "messages", "work")).toBe(false);
    cache.suspendLive();
    expect(cache.supersededWork("one", level, "work")).toBe(false);
    cache.release("one", level);
    expect(cache.supersededWork("one", level, "work")).toBe(false);
  });

  it("skips non-group rows and requires recovery for incomplete membership", () => {
    const cache = new SessionSubscriptions();
    const initial = snapshot(cache, "one"); cache.apply(initial);
    expect(groupMembers(cache.get("one"), "a")).toBeNull();
    expect(cache.apply({ ...initial, groups: [{ item_id: "work", kind: "work_summary", level: "steps",
      summary: { ...summary("work"), child_keys: ["missing"] } }], item_order: ["work"] })).toBeNull();
    expect(cache.get("one")).toBeNull();
  });

  it("loads scoped groups atomically and keeps other groups deferred across live appends", () => {
    const cache = new SessionSubscriptions();
    const request = cache.request("one", "steps");
    expect(request.scope).toEqual({ history: "recent_turns", group_keys: [] });
    const a = { ...summary("activity:a"), type: "activity_group", child_keys: ["a", "b"] };
    const c = { ...summary("activity:c"), type: "activity_group", child_keys: ["c"] };
    const work = { ...summary("work"), type: "trajectory", child_keys: [a.event_key, c.event_key] };
    const initial: SessionUpdate = { ...snapshot(cache, "one"), ...request, items: [a, c].map((summary) =>
      ({ item_id: summary.event_key, kind: "work_summary", level: "steps", summary })),
      groups: [{ item_id: "work", kind: "work_summary", level: "steps", summary: work }], item_order: ["work"], semantic_order: [a.event_key, c.event_key],
      state: { ...snapshot(cache, "one").state, scope: { history: "recent_turns", turn_key: "user", group_keys: [] } } };
    cache.apply(initial);
    expect(groupMembers(cache.get("one","steps"), "work")).toEqual([a, c]);
    expect(groupMembers(cache.get("one","steps"), a.event_key)).toBeNull();
    cache.includeGroups("one", [a.event_key]);
    expect(cache.request("one", "steps").scope).toEqual({ history: "recent_turns", turn_key: "user", group_keys: [a.event_key] });
    const update = { ...initial, ...delta("1", "2"), groups: [], item_order: null,
      items: ["a", "b"].map((id) => ({ item_id: id, kind: "tool_summary" as const, level: "steps" as const, summary: summary(id) })) };
    cache.apply(update);
    const complete = groupMembers(cache.get("one","steps"), a.event_key)!;
    expect(complete.map((event) => event.event_key)).toEqual(["a", "b"]);
    expect(groupMembers(cache.get("one","steps"), c.event_key)).toBeNull();
    cache.apply({ ...update, ...delta("2", "3"), items: [
      { item_id: a.event_key, kind: "work_summary", level: "steps", summary: { ...a, child_keys: ["a", "b", "d"] } },
      { item_id: "d", kind: "tool_summary", level: "steps", summary: summary("d") } ] });
    const appended = groupMembers(cache.get("one","steps"), a.event_key)!;
    expect(appended.map((event) => event.event_key)).toEqual(["a", "b", "d"]);
    expect(appended[0]).toBe(complete[0]);
    cache.followLatest("one");
    expect(cache.request("one", "steps").scope).toEqual({ history: "recent_turns", group_keys: [a.event_key] });
  });

  it("invalidates resource payloads on source-only changes while retaining unchanged summary references", () => {
    const cache = new SessionSubscriptions();
    const initial = snapshot(cache, "one");
    initial.state.source_revision = "source:1";
    const first = cache.apply(initial)!; cache.commit("one", first);
    const detail = { event_key: "a", event: { output: "old payload" }, native: null, is_hidden: false, tool_output: null };
    cache.resources.set("one", "tool", "a", { status: "complete" }, detail);
    cache.resources.set("one", "inspect", "a", { status: "complete" }, detail);
    const second = cache.apply({ ...initial, ...delta("1", "2"), items: [], item_order: null,
      state: { ...initial.state, source_revision: "source:2" } })!;
    expect(second.timeline[0]).toBe(first.timeline[0]);
    expect([...cache.commit("one", second)!]).toEqual(["a"]);
    expect(cache.resources.detail("one", "tool", "a")).toBeNull();
    expect(cache.resources.coverage("one", "inspect", "a").status).toBe("stale");
  });

});

it("retains unrelated inspector results across a verified append and invalidates edited native payloads", () => {
  const cache = new SessionSubscriptions();
  const initial = snapshot(cache, "one", ["a", "b"]);
  initial.state.source_revision = "source:1";
  const page = cache.apply(initial)!;
  cache.commit("one", page);
  for (const key of ["a","b"]) {
    cache.resources.set("one", "inspect", key, {status:"complete"},
      { event_key: key, event: { output:key }, native:null, is_hidden:false, tool_output:null });
  }
  const second = cache.apply({ ...initial, ...delta("1","2"), items:[],
    state:{...initial.state, source_revision:"source:2"},
    resource_delta:{base_source_revision:"source:1", invalidated_keys:["b"]} })!;
  expect(second.timeline).toBe(page.timeline);
  expect([...cache.commit("one",second)!]).toEqual(["b"]);
  expect(cache.resources.detail("one","inspect","a")?.event).toEqual({output:"a"});
  expect(cache.resources.detail("one","inspect","b")).toBeNull();
  const third = cache.apply({...initial, ...delta("2","3"),items:[],
    state:{...initial.state,source_revision:"source:3"},
    resource_delta:{base_source_revision:"source:1",invalidated_keys:[]} })!;
  cache.commit("one", third);
  expect(cache.resources.detail("one","inspect","a")).toBeNull();
});

it("rejects broken child references without mutating the visible page", () => {
  const cache = new SessionSubscriptions();
  const initial = snapshot(cache,"one",["a","b"]);
  initial.items[0].summary!.child_keys = ["b"];
  const page = cache.apply(initial)!;
  const edit = { start:1, delete_count:1, insert:[] };
  expect(cache.apply({ ...initial, ...delta("1","2"),items:[],removed_items:["b"],
    order_edits:{item_order:edit,semantic_order:edit} })).toBeNull();
  expect(page.timeline.map((event) => event.event_key)).toEqual(["a","b"]);
});
