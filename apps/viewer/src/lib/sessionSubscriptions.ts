import { changedResources, projectSession, type SessionItems, type SessionReplica } from "./sessionReplica";
import { SessionResources } from "./sessionResources";
import { createUuid } from "./id";
import { recentGroups } from "./workGroupReads";
import type { SessionView, TimelineItem, SessionUpdate, OpenSessionRequest, SessionUpdateScope, ConversationUpdateLevel, MessageDeliveryMode, ReleaseSessionRequest, SessionModelState } from "./types";

interface LiveLease {
  expires_at: number;
  suspended: boolean;
}

const LIVE_LEASE_MS = 90_000;

function validStateHash(hash: unknown): boolean {
  return typeof hash === "string" && /^[0-9a-f]{64}$/.test(hash);
}

function validRevision(revision: unknown): revision is string {
  return typeof revision === "string" && /^[1-9][0-9]{0,19}$/.test(revision)
    && (revision.length < 20 || revision <= "18446744073709551615");
}

function sourceGenerationFrom(revision?: string): string | undefined {
  const index = revision?.lastIndexOf(":") ?? -1;
  return index < 0 ? undefined : revision!.slice(0, index);
}

function previewLine(event: TimelineItem) {
  const line = event.summary.split(/\r?\n/).find((line) => line.trim())?.replace(/\s+/g, " ").trim();
  return line ? [...line].slice(0, 240).join("") : null;
}

interface Transition {
  items: SessionItems;
  base?: SessionItems;
  moved: boolean;
  changed: ReadonlySet<string>;
  resource_delta?: SessionUpdate["resource_delta"];
  level: ConversationUpdateLevel;
}

/** Each level has independent coverage. A final-only update never advances the
 * steps cursor. Unchanged objects retain their references across updates. */
export class SessionSubscriptions {
  readonly resources = new SessionResources();
  runningRevision = 0;
  previewRevision = 0;
  private tailPreviews = new Map<string, string | null>();
  private models = new Map<string, { state: SessionModelState; source_revision?: string }>();
  currentModel(session_key: string): SessionModelState | undefined { return this.models.get(session_key)?.state; }

  private rememberCurrentModel(session_key: string, page: SessionView) {
    if (page.current_model === undefined) return;
    const previous = this.models.get(session_key);
    const generation = sourceGenerationFrom(page.source_revision);
    if (generation !== undefined && this.retiredGenerations.get(session_key)?.has(generation)) return;
    if (previous?.source_revision && !page.source_revision && page.current_model.source !== "live") return;
    if (previous?.state.source === "live" && page.current_model.source !== "live"
      && previous.source_revision === page.source_revision) return;
    if (previous?.source_revision && page.source_revision) {
      if (sourceGenerationFrom(previous.source_revision) === sourceGenerationFrom(page.source_revision)) {
        const before = previous.source_revision.split(":").pop()!, after = page.source_revision.split(":").pop()!;
        if (/^\d+$/.test(before) && /^\d+$/.test(after) && BigInt(before) > BigInt(after)) return;
      }
    } else if (previous?.state.source === "live" && page.current_model.source !== "live") return;
    // Model context survives changing delivery levels and loading earlier turns.
    this.models.delete(session_key);
    this.models.set(session_key, { state: page.current_model, source_revision: page.source_revision });
    while (this.models.size > 8) {
      const oldest = [...this.models.keys()].find((key) => key !== this.selected);
      if (!oldest) break;
      this.models.delete(oldest);
    }
  }
  coverageVersion(session_key: string, level: ConversationUpdateLevel = "steps") {
    const replica = this.replicas.get(this.key(session_key, level));
    return replica ? { generation: replica.generation, revision: replica.revision } : {};
  }
  subscriptionIds() { return [...this.subscriptions.values()]; }
  private replicas = new Map<string, SessionReplica>();
  private subscriptions = new Map<string, string>();
  constructor(private readonly prefix = createUuid(), private delivery: MessageDeliveryMode = "streaming") {}
  private access = new Map<string, number>();
  private clock = 0;
  private selected: string | null = null;
  private scopes = new Map<string, SessionUpdateScope>();
  private pending = new Map<string, SessionUpdate[]>();
  private transitions = new WeakMap<SessionView, Transition>();
  private acceptedSources = new Map<string, string>();
  private running = new Map<string, boolean>();
  private liveLeases = new Map<string, LiveLease>();
  private sourceRevisions = new Map<string, string>();
  private retiredGenerations = new Map<string, Set<string>>();
  private evictedSubscriptions: ReleaseSessionRequest[] = [];
  private acceptedItems = new Map<string, SessionItems>();
  private key(session_key: string, level: ConversationUpdateLevel) { return JSON.stringify([session_key, level]); }

