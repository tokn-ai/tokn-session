import type { SessionReplica } from "./sessionReplica";
import type { SessionSubscriptions } from "./sessionSubscriptions";
import type {
  ConversationUpdateLevel, OpenSessionRequest, ReleaseSessionRequest, SessionUpdate,
} from "./types";

type Window = {
  cache: SessionSubscriptions;
  request: OpenSessionRequest;
  cursor: string | null;
  opening?: Promise<void>;
};

// Only the selected session may keep these extra projections. Large payloads
// remain readable using the ordinary page request, but never stay parked.
const MAX_WINDOW_BYTES = 4 * 1024 * 1024;

/** Keep the live end and one reversal, with at most one directional read
 * ahead. Detached subscriptions consume their own pushes without moving the
 * active scroll anchor or acknowledging attention. */
export class ReadingWindows {
  private tail?: Window;
  private reverse?: Window;
  private ahead?: Window;

  constructor(
    private active: SessionSubscriptions,
    private open: (request: OpenSessionRequest) => Promise<SessionUpdate>,
    private release: (request: ReleaseSessionRequest) => Promise<void>,
  ) {}

  private entries() {
    return [this.tail, this.reverse, this.ahead].filter((entry): entry is Window => !!entry);
  }

  ids() { return this.entries().filter((entry) => !entry.opening).map((entry) => entry.request.subscription_id); }

  renew(ids: string[]) {
    for (const entry of this.entries()) {
      if (entry.opening) continue;
      entry.cache.acknowledgeRenewal(ids);
      if (!this.usable(entry)) this.discard(entry);
    }
  }

  clear(ids?: readonly string[]) {
    const tail = this.tail;
    for (const entry of this.entries()) {
      if (!ids || ids.includes(entry.request.subscription_id)) this.discard(entry);
    }
    return tail !== this.tail;
  }

  private discard(entry: Window) {
    if (this.tail === entry) this.tail = undefined;
    if (this.reverse === entry) this.reverse = undefined;
    if (this.ahead === entry) this.ahead = undefined;
    // An in-flight open can register after an early release. The completion
    // below releases that exact subscription once registration has settled.
    if (!entry.opening) this.releaseInterest(entry.request);
  }

  private releaseInterest({ session_key, subscription_id }: ReleaseSessionRequest) {
    void this.release({ session_key, subscription_id }).catch(() => {});
  }

  private usable(entry: Window) {
    const { session_key, level } = entry.request;
    return entry.cache.sourceGeneration(session_key) === this.active.sourceGeneration(session_key)
      && entry.cache.canKeepWindow(session_key, level, MAX_WINDOW_BYTES);
  }

  canPrepare(session_key: string, level: ConversationUpdateLevel) {
    return level !== "all" && !!this.active.sourceGeneration(session_key)
      && this.active.canKeepWindow(session_key, level, MAX_WINDOW_BYTES);
  }

  /** The inbox follows the newest reply even while the timeline is pinned. */
  liveCache(session_key: string) {
    return this.tail?.request.session_key === session_key && this.usable(this.tail) ? this.tail.cache : this.active;
  }

  push(update: SessionUpdate): "live" | "handled" | undefined {
    const entry = this.entries().find(({ cache }) => cache.accepts(update));
    if (!entry) return;
    if (entry.opening) {
      entry.cache.queuePush(update);
      return "handled";
    }
    if (entry.cache.stale(update)) return "handled";
    const live = entry === this.tail;
    const page = entry.cache.apply(update);
    if (!page || !this.usable(entry)) this.discard(entry);
    // A new turn can move the live window past our previous neighbour.
    // Keep the shortcut to latest, but never skip an intervening page.
    else if (live && entry.cursor !== `next.${page.previous_cursor}`) entry.cursor = null;
    return live ? "live" : "handled";
  }

  private match(session_key: string, level: ConversationUpdateLevel, cursor: string) {
    return this.entries().find((entry) => entry.request.session_key === session_key
      && entry.request.level === level && entry.cursor === cursor);
  }

  prefetch(session_key: string, level: ConversationUpdateLevel, cursor: string) {
    // Alternating touch gestures must not start a queue of speculative reads.
    if (!this.ahead?.opening && this.canPrepare(session_key, level)) this.prepare(session_key, level, cursor);
  }

  private prepare(session_key: string, level: ConversationUpdateLevel, cursor: string) {
    const existing = this.match(session_key, level, cursor);
    if (existing) return existing;
    if (this.ahead) this.discard(this.ahead);
    const cache = this.active.createWindow();
    const { scope } = this.active.request(session_key, level);
    const request: OpenSessionRequest = {
      ...cache.request(session_key, level), history_cursor: cursor,
      scope: { group_keys: [], ...scope, history: "retained" },
    };
    const entry: Window = { cache, request, cursor };
    this.ahead = entry;
    entry.opening = this.open(request).then((update) => {
      if (this.ahead !== entry || !cache.accepts(update) || !cache.apply(update, true) || !this.usable(entry)) {
        this.discard(entry);
      }
    }).catch(() => this.discard(entry)).finally(() => {
      entry.opening = undefined;
      if (this.ahead !== entry) this.releaseInterest(request);
    });
    return entry;
  }

  async move(session_key: string, level: ConversationUpdateLevel, cursor: string, earlier: boolean,
    current: () => boolean) {
    const entry = this.prepare(session_key, level, cursor);
    if (entry.opening) await entry.opening;
    if (!current() || this.match(session_key, level, cursor) !== entry) return null;
    return this.activate(entry, earlier);
  }

  latest(session_key: string, level: ConversationUpdateLevel) {
    if (!this.tail || this.tail.request.session_key !== session_key || this.tail.request.level !== level) return null;
    return this.activate(this.tail, false);
  }

  private activate(entry: Window, earlier: boolean): SessionReplica | null {
    const { session_key, level } = entry.request;
    const swap = this.active.exchangeWindow(entry.cache, session_key, level);
    if (!swap) {
      this.discard(entry);
      return null;
    }
    // The active cache owns the incoming ID now. Keep only the adjacent page
    // on the return path and the most recent live subscription.
    if (entry === this.ahead) this.ahead = undefined;
    if (entry === this.tail) this.tail = undefined;
    if (entry === this.reverse) this.reverse = undefined;
    if (this.ahead) this.discard(this.ahead);
    if (this.reverse) this.discard(this.reverse);
    const { page, outgoing } = swap;
    const old = outgoing.get(session_key, level)!;
    const back = earlier ? page.next_cursor : page.previous_cursor;
    const adjacent = earlier ? back === `next.${old.previous_cursor}` : old.next_cursor === `next.${back}`;
    const parked: Window = { cache: outgoing, request: outgoing.request(session_key, level), cursor: adjacent ? back : null };
    if (!this.usable(parked)) {
      this.discard(parked);
    } else if (!old.scope?.window_cursor && !old.next_cursor) {
      if (this.tail) this.discard(this.tail);
      this.tail = parked;
    } else if (parked.cursor) {
      this.reverse = parked;
    } else this.discard(parked);
    return page;
  }
}