  /** Keep reading positions but retire every projection that may contain a draft. */
  setMessageDelivery(mode: MessageDeliveryMode): ReleaseSessionRequest[] | null {
    if (mode === this.delivery) return null;
    const releases = this.requests().map(({ session_key, subscription_id }) => ({ session_key, subscription_id }));
    this.delivery = mode;
    this.subscriptions.clear();
    this.liveLeases.clear();
    this.replicas.clear();
    this.pending.clear();
    this.running.clear();
    this.acceptedItems.clear();
    this.tailPreviews.clear();
    for (const key of this.access.keys()) this.resources.remove(key);
    this.runningRevision += 1;
    this.previewRevision += 1;
    return releases;
  }

  request(session_key: string, level: ConversationUpdateLevel = "all"): OpenSessionRequest {
    const key = this.key(session_key, level);
    if (!this.access.has(session_key)) this.access.set(session_key, ++this.clock);
    let subscription_id = this.subscriptions.get(key);
    if (!subscription_id) {
      subscription_id = `${this.prefix}:${createUuid()}`;
      this.subscriptions.set(key, subscription_id);
      this.runningRevision += 1;
    }
    const scope: SessionUpdateScope = { history: "recent_turns", group_keys: [], ...this.scopes.get(session_key) };
    if (this.delivery === "completed") scope.message_delivery = this.delivery;
    else delete scope.message_delivery;
    const replica = this.replicas.get(key);
    return { session_key, level, subscription_id, scope,
      ...(replica ? { resume: { subscription_id: replica.subscription_id, generation: replica.generation, revision: replica.revision, state_hash: replica.state_hash } } : {}),
    };
  }

  includeGroups(session_key: string, keys: readonly string[] | ReadonlySet<string>) {
    const scope = this.scopes.get(session_key) ?? { history: "recent_turns" as const, group_keys: [] };
    this.scopes.set(session_key, { ...scope, group_keys: recentGroups(scope.group_keys, keys) });
  }

  followLatest(session_key: string) {
    const group_keys = this.scopes.get(session_key)?.group_keys ?? [];
    this.scopes.set(session_key, { history: "recent_turns", group_keys });
  }

  restoreScope(session_key: string, scope?: SessionUpdateScope) {
    if (scope) this.scopes.set(session_key, scope);
    else this.followLatest(session_key);
  }

  select(session_key: string | null) {
    this.selected = session_key;
    if (session_key) this.access.set(session_key, ++this.clock);
  }

  release(session_key: string, level: ConversationUpdateLevel): ReleaseSessionRequest | null {
    const key = this.key(session_key, level);
    const subscription_id = this.subscriptions.get(key);
    if (!subscription_id) return null;
    const request = { session_key, subscription_id };
    this.subscriptions.delete(key);
    this.pending.delete(key);
    this.liveLeases.delete(request.subscription_id);
    this.clearUnownedRunning(session_key);
    this.runningRevision += 1;
    return request;
  }

  get(session_key: string, level: ConversationUpdateLevel = "all"): SessionReplica | null {
    const key = this.key(session_key, level);
    const replica = this.replicas.get(key);
    if (!replica) return null;
    this.replicas.delete(key); this.replicas.set(key, replica);
    return replica;
  }

  /** A neighbouring window has its own host interest. Its pushes can never
   * change the reading line until we explicitly adopt the whole replica. */
  createWindow() { return new SessionSubscriptions(this.prefix, this.delivery); }

  canKeepWindow(session_key: string, level: ConversationUpdateLevel, limit: number) {
    const key = this.key(session_key, level);
    const replica = this.replicas.get(key);
    return !!replica && this.subscriptions.get(key) === replica.subscription_id
      && this.hasLiveLease(replica) && replica.bytes <= limit;
  }

  exchangeWindow(other: SessionSubscriptions, session_key: string, level: ConversationUpdateLevel) {
    const key = this.key(session_key, level);
    const current = this.replicas.get(key);
    const next = other.replicas.get(key);
    if (other.delivery !== this.delivery || !current || !next || this.subscriptions.get(key) !== current.subscription_id
      || other.subscriptions.get(key) !== next.subscription_id
      || !this.hasLiveLease(current) || !other.hasLiveLease(next)
      || this.sourceGeneration(session_key) !== other.sourceGeneration(session_key)
      || this.isOlderRevision(session_key, next.source_revision)) return null;

    const outgoing = this.createWindow();
    outgoing.installWindow(key, level, current, this.liveLeases.get(current.subscription_id)!);
    this.liveLeases.delete(current.subscription_id);
    if (next.next_cursor && !current.next_cursor) {
      this.tailPreviews.set(session_key, this.assistantPreview(session_key));
    }
    this.installWindow(key, level, next, other.liveLeases.get(next.subscription_id)!);
    this.previewRevision += 1;
    this.runningRevision += 1;
    return { page: next, outgoing };
  }

  private installWindow(key: string, level: ConversationUpdateLevel, replica: SessionReplica, lease: LiveLease) {
    const { session_key, subscription_id } = replica;
    const page = replica;
    this.pending.delete(key);
    this.replicas.set(key, replica);
    this.subscriptions.set(key, subscription_id);
    this.liveLeases.set(subscription_id, lease);
    this.restoreScope(session_key, page.scope);
    this.observeSource(session_key, page, subscription_id);
    this.observeRunning(session_key, page);
    this.rememberCurrentModel(session_key, page);
    // Compare resources against the last visible items, never the detached
    // subscription's predecessor, which the reader may never have seen.
    this.transitions.set(page, { items: replica.items, level, moved: true, changed: new Set() });
  }

  /** Compare a push with the last accepted final messages before applying it. */
  newFinalCount(update: SessionUpdate): number {
    if (update.snapshot || update.level !== "final" || !Array.isArray(update.items)) return 0;
    const previous = this.replicas.get(this.key(update.session_key, "final"));
    let count = 0;
    for (const item of update.items) {
      if (item?.kind !== "assistant_message" || item.level !== "final" || item.summary?.phase !== "finished") continue;
      if (!previous?.semantic_order.positions.has(item.item_id)
        || previous.items.get(item.item_id)?.summary?.phase !== "finished") ++count;
    }
    return count;
  }

  /** Indexed attention can lag the source stream. Only a live replica owns
   * running state; retained display content alone must not mask the catalog. */
  liveRunning(session_key: string): boolean | undefined {
    const subscribed = (["messages", "steps", "all", "final"] as const).some((level) => {
      const key = this.key(session_key, level);
      const replica = this.replicas.get(key);
      return replica && !replica.next_cursor && this.subscriptions.get(key) === replica.subscription_id && this.hasLiveLease(replica);
    });
    return subscribed ? this.running.get(session_key) : undefined;
  }

  /** Retained cards remain useful while their source ownership is suspended. */
  suspendLive(ids: readonly string[] = this.subscriptionIds()) {
    const active = new Set(this.subscriptionIds());
    for (const id of ids) {
      if (!active.has(id)) continue;
      const lease = this.liveLeases.get(id);
      if (!lease?.suspended) {
        this.liveLeases.set(id, { expires_at: lease?.expires_at ?? 0, suspended: true });
        this.runningRevision += 1;
      }
    }
  }

  /** A renewal proves an existing interest is alive; it cannot recover a
   * suspended or expired baseline whose missing updates still need a read. */
  acknowledgeRenewal(ids: readonly string[]) {
    for (const replica of this.replicas.values()) {
      if (!ids.includes(replica.subscription_id) || !this.hasLiveLease(replica)) continue;
      this.liveLeases.set(replica.subscription_id, { expires_at: Date.now() + LIVE_LEASE_MS, suspended: false });
    }
  }

  requests(ids?: readonly string[]): OpenSessionRequest[] {
    return [...this.subscriptions].filter(([, id]) => !ids || ids.includes(id)).map(([key]) => {
      const [session_key, level] = JSON.parse(key) as [string, ConversationUpdateLevel];
      return this.request(session_key, level);
    });
  }

  /** Return exact release requests before the transport forgets their IDs. */
  takeEvictedSubscriptions(): ReleaseSessionRequest[] {
    const requests = this.evictedSubscriptions;
    this.evictedSubscriptions = [];
    return requests;
  }

  liveRecoveryRequests(): OpenSessionRequest[] {
    return this.requests().filter((request) => this.needsBaseline([request.subscription_id]));
  }

  needsBaseline(ids?: readonly string[]): boolean {
    return this.requests(ids).some((request) => {
      const replica = this.replicas.get(this.key(request.session_key, request.level));
      return !replica || replica.subscription_id !== request.subscription_id || !this.hasLiveLease(replica);
    });
  }

  sourceGeneration(session_key: string): string | undefined {
    return sourceGenerationFrom(this.sourceRevisions.get(session_key));
  }

  /** Source generations are opaque. A request begun before a replacement may
   * publish only if its response belongs to the source now accepted locally. */
  acceptsSnapshot(update: SessionUpdate, source_generation_at_request: string | undefined): boolean {
    if (this.isRetiredSource(update) || this.isOlderSource(update)) return false;
    const current = this.sourceGeneration(update.session_key);
    return current === source_generation_at_request || sourceGenerationFrom(update.state.source_revision) === current;
  }

  private hasLiveLease(replica: SessionReplica): boolean {
    const lease = this.liveLeases.get(replica.subscription_id);
    const current = this.sourceGeneration(replica.session_key);
    return !!lease && !lease.suspended && Date.now() < lease.expires_at
      && !replica.error && !replica.follow_error
      && (current === undefined || sourceGenerationFrom(replica.source_revision) === current);
  }

  private clearUnownedRunning(session_key: string) {
    if (![...this.replicas].some(([key, replica]) => JSON.parse(key)[0] === session_key
      && this.subscriptions.get(key) === replica.subscription_id && this.hasLiveLease(replica))) {
      this.running.delete(session_key);
    }
  }

  private isRetiredSource(update: SessionUpdate): boolean {
    const generation = sourceGenerationFrom(update.state.source_revision);
    return generation !== undefined
      && this.retiredGenerations.get(update.session_key)?.has(generation) === true;
  }

  private isOlderSource(update: SessionUpdate): boolean {
    return this.isOlderRevision(update.session_key, update.state.source_revision);
  }

  private isOlderRevision(session_key: string, after?: string): boolean {
    const before = this.sourceRevisions.get(session_key);
    if (!before || !after || sourceGenerationFrom(before) !== sourceGenerationFrom(after)) return false;
    const before_revision = before.slice(before.lastIndexOf(":") + 1), after_revision = after.slice(after.lastIndexOf(":") + 1);
    return /^\d+$/.test(before_revision) && /^\d+$/.test(after_revision) && BigInt(after_revision) < BigInt(before_revision);
  }

  private observeSource(session_key: string, page: SessionView, subscription_id: string) {
    const generation = sourceGenerationFrom(page.source_revision);
    if (generation === undefined) return;
    const previous = this.sourceGeneration(session_key);
    this.sourceRevisions.set(session_key, page.source_revision!);
    if (previous === generation) return;
    if (previous !== undefined) {
      const retired = this.retiredGenerations.get(session_key) ?? new Set<string>();
      retired.add(previous);
      this.retiredGenerations.set(session_key, retired);
      this.suspendLive(this.requests().filter((request) => request.session_key === session_key
        && request.subscription_id !== subscription_id).map((request) => request.subscription_id));
    }
    this.running.delete(session_key);
  }

  /** An active semantic replica is fresher than the independently indexed
   * compact stream. Retained/released timelines do not keep this authority. */
  liveAssistantPreview(session_key: string): string | null | undefined {
    const active = (["messages", "steps", "all"] as const).some((level) => {
      const key = this.key(session_key, level);
      const replica = this.replicas.get(key);
      return replica && this.subscriptions.get(key) === replica.subscription_id && this.hasLiveLease(replica);
    });
    if (!active) return undefined;
    return this.assistantPreview(session_key);
  }

  /** The engine publishes complete logical text even during streaming. */
  assistantPreview(session_key: string): string | null {
    const currentGeneration = this.sourceGeneration(session_key);
    const revision = (replica: SessionReplica) => {
      const value = replica.source_revision?.split(":").pop();
      return value && /^\d+$/.test(value) ? BigInt(value) : 0n;
    };
    const eligible = (["messages", "steps", "all", "final"] as const)
      .map((level) => ({ level, replica: this.replicas.get(this.key(session_key, level)) }))
      .filter((entry): entry is { level: "messages" | "steps" | "all" | "final"; replica: SessionReplica } => !!entry.replica
        && !entry.replica.next_cursor
        && (currentGeneration === undefined || sourceGenerationFrom(entry.replica.source_revision) === currentGeneration));
    const complete = eligible.filter(({ level }) => level !== "final")
      .sort((left, right) => revision(left.replica) < revision(right.replica) ? 1 : revision(left.replica) > revision(right.replica) ? -1 : 0)[0];
    // A newer full semantic page can remove a message. Older, filtered final
    // replicas must not resurrect it; newer final updates can still contribute.
    const replicas = eligible.filter((entry) => entry === complete || (entry.level === "final"
      && (!complete || revision(entry.replica) > revision(complete.replica))));
    if (eligible.length === 0) return this.tailPreviews.get(session_key) ?? null;
    let preview: string | null = null;
    let position = -1;
    for (const { replica } of replicas) {
      // The wire order covers folded replies and survives prepending history.
      for (let i = replica.semantic_order.ids.size - 1; i >= 0; --i) {
        const event = replica.items.get(replica.semantic_order.ids.get(i)!)?.summary;
        if (!event || event.type !== "message" || event.role !== "assistant" || event.is_hidden) continue;
        const line = previewLine(event);
        if (!line) continue;
        const slot = event.event_key.match(/(?:^|\.)event\.v1\.([0-9a-f]+)$/);
        const sourcePosition = slot ? Number.parseInt(slot[1], 16) : i;
        if (sourcePosition >= position) { position = sourcePosition; preview = line; }
        break;
      }
    }
    return preview;
  }

  private observeRunning(session_key: string, page: SessionView) {
    if (page.is_running === undefined) return;
    this.runningRevision += 1;
    this.running.set(session_key, page.is_running);
  }

  private currentResourceReplicas(session_key: string, levels: ConversationUpdateLevel[]): SessionReplica[] {
    const source = this.sourceRevisions.get(session_key);
    return levels.flatMap((level) => {
      const key = this.key(session_key, level);
      const replica = this.replicas.get(key);
      if (!replica || (source && replica.source_revision && source !== replica.source_revision)) return [];
      return [{ replica, active: this.subscriptions.get(key) === replica.subscription_id }];
    }).sort((left, right) => Number(right.active) - Number(left.active)).map(({ replica }) => replica);
  }

  detail(session_key: string, event_key: string) {
    return this.currentResourceReplicas(session_key, ["all", "steps"])
      .map((replica) => replica.items.get(`detail:${event_key}`)?.detail).find((detail) => !!detail)
      ?? this.resources.detail(session_key, "tool", event_key);
  }

  /** React can still be finishing the previous commit when a live update
   * removes a work row. Only an active, current delivery can rule it out. */
  supersededWork(session_key: string, level: ConversationUpdateLevel, trajectory_key: string): boolean {
    if (level !== "steps" && level !== "all") return false;
    const key = this.key(session_key, level);
    const replica = this.replicas.get(key);
    return !!replica && this.subscriptions.get(key) === replica.subscription_id
      && this.hasLiveLease(replica) && !replica.items.has(trajectory_key);
  }

  activityGroupForEvent(session_key: string, event_key: string): string | null {
    for (const replica of this.currentResourceReplicas(session_key, ["all", "steps"])) {
      for (const item of replica.items.values()) {
        if (item.summary?.type === "activity_group" && item.summary.child_keys?.includes(event_key)) return item.item_id;
      }
    }
    return null;
  }

  sourceEvents(session_key: string) {
    const replica = this.replicas.get(this.key(session_key, "all"));
    return replica?.event_order.ids.map((id) => replica.items.get(id)!.event!).toArray() ?? [];
  }

  invalidate(session_key?: string) {
    this.runningRevision += 1;
    this.previewRevision += 1;
    const owners = session_key ? [session_key] : [...new Set([
      ...this.running.keys(), ...this.tailPreviews.keys(), ...this.models.keys(), ...this.acceptedSources.keys(),
      ...this.access.keys(), ...[...this.subscriptions.keys(), ...this.replicas.keys(), ...this.pending.keys()].map((key) => JSON.parse(key)[0] as string),
    ])];
    this.suspendLive(this.requests().filter((request) => owners.includes(request.session_key)).map((request) => request.subscription_id));
    for (const owner of owners) {
      this.running.delete(owner);
      this.tailPreviews.delete(owner);
      this.models.delete(owner);
      for (const key of this.acceptedItems.keys()) if (JSON.parse(key)[0] === owner) this.acceptedItems.delete(key);
      this.acceptedSources.delete(owner);
      this.resources.remove(owner);
    }
    for (const map of [this.replicas, this.pending]) {
      for (const key of map.keys()) if (owners.includes(JSON.parse(key)[0])) map.delete(key);
    }
  }

  commit(session_key: string, page: SessionView): ReadonlySet<string> | null {
    const applied = this.transitions.get(page);
    if (!applied) return null;
    const { items, base, resource_delta, level } = applied;
    const acceptedKey = this.key(session_key, level);
    const previous = this.acceptedItems.get(acceptedKey);
    if (applied.moved || (previous && previous.size > items.size)) {
      this.resources.retain(session_key, (id) => items.has(id));
      // A released level can no longer serve details from the previous
      // window. Keep its proof only while the two levels cover the same rows.
      for (const [key, other] of this.replicas) {
        if (key === acceptedKey || other.session_key !== session_key
          || other.scope?.window_cursor === page.scope?.window_cursor || this.subscriptions.has(key)) continue;
        this.replicas.delete(key);
        this.acceptedItems.delete(key);
      }
    }
    const changed = !previous || previous === items ? new Set<string>()
      : previous === base ? new Set(applied.changed) : changedResources(previous, items);
    // Only the transition to this page needs its predecessor. In All that
    // predecessor can contain the complete payloads of evicted turns.
    applied.base = undefined;
    applied.moved = false;
    const previousSource = this.acceptedSources.get(session_key);
    if (page.source_revision) {
      if (previousSource && previousSource !== page.source_revision) {
        // A suspended tab can skip arbitrarily many revisions. Only trust
        // targeted invalidation when it starts at the committed source.
        const keys = resource_delta?.base_source_revision === previousSource && Array.isArray(resource_delta.invalidated_keys)
          ? resource_delta.invalidated_keys : this.resources.payloadKeys(session_key);
        for (const key of keys) changed.add(key);
      }
      this.acceptedSources.set(session_key, page.source_revision);
    }
    for (const key of changed) this.resources.invalidate(session_key, key);
    this.acceptedItems.set(acceptedKey, items);
    return changed;
  }

  stale(update: SessionUpdate): boolean {
    if (this.isRetiredSource(update) || this.isOlderSource(update)) return true;
    if (!update.generation || !validRevision(update.revision)) return false;
    const previous = this.replicas.get(this.key(update.session_key, update.level));
    return previous?.generation === update.generation && (previous.revision.length > update.revision.length
      || (previous.revision.length === update.revision.length && previous.revision > update.revision)
      || (previous.revision === update.revision && previous.state_hash === update.state_hash));
  }

  accepts(update: Pick<SessionUpdate, "session_key" | "subscription_id" | "level">): boolean {
    return this.subscriptions.get(this.key(update.session_key, update.level)) === update.subscription_id;
  }

  queuePush(update: SessionUpdate) {
    const key = this.key(update.session_key, update.level);
    const queued = this.pending.get(key) ?? [];
    queued.push(update);
    this.pending.set(key, queued.slice(-32));
  }

  private drainPending(key: string): SessionReplica | null {
    const queued = this.pending.get(key) ?? [];
    this.pending.delete(key);
    for (const push of queued) this.apply(push);
    return this.replicas.get(key) ?? null;
  }

  apply(update: SessionUpdate, leaseAcknowledged = false): SessionReplica | null {
    const key = this.key(update.session_key, update.level);
    if (!this.accepts(update) || this.isRetiredSource(update) || this.isOlderSource(update)) return null;
    if ((update.state.scope?.message_delivery ?? "streaming") !== this.delivery) return null;
    const current_source = this.sourceGeneration(update.session_key);
    const next_source = sourceGenerationFrom(update.state.source_revision);
    if (!leaseAcknowledged && current_source !== undefined
      && next_source !== undefined && next_source !== current_source) {
      // Opaque generations have no ordering. A queued frame can describe an
      // unseen older source, so only an acknowledged backward baseline may
      // replace the accepted source; keep the current cards until it arrives.
      this.suspendLive([update.subscription_id]);
      return null;
    }
    const previous = this.replicas.get(key);
    if (!update.generation || !validRevision(update.revision) || !Array.isArray(update.items)
      || !Array.isArray(update.removed_items) || (update.groups != null && !Array.isArray(update.groups))) {
      this.dropReplica(key, update.session_key);
      return null;
    }
    if (previous?.generation === update.generation
      && (previous.revision.length > update.revision.length
        || (previous.revision.length === update.revision.length && previous.revision > update.revision))) return previous;
    const sameRevision = previous?.generation === update.generation && previous.revision === update.revision;
    if (!validStateHash(update.state_hash)
      || (update.snapshot && (update.base_revision !== null || update.removed_items.length > 0))
      || (update.snapshot ? update.base_state_hash !== null : !validStateHash(update.base_state_hash))
      || (sameRevision && previous.state_hash !== update.state_hash && !(leaseAcknowledged && update.snapshot))) {
      this.dropReplica(key, update.session_key);
      return null;
    }
    if (!update.snapshot && sameRevision) {
      if (!leaseAcknowledged) return previous;
      if (update.base_revision !== previous.revision || update.base_state_hash !== previous.state_hash
        || update.order_edits != null || update.item_order != null || update.semantic_order != null || update.event_order != null
        || update.items.length || update.groups?.length || update.removed_items.length) {
        this.dropReplica(key, update.session_key);
        return null;
      }
      // An unchanged open confirms the exact retained projection. Keep its
      // rows and resource references and transfer live authority to the new ID.
      previous.subscription_id = update.subscription_id;
      if (!previous.error && !previous.follow_error) {
        this.liveLeases.set(update.subscription_id, { expires_at: Date.now() + LIVE_LEASE_MS, suspended: false });
        this.observeSource(update.session_key, previous, update.subscription_id);
        this.observeRunning(update.session_key, previous);
      }
      return this.drainPending(key);
    }
    if (!update.snapshot && !previous) {
      if (!leaseAcknowledged) this.queuePush(update);
      return null;
    }
    if (!update.snapshot && (!previous || previous.generation !== update.generation
      || previous.revision !== update.base_revision || previous.state_hash !== update.base_state_hash
      || BigInt(previous.revision) + 1n !== BigInt(update.revision))) {
      this.dropReplica(key, update.session_key);
      return null;
    }
    const next = projectSession(update, previous);
    if (!next) { this.dropReplica(key, update.session_key); return null; }
    const { replica: page, changed } = next;
    if (page.next_cursor && previous && !previous.next_cursor) {
      this.tailPreviews.set(update.session_key, this.assistantPreview(update.session_key));
    }
    if (update.state.scope) {
      const pendingScope = this.scopes.get(update.session_key);
      this.scopes.set(update.session_key, { ...update.state.scope,
        group_keys: update.snapshot && previous && previous.generation !== update.generation
          ? update.state.scope.group_keys : recentGroups(update.state.scope.group_keys, pendingScope?.group_keys ?? []),
      });
    }
    if (page.error || page.follow_error) {
      this.suspendLive(this.requests().filter((request) => request.session_key === update.session_key).map((request) => request.subscription_id));
    } else {
      const lease = this.liveLeases.get(update.subscription_id);
      const baseline = leaseAcknowledged || (update.snapshot && !lease);
      if (baseline || lease && !lease.suspended && Date.now() < lease.expires_at) {
        this.observeSource(update.session_key, page, update.subscription_id);
        this.observeRunning(update.session_key, page);
      }
      if (baseline) {
        this.liveLeases.set(update.subscription_id, { expires_at: Date.now() + LIVE_LEASE_MS, suspended: false });
      }
    }
    this.previewRevision += 1;
    if (!page.error && !page.follow_error) this.rememberCurrentModel(update.session_key, page);
    this.transitions.set(page, { items: page.items, base: previous?.items,
      moved: previous?.scope?.window_cursor !== page.scope?.window_cursor
        || !!previous && previous.scope?.turn_key !== page.scope?.turn_key,
      level: update.level, changed, resource_delta: update.snapshot ? undefined : update.resource_delta });
    this.replicas.delete(key);
    this.replicas.set(key, page);
    if ((update.snapshot || leaseAcknowledged) && this.pending.has(key)) return this.drainPending(key);
    const sessions = () => new Set([...this.replicas.keys()].map((key) => JSON.parse(key)[0] as string));
    while (sessions().size > 8 || [...this.replicas.values()].reduce((size, replica) => size + replica.bytes, 0) > 64 * 1024 * 1024) {
      const oldest = [...sessions()].filter((session) => session !== this.selected)
        .sort((left, right) => (this.access.get(left) ?? 0) - (this.access.get(right) ?? 0))[0];
      if (!oldest) break;
      for (const key of new Set([...this.replicas.keys(), ...this.subscriptions.keys(), ...this.pending.keys()])) if (JSON.parse(key)[0] === oldest) {
        const [, level] = JSON.parse(key) as [string, ConversationUpdateLevel];
        const release = this.release(oldest, level);
        if (release) this.evictedSubscriptions.push(release);
        this.replicas.delete(key); this.pending.delete(key);
      }
      this.access.delete(oldest);
      this.scopes.delete(oldest);
      this.resources.remove(oldest);
      for (const key of this.acceptedItems.keys()) if (JSON.parse(key)[0] === oldest) this.acceptedItems.delete(key);
      this.acceptedSources.delete(oldest);
      this.running.delete(oldest);
      this.sourceRevisions.delete(oldest);
      this.retiredGenerations.delete(oldest);
      this.tailPreviews.delete(oldest);
      this.models.delete(oldest);
    }
    return page;
  }

  private dropReplica(key: string, session_key: string) {
    const id = this.subscriptions.get(key);
    if (id) this.suspendLive([id]);
    this.replicas.delete(key);
    this.pending.delete(key);
    this.resources.invalidate(session_key);
    this.clearUnownedRunning(session_key);
    this.runningRevision += 1;
  }
}
