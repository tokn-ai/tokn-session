import { captureTransport, type CommandInvoker, type EventSubscriber } from "./transport";
import { SessionDisplayCache } from "./sessionDisplayCache";
import { ReadingWindows } from "./readingWindows";
import { WorkGroupReads } from "./workGroupReads";
import { useBackgroundUpdates } from "./useBackgroundUpdates";
import type { ExpandedActivityState } from "./types";
import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import { loadReadingWindow, matchesReadingAnchor, readReadingPosition, readingEventKey } from "./readingPosition";
import { refreshEventWindow, loadCompleteTrajectory } from "./liveEvents";
import { SessionLists } from "./sessionLists";
import { matchesSessionActivity } from "./sessionActivity";
import { compareActivity, compareProjects, compareSessionChildren } from "./sidebarOrder";
import { useViewerPreferences } from "./viewerPreferences";
import { useSessionView } from "./useSessionView";
import {
  acknowledgeSessionAttention as apiAcknowledgeSessionAttention,
  getSessionIndexProgress as apiGetSessionIndexProgress,
  listenForSessionIndexChanges as apiListenForSessionIndexChanges,
  listenForSessionIndexProgress as apiListenForSessionIndexProgress,
  listenForRelayChanges as apiListenForRelayChanges,
  listenForTransportReconnect as apiListenForTransportReconnect,
  listenForSessionUpdates as apiListenForSessionUpdates,
  listenForSessionNotifications as apiListenForSessionNotifications,
  listenForSubscriptionLoss as apiListenForSubscriptionLoss,
  openSession as apiOpenSession,
  releaseSession as apiReleaseSession,
  loadToolDetails as apiLoadToolDetails,
  inspectSessionEvent as apiInspectSessionEvent,
  renewSessionSubscriptions as apiRenewSessionSubscriptions,
  loadTrajectoryEventPage as apiLoadTrajectoryEventPage,
  retrySessionIndex as apiRequestSessionIndexRetry,
} from "./tauri";
import {
  SESSION_PAGE_SIZE,
  errorMessage,
  eventButtonId,
  findKnownSession,
  isVisiblePrompt,
  mergeSessions,
  preserveEventSelection,
  preserveSessionSelection,
  workingTrajectoryEvent,
} from "./state";
import {
  PROVIDERS,
  type ConversationUpdateLevel,
  type EventDetail,
  type EventSummary,
  type OutstandingQuestion,
  type SessionActivityFilter,
  type SessionChildrenState,
  type SessionHistoryStatus,
  type SessionIndexProgress,
  type SessionSummary,
  type SessionOrder,
  type SourceError,
  type TrajectoryEventPageResponse,
  type TrajectoryEventPageState,
  type ViewerProvider,
} from "./types";

function useDebouncedValue<T>(value: T, delayMs: number): T {
  const [debounced, setDebounced] = useState(value);
  useEffect(() => {
    const timeout = window.setTimeout(() => setDebounced(value), delayMs);
    return () => window.clearTimeout(timeout);
  }, [delayMs, value]);
  return debounced;
}

const DETAIL_CACHE_LIMIT = 50;
// Legacy transport chunk size; it never limits a displayed activity group.
const TRAJECTORY_TRANSPORT_PAGE_SIZE = 40;
const INPUT_REFRESH_DELAYS_MS = [1_000, 3_000, 8_000, 20_000];

function compareDecimalRevisions(left: string, right: string): number {
  const normalizedLeft = left.replace(/^0+(?=\d)/, "");
  const normalizedRight = right.replace(/^0+(?=\d)/, "");
  if (normalizedLeft.length !== normalizedRight.length) {
    return normalizedLeft.length < normalizedRight.length ? -1 : 1;
  }
  if (normalizedLeft === normalizedRight) {
    return 0;
  }
  return normalizedLeft < normalizedRight ? -1 : 1;
}

function readCachedDetail(cache: Map<string, EventDetail>, key: string): EventDetail | null {
  const detail = cache.get(key) ?? null;
  if (detail) {
    cache.delete(key);
    cache.set(key, detail);
  }
  return detail;
}

function writeCachedDetail(cache: Map<string, EventDetail>, key: string, detail: EventDetail) {
  cache.delete(key);
  cache.set(key, detail);
  while (cache.size > DETAIL_CACHE_LIMIT) {
    const oldestKey = cache.keys().next().value as string | undefined;
    if (!oldestKey) {
      break;
    }
    cache.delete(oldestKey);
  }
}

function expandedEventNeedsDetail(event: EventSummary | null | undefined): boolean {
  if (!event || event.is_hidden) {
    return false;
  }
  if (event.type === "tool_call" || event.type === "question_request" || event.type === "question_reply") {
    return true;
  }
  if (event.type === "compaction") {
    return event.compaction?.has_summary === true;
  }
  if (event.type === "agent_activity") {
    return event.agent_activity?.communication?.has_text === true;
  }
  return event.type === "reasoning"
    && event.reasoning !== null
    && !event.reasoning.is_redacted
    && (event.reasoning.has_summary || event.reasoning.has_text);
}

function emptyTrajectoryEventPageState(): TrajectoryEventPageState {
  return {
    events: [],
    total_events: null,
    has_loaded: false,
    is_loading: false,
    error: null,
  };
}

function trajectoryRequestKey(sessionKey: string, trajectoryKey: string): string {
  return `${sessionKey}\u0000${trajectoryKey}`;
}

interface ExpandedTrajectoryEvent {
  trajectory_key: string;
  event_key: string;
}

/**
 * A newest-page response that has been accepted by the request-generation
 * guard. It is kept in React state so the acknowledgement effect runs only
 * after the same render commits the corresponding timeline page.
 */
interface AcceptedInitialEventPage {
  sessionKey: string;
  requestId: number;
  attentionRevision: string;
}

class SupersededSessionOpen extends Error {}

function pageCursors(page?: import("./types").EventPageResponse | null) {
  return {
    olderCursor: page?.previous_cursor ?? null,
    newerCursor: page?.next_cursor ?? null,
    windowCursor: page?.scope?.window_cursor ?? undefined,
  };
}

export function useViewerState(visible = true) {
  const [transport] = useState(captureTransport);
  const mounted = useRef(true);
  const readerLifetime = useRef(0);
  const ensureReaderCurrent = useCallback((epoch: number) => {
    if (!mounted.current || readerLifetime.current !== epoch) throw new Error("Machine disconnected");
  }, []);
  const send: CommandInvoker = useCallback(async <T,>(command: string, payload?: Record<string, unknown>) => {
    const epoch = readerLifetime.current;
    ensureReaderCurrent(epoch);
    const response = await transport.invoke<T>(command, payload);
    ensureReaderCurrent(epoch);
    return response;
  }, [ensureReaderCurrent, transport]);
  const subscribe: EventSubscriber = useCallback(async <T,>(event: string, handler: (event: { payload: T }) => void) => {
    const epoch = readerLifetime.current;
    ensureReaderCurrent(epoch);
    const stop = await transport.listen<T>(event, (event) => {
      if (mounted.current && readerLifetime.current === epoch) handler(event);
    });
    if (!mounted.current || readerLifetime.current !== epoch) {
      stop();
      throw new Error("Machine disconnected");
    }
    return stop;
  }, [ensureReaderCurrent, transport]);
  // Bind requests and listeners to the machine selected by this viewer.
  const {
    acknowledgeSessionAttention, getSessionIndexProgress,
    openSession, releaseSession, loadTrajectoryEventPage, requestSessionIndexRetry,
    loadToolDetails, inspectSessionEvent, renewSessionSubscriptions,
    listenForSessionIndexChanges, listenForSessionIndexProgress, listenForRelayChanges,
    listenForTransportReconnect, listenForSessionUpdates, listenForSessionNotifications, listenForSubscriptionLoss,
  } = useMemo(() => ({
    acknowledgeSessionAttention: (request: Parameters<typeof apiAcknowledgeSessionAttention>[0]) => apiAcknowledgeSessionAttention(request, send),
    getSessionIndexProgress: () => apiGetSessionIndexProgress(send),
    openSession: (request: Parameters<typeof apiOpenSession>[0]) => apiOpenSession(request, send),
    releaseSession: (request: Parameters<typeof apiReleaseSession>[0]) => apiReleaseSession(request, send),
    loadToolDetails: (request: Parameters<typeof apiLoadToolDetails>[0]) => apiLoadToolDetails(request, send),
    inspectSessionEvent: (request: Parameters<typeof apiInspectSessionEvent>[0]) => apiInspectSessionEvent(request, send),
    renewSessionSubscriptions: (ids: Parameters<typeof apiRenewSessionSubscriptions>[0]) => apiRenewSessionSubscriptions(ids, send),
    loadTrajectoryEventPage: (request: Parameters<typeof apiLoadTrajectoryEventPage>[0]) => apiLoadTrajectoryEventPage(request, send),
    requestSessionIndexRetry: () => apiRequestSessionIndexRetry(send),
    listenForSessionIndexChanges: (handler: Parameters<typeof apiListenForSessionIndexChanges>[0]) => apiListenForSessionIndexChanges(handler, subscribe),
    listenForSessionIndexProgress: (handler: Parameters<typeof apiListenForSessionIndexProgress>[0]) => apiListenForSessionIndexProgress(handler, subscribe),
    listenForRelayChanges: (handler: Parameters<typeof apiListenForRelayChanges>[0]) => apiListenForRelayChanges(handler, subscribe),
    listenForTransportReconnect: (handler: Parameters<typeof apiListenForTransportReconnect>[0]) => apiListenForTransportReconnect(handler, subscribe),
    listenForSessionUpdates: (handler: Parameters<typeof apiListenForSessionUpdates>[0]) => apiListenForSessionUpdates(handler, subscribe),
    listenForSessionNotifications: (handler: Parameters<typeof apiListenForSessionNotifications>[0]) => apiListenForSessionNotifications(handler, subscribe),
    listenForSubscriptionLoss: (handler: Parameters<typeof apiListenForSubscriptionLoss>[0]) => apiListenForSubscriptionLoss(handler, subscribe),
  }), [send, subscribe]);
  const { preferences, updatePreferences } = useViewerPreferences();
  const sessionOrder = preferences.sidebar_order;
  const sessionOrderRef = useRef(sessionOrder);
  const [search, setSearchValue] = useState("");
  const debouncedSearch = useDebouncedValue(search.trim(), 180);
  const [activityFilter, setActivityFilter] = useState<SessionActivityFilter>("all");
  const [enabledProviders, setEnabledProviders] = useState<Set<ViewerProvider>>(
    () => new Set(PROVIDERS),
  );
  const providerKey = PROVIDERS.filter((provider) => enabledProviders.has(provider)).join(",");
  const sessionQuery = useMemo(() => ({
    order: sessionOrder,
    providers: PROVIDERS.filter((provider) => enabledProviders.has(provider)),
    search: debouncedSearch || undefined,
    activity: activityFilter,
  }), [activityFilter, debouncedSearch, enabledProviders, sessionOrder]);

  const lists = useMemo(() => new SessionLists(send, transport.release, transport.subscription_prefix), [send, transport]);
  const previousListRows = useRef(new Map<string | null, SessionSummary[]>());
  const [sessions, setSessions] = useState<SessionSummary[]>([]);
  const [sessionChildren, setSessionChildren] = useState<Map<string, SessionChildrenState>>(
    () => new Map(),
  );
  const backgroundSessionKeys = useMemo(() => [...sessions.map((row) => row.session_key),
    ...[...sessionChildren.values()].flatMap((page) => page.sessions.map((row) => row.session_key))], [sessions, sessionChildren]);
  const backgroundUpdates = useBackgroundUpdates(send, subscribe, transport.release, backgroundSessionKeys, transport.subscription_prefix);
  const sessionChildrenRef = useRef<Map<string, SessionChildrenState>>(new Map());
  const sessionChildrenGeneration = useRef(0);
  const sessionChildRequests = useRef(new Map<string, number>());
  const nextChildRequest = useRef(0);
  const conversationUpdateLevel = preferences.conversation_update_level;
  const conversationUpdateLevelRef = useRef(conversationUpdateLevel);
  const projectionEpoch = useRef(0);
  const [selectedSessionKey, setSelectedSessionKey] = useState<string | null>(null);
  const selectedSessionKeyRef = useRef<string | null>(null);
  // A verified communication sender can be outside the loaded sidebar pages.
  // Keep its selected metadata without asserting any new parent/child edge.
  const [selectedSessionMetadata, setSelectedSessionMetadata] = useState<SessionSummary | null>(null);
  const [sessionsLoading, setSessionsLoading] = useState(true);
  const [sessionsLoadingMore, setSessionsLoadingMore] = useState(false);
  const [sessionsError, setSessionsError] = useState<string | null>(null);
  const [sourceErrors, setSourceErrors] = useState<SourceError[]>([]);
  const [pendingProviders, setPendingProviders] = useState<ViewerProvider[]>([]);
  const [sessionsCursor, setSessionsCursor] = useState<string | null>(null);
  const [sessionsAttempt, setSessionsAttempt] = useState(0);
  const sessionsRequest = useRef(0);
  const sessionListInFlight = useRef<number | null>(null);
  const createdSelectionRevision = useRef(0);
  const previousSessionFilter = useRef<{ scope: string; activity: SessionActivityFilter } | null>(null);
  const [sessionIndexListenerReady, setSessionIndexListenerReady] = useState(false);
  const [sessionIndexProgress, setSessionIndexProgress] = useState<SessionIndexProgress | null>(null);
  const [sessionIndexProgressLoading, setSessionIndexProgressLoading] = useState(true);
  const [sessionIndexProgressError, setSessionIndexProgressError] = useState<string | null>(null);
  const [sessionIndexRetrying, setSessionIndexRetrying] = useState(false);
  const sessionIndexProgressRevision = useRef<string | null>(null);
  const sessionIndexConnectionEpoch = useRef(0);
  const sessionIndexRetryInFlight = useRef(false);

  const finishSessionListRequest = useCallback((requestId: number) => {
    if (sessionListInFlight.current !== requestId) return;
    sessionListInFlight.current = null;
  }, []);

  const [events, setEvents] = useState<EventSummary[]>([]);
  const [outstandingQuestions, setOutstandingQuestions] = useState<OutstandingQuestion[]>([]);
  const [pageQuestionAttention, setPageQuestionAttention] = useState<SessionSummary["question_attention"]>(undefined);
  const [questionNavigation, setQuestionNavigation] = useState<{ event_key: string; revision: number } | null>(null);
  const pendingQuestion = useRef<{ session_key: string; event_key?: string } | null>(null);
  const [initialPageSessionKey, setInitialPageSessionKey] = useState<string | null>(null);
  const [selectedEventKey, setSelectedEventKey] = useState<string | null>(null);
  const selectedEventKeyRef = useRef<string | null>(null);
  const [eventsLoading, setEventsLoading] = useState(false);
  const [olderLoading, setOlderLoading] = useState(false);
  const [newerLoading, setNewerLoading] = useState(false);
  const [eventsError, setEventsError] = useState<string | null>(null);
  const [followError, setFollowError] = useState<string | null>(null);
  const [{ olderCursor, newerCursor, windowCursor }, setCursors] = useState(() => pageCursors(null));
  const [totalEvents, setTotalEvents] = useState<number | null>(null);
  const [historyStatus, setHistoryStatus] = useState<SessionHistoryStatus | null>(null);
  const [eventsAttempt, setEventsAttempt] = useState(0);
  const eventsRequest = useRef(0);
  const followingLive = useRef(true);
  const [isFollowingLive, setIsFollowingLive] = useState(true);
  const pendingLiveReset = useRef(false);
  const uncommittedLiveReset = useRef(false);
  const liveRefresh = useRef(false);
  const eventRead = useRef<"refresh" | "paging" | null>(null);
  const [pendingMove, setPendingMove] = useState<{ epoch: number; earlier: boolean } | null>(null);
  const queuedRefresh = useRef<"hint" | "refresh" | null>(null);
  const inputRefreshTimers = useRef<number[]>([]);
  const eventsRef = useRef<EventSummary[]>([]);
  eventsRef.current = events;
  const [pendingLiveActivity, setPendingLiveActivity] = useState(false);
  const [acceptedInitialEventPage, setAcceptedInitialEventPage] = useState<
    AcceptedInitialEventPage | null
  >(null);
  const acknowledgedInitialPageRequest = useRef<number | null>(null);
  const [trajectoryPages, setTrajectoryPages] = useState<
    Map<string, Map<string, TrajectoryEventPageState>>
  >(() => new Map());
  const trajectoryPagesRef = useRef<Map<string, Map<string, TrajectoryEventPageState>>>(
    new Map(),
  );
  const trajectoryPageGeneration = useRef(0);
  const trajectoryPageRequests = useRef(new Map<string, symbol>());

  const [inspectorOpen, setInspectorOpen] = useState(false);
  // Navigating saves the committed disclosure state. Opening the inspector
  // must not replace the navigation callback on every conversation row.
  const inspectorOpenRef = useRef(inspectorOpen);
  useLayoutEffect(() => { inspectorOpenRef.current = inspectorOpen; }, [inspectorOpen]);
  const inspectorTriggerRef = useRef<HTMLElement | null>(null);
  const [mobileSidebarOpen, setMobileSidebarOpen] = useState(false);
  const [detail, setDetail] = useState<EventDetail | null>(null);
  const [detailOwnerKey, setDetailOwnerKey] = useState<string | null>(null);
  const detailOwnerKeyRef = useRef<string | null>(null);
  const [detailLoading, setDetailLoading] = useState(false);
  const [detailError, setDetailError] = useState<string | null>(null);
  const [detailAttempt, setDetailAttempt] = useState(0);
  const detailRequest = useRef(0);
  const detailCache = useRef(new Map<string, EventDetail>());
  const displayCache = useRef(new SessionDisplayCache(transport.subscription_prefix));
  const windows = useMemo(() => new ReadingWindows(displayCache.current, openSession, releaseSession), [openSession, releaseSession]);
  const pushedPage = useRef<import("./types").EventPageResponse | null>(null);
  const semanticLive = useRef(new Set<string>());
  const finishEventRead = useCallback((sessionKey: string) => {
    eventRead.current = null;
    const refresh = queuedRefresh.current;
    queuedRefresh.current = null;
    // Opening a source can itself produce Relay and index hints. A healthy live
    // subscription covers that revision and buffers concurrent pushes.
    // A disconnected reader still needs the queued read.
    if (!refresh || (refresh === "hint" && semanticLive.current.has(sessionKey))) return;
    liveRefresh.current = true;
    setPendingLiveActivity(!followingLive.current);
    setEventsAttempt((attempt) => attempt + 1);
  }, []);
  const sessionUpdatesReady = useRef<Promise<void> | null>(null);
  const onSessionUpdate = useRef<(update: import("./types").SessionUpdate, lease_acknowledged?: boolean) => void>(() => {});
  const [subscriptionRevision, setSubscriptionRevision] = useState(0);
  const openingSubscriptions = useRef(new Map<string, symbol>());
  const subscriptionRecovery = useRef(new Map<string, Promise<void>>());
  const snapshotSources = useRef(new WeakMap<import("./types").SessionUpdate, string | undefined>());
  const subscriptionRenewal = useRef(false);
  const suspendSubscriptions = useCallback((ids?: readonly string[]) => {
    if (!mounted.current) return;
    const lostTail = windows.clear(ids);
    const requests = displayCache.current.requests(ids);
    if (!requests.length && !lostTail) return;
    displayCache.current.suspendLive(ids);
    for (const request of requests) semanticLive.current.delete(request.session_key);
    setSubscriptionRevision((revision) => revision + 1);
  }, [windows]);
  const loadAcknowledgedUpdate = useCallback(async (request: import("./types").OpenSessionRequest) => {
    const epoch = readerLifetime.current;
    const opening = Symbol();
    openingSubscriptions.current.set(request.subscription_id, opening);
    try {
      await sessionUpdatesReady.current;
      ensureReaderCurrent(epoch);
      if (openingSubscriptions.current.get(request.subscription_id) !== opening || !displayCache.current.accepts(request)) {
        throw new SupersededSessionOpen("Session open was superseded");
      }
      // Concurrent delivery levels can return an older generation after a
      // newer baseline is accepted. Retry from the current source instead of
      // letting an opaque, previously unseen generation replace it.
      for (let attempt = 0; attempt < 2; attempt++) {
        const source_generation = displayCache.current.sourceGeneration(request.session_key);
        const update = await openSession(request);
        ensureReaderCurrent(epoch);
        if (openingSubscriptions.current.get(request.subscription_id) !== opening) throw new SupersededSessionOpen("Session open was superseded");
        if (displayCache.current.acceptsSnapshot(update, source_generation)) {
          snapshotSources.current.set(update, source_generation);
          return update;
        }
      }
      throw new Error("Session source changed during recovery; retry the snapshot");
    } catch (error) {
      if (openingSubscriptions.current.get(request.subscription_id) !== opening) throw new SupersededSessionOpen("Session open was superseded");
      if (!(error instanceof SupersededSessionOpen) && mounted.current && readerLifetime.current === epoch) {
        suspendSubscriptions([request.subscription_id]);
      }
      throw error;
    } finally {
      if (openingSubscriptions.current.get(request.subscription_id) === opening) openingSubscriptions.current.delete(request.subscription_id);
    }
  }, [ensureReaderCurrent, openSession, suspendSubscriptions]);
  const applyDisplayUpdate = useCallback((update: import("./types").SessionUpdate, lease_acknowledged = false) => {
    const page = displayCache.current.apply(update, lease_acknowledged);
    for (const release of displayCache.current.takeEvictedSubscriptions()) {
      semanticLive.current.delete(release.session_key);
      void releaseSession(release).catch(() => {});
    }
    return page;
  }, [releaseSession]);
  const recoverSubscriptions = useCallback(async (ids?: readonly string[]) => {
    const requests = ids ? displayCache.current.requests(ids) : displayCache.current.liveRecoveryRequests();
    await Promise.all(requests.map((request) => {
      const existing = subscriptionRecovery.current.get(request.subscription_id);
      if (existing) return existing;
      const pending = loadAcknowledgedUpdate(request)
        .then((update) => {
          // A cold read can recreate its interest after an earlier release.
          // Retire the exact old identity without touching its successor.
          if (!displayCache.current.accepts(update)) {
            return releaseSession(request);
          }
          onSessionUpdate.current(update, true);
        })
        .catch(() => { /* The retained page stays usable; the next heartbeat retries. */ })
        .finally(() => {
          if (subscriptionRecovery.current.get(request.subscription_id) === pending) subscriptionRecovery.current.delete(request.subscription_id);
        });
      subscriptionRecovery.current.set(request.subscription_id, pending);
      return pending;
    }));
  }, [loadAcknowledgedUpdate, releaseSession]);
  const groupReads = useRef(new WorkGroupReads());
  const loadWorkPage = useCallback(async (request: import("./types").LoadTrajectoryEventPageRequest) => {
    const epoch = readerLifetime.current;
    const selectionEpoch = projectionEpoch.current;
    let groupRequest: import("./types").OpenSessionRequest | undefined;
    const ensureGroupCurrent = () => {
      ensureReaderCurrent(epoch);
      if (projectionEpoch.current !== selectionEpoch) {
        if (groupRequest) void releaseSession(groupRequest).catch(() => {});
        throw new Error("Work group load was superseded");
      }
    };
    ensureGroupCurrent();
    if (displayCache.current.supersededWork(request.session_key, conversationUpdateLevelRef.current, request.trajectory_key)) {
      throw new SupersededSessionOpen("Work group changed before it was opened");
    }
    const cached = displayCache.current.trajectoryGroup(request.session_key, request.trajectory_key);
    if (cached) {
      displayCache.current.resources.set(request.session_key, "group", request.trajectory_key,
        { status: "complete", ...displayCache.current.coverageVersion(request.session_key) });
      return cached;
    }
    if (request.trajectory_key.startsWith("activity:")) {
      displayCache.current.resources.set(request.session_key, "group", request.trajectory_key, { status: "loading" });
      try {
        groupRequest = displayCache.current.request(request.session_key, "steps");
        const { subscription_id } = groupRequest;
        await groupReads.current.load(subscription_id, request.trajectory_key, async (keys) => {
          ensureGroupCurrent();
          if (!groupRequest || !displayCache.current.accepts(groupRequest)) {
            throw new SupersededSessionOpen("Work group load was superseded");
          }
          displayCache.current.includeGroups(request.session_key, keys);
          const update = await loadAcknowledgedUpdate(displayCache.current.request(request.session_key, "steps"));
          ensureGroupCurrent();
          if (!displayCache.current.acceptsSnapshot(update, snapshotSources.current.get(update))
            || !applyDisplayUpdate(update, true)) throw new Error("Work group changed. Try again.");
        });
        ensureGroupCurrent();
        const group = displayCache.current.trajectoryGroup(request.session_key, request.trajectory_key);
        if (!group) throw new Error("Work group is no longer available");
        displayCache.current.resources.set(request.session_key, "group", request.trajectory_key, { status: "complete", ...displayCache.current.coverageVersion(request.session_key) });
        return group;
      } catch (error: unknown) {
        ensureGroupCurrent();
        if (error instanceof SupersededSessionOpen) throw error;
        displayCache.current.resources.set(request.session_key, "group", request.trajectory_key, { status: "failed", error: errorMessage(error) });
        throw error;
      }
    }
    return loadTrajectoryEventPage(request);
  }, [applyDisplayUpdate, ensureReaderCurrent, loadAcknowledgedUpdate, loadTrajectoryEventPage, releaseSession]);
  const loadDisplayPage = useCallback(async ({ session_key, history_cursor }: import("./liveEvents").WindowRequest) => {
    const epoch = readerLifetime.current;
    const selectionEpoch = projectionEpoch.current;
    const level = conversationUpdateLevelRef.current;
    let deliveryRequest: import("./types").OpenSessionRequest | undefined;
    const ensureProjectionCurrent = () => {
      ensureReaderCurrent(epoch);
      if (projectionEpoch.current !== selectionEpoch) {
        // A slow backward read can register its old interest after the early
        // release. Retire that exact identity once its late response settles.
        if (deliveryRequest) void releaseSession(deliveryRequest).catch(() => {});
        throw new Error("Conversation level changed");
      }
    };
    ensureProjectionCurrent();
    const base = displayCache.current.request(session_key, level);
    // Scope changes commit with the acknowledged page. An interrupted move
    // leaves the original interest and its reading line intact.
    deliveryRequest = history_cursor ? { ...base, history_cursor, scope: {
      group_keys: [], ...base.scope, history: "retained",
    } } : base;
    const update = await loadAcknowledgedUpdate(deliveryRequest);
    ensureProjectionCurrent();
    if (!displayCache.current.acceptsSnapshot(update, snapshotSources.current.get(update))) {
      throw new Error("Session source changed before applying its snapshot; retry the page");
    }
    const page = applyDisplayUpdate(update, true);
    if (!page) throw new Error("Session updates changed; retry the snapshot");
    if (!update.state.error && !page.follow_error && !displayCache.current.needsBaseline([update.subscription_id])) semanticLive.current.add(session_key);
    return page;
  }, [applyDisplayUpdate, loadAcknowledgedUpdate, releaseSession]);

  const beginWindowRead = useCallback((session_key: string, mode: "initial" | "refresh") => {
    const preview = backgroundUpdates.cache.capture(session_key);
    const pushed = pushedPage.current;
    pushedPage.current = null;
    const page = mode === "refresh" && pushed
      ? Promise.resolve(pushed)
      : refreshEventWindow(session_key, loadDisplayPage);
    return { preview, page };
  }, [backgroundUpdates.cache, loadDisplayPage]);
  const initialRead = useRef<ReturnType<typeof beginWindowRead> | null>(null);

  const detailLoads = useRef(new Map<string, Promise<EventDetail>>());
  const detailGeneration = useRef(0);
  const [detailRevision, setDetailRevision] = useState(0);
  const [expandedEventKey, setExpandedEventKey] = useState<string | null>(null);
  const expandedEventKeyRef = useRef<string | null>(null);
  const manualExpansion = useRef(false);
  const expansionRevision = useRef(0);
  const workingTrajectory = useRef<string | null>(null);
  const [expandedDetail, setExpandedDetail] = useState<EventDetail | null>(null);
  const [expandedDetailOwnerKey, setExpandedDetailOwnerKey] = useState<string | null>(null);
  const expandedDetailOwnerKeyRef = useRef<string | null>(null);
  const [expandedDetailLoading, setExpandedDetailLoading] = useState(false);
  const [expandedDetailError, setExpandedDetailError] = useState<string | null>(null);
  const [expandedDetailAttempt, setExpandedDetailAttempt] = useState(0);
  const expandedDetailRequest = useRef(0);
  const [expandedTrajectoryEvent, setExpandedTrajectoryEvent] = useState<
    ExpandedTrajectoryEvent | null
  >(null);
  const [expandedActivityKeys, setExpandedActivityKeys] = useState(new Set<string>());
  const [expandedActivities, setExpandedActivities] = useState(new Map<string, ExpandedActivityState>());
  const [expandedTrajectoryDetailAttempt, setExpandedTrajectoryDetailAttempt] = useState(0);
  const expandedTrajectoryDetailRequest = useRef(0);
  const sessionDisclosures = useRef(new Map<string, { expanded_event_key: string | null; selected_event_key: string | null; inspector_open: boolean; manual_expansion: boolean }>());
  const [visibleActivityGroups, setVisibleActivityGroups] = useState(new Set<string>());
  const setActivityGroupVisibility = useCallback((groupKey: string, visible: boolean) => {
    setVisibleActivityGroups((current) => {
      if (current.has(groupKey) === visible) return current;
      const next = new Set(current);
      if (visible) next.add(groupKey); else next.delete(groupKey);
      return next;
    });
  }, []);
  const activeDetailKeys = useRef<string[]>([]);
  activeDetailKeys.current = [...new Set([
    ...(inspectorOpen && selectedEventKey ? [selectedEventKey] : []),
    ...(expandedEventKey && expandedEventNeedsDetail(events.find((event) => event.event_key === expandedEventKey)) ? [expandedEventKey] : []),
    ...[...expandedActivityKeys].filter((key) => {
      if (!selectedSessionKey || !expandedEventKey) return false;
      const group = displayCache.current.activityGroupForEvent(selectedSessionKey, key);
      if (group) return visibleActivityGroups.has(group);
      return trajectoryPagesRef.current.get(selectedSessionKey)?.get(expandedEventKey)?.events.some((event) => event.event_key === key);
    }),
  ])].slice(0, 16);


  useEffect(() => {
    mounted.current = true;
    const releaseInterests = () => {
      windows.clear();
      lists.clear();
      previousListRows.current.clear();
      for (const { session_key, subscription_id, level } of displayCache.current.requests()) {
        displayCache.current.release(session_key, level);
        void transport.release("release_session", { request: { session_key, subscription_id } }).catch(() => {});
      }
    };
    const stopClose = transport.on_close(releaseInterests);
    return () => {
      stopClose();
      releaseInterests();
      mounted.current = false;
      readerLifetime.current += 1;
      // Native IPC can finish after unmount. Retire every request generation
      // before a response can load another cursor page or update the old view.
      sessionsRequest.current += 1;
      eventsRequest.current += 1;
      initialRead.current = null;
      detailRequest.current += 1;
      expandedDetailRequest.current += 1;
      expandedTrajectoryDetailRequest.current += 1;
      detailGeneration.current += 1;
      detailLoads.current.clear();
      sessionChildrenGeneration.current += 1;
      sessionChildRequests.current.clear();
      trajectoryPageGeneration.current += 1;
      trajectoryPageRequests.current.clear();
      sessionIndexConnectionEpoch.current += 1;
      sessionIndexRetryInFlight.current = false;
      sessionListInFlight.current = null;
      eventRead.current = null;
      queuedRefresh.current = null;
      for (const timer of inputRefreshTimers.current) window.clearTimeout(timer);
      inputRefreshTimers.current = [];
    };
  }, [transport]);

  const applyExpandedEventKey = useCallback((key: string | null) => {
    expandedEventKeyRef.current = key;
    setExpandedEventKey(key);
  }, []);

  const applySessionIndexProgress = useCallback(
    (next: SessionIndexProgress, source: "event" | "snapshot" | "retry") => {
      const currentRevision = sessionIndexProgressRevision.current;
      if (currentRevision !== null) {
        const comparison = compareDecimalRevisions(next.revision, currentRevision);
        // The event listener is established before the first snapshot. If an
        // event arrives while that snapshot is still loading, retain the
        // event at the same or newer revision rather than regressing to the
        // snapshot that was captured earlier.
        if (comparison < 0 || (comparison === 0 && source === "snapshot")) {
          return false;
        }
      }
      sessionIndexProgressRevision.current = next.revision;
      setSessionIndexProgress(next);
      setSessionIndexProgressError(null);
      return true;
    },
    [],
  );

  useEffect(() => {
    let disposed = false;
    let unlistenProgress: (() => void) | undefined;
    let unlistenReconnect: (() => void) | undefined;

    async function readSnapshot(epoch: number) {
      try {
        const progress = await getSessionIndexProgress();
        if (!disposed && epoch === sessionIndexConnectionEpoch.current) {
          applySessionIndexProgress(progress, "snapshot");
        }
      } catch (error: unknown) {
        if (!disposed && epoch === sessionIndexConnectionEpoch.current) {
          setSessionIndexProgressError(errorMessage(error));
        }
      } finally {
        if (!disposed && epoch === sessionIndexConnectionEpoch.current) {
          setSessionIndexProgressLoading(false);
        }
      }
    }

    // Register both listeners before awaiting readiness so the reconnect
    // signal cannot race the first progress snapshot.
    const progressSubscription = listenForSessionIndexProgress((progress) => {
      if (!disposed) {
        applySessionIndexProgress(progress, "event");
      }
    });
    const reconnectSubscription = listenForTransportReconnect((scope) => {
      if (disposed) return;
      if (scope?.subscription_ids) {
        const parked = windows.ids();
        const ids = scope.subscription_ids.filter((id) => parked.includes(id) || displayCache.current.needsBaseline([id]));
        if (ids.length) {
          suspendSubscriptions(ids);
          void recoverSubscriptions(ids);
        }
        return;
      }
      if (scope?.background_subscription_ids) return;
      const epoch = ++sessionIndexConnectionEpoch.current;
      lists.reconnect();
      sessionIndexProgressRevision.current = null;
      setSessionIndexProgressLoading(true);
      void readSnapshot(epoch);
      suspendSubscriptions();
      void recoverSubscriptions(displayCache.current.subscriptionIds());
    });

    async function subscribeThenReadSnapshot() {
      try {
        unlistenProgress = await progressSubscription;
      } catch {
        // The static Vite preview and browser-based component tests do not
        // have Tauri's event bridge. The command snapshot below can still
        // populate this surface when a caller provides one.
      }
      try {
        unlistenReconnect = await reconnectSubscription;
      } catch {
        // A remote reconnect signal is advisory; the first snapshot still works.
      }

      if (disposed) {
        unlistenProgress?.();
        unlistenReconnect?.();
        return;
      }
      await readSnapshot(sessionIndexConnectionEpoch.current);
    }

    void subscribeThenReadSnapshot();
    return () => {
      disposed = true;
      unlistenProgress?.();
      unlistenReconnect?.();
    };
  }, [applySessionIndexProgress, recoverSubscriptions, suspendSubscriptions]);

  const retrySessionIndex = useCallback(async () => {
    if (!mounted.current || sessionIndexRetryInFlight.current) {
      return;
    }
    sessionIndexRetryInFlight.current = true;
    setSessionIndexRetrying(true);
    const epoch = sessionIndexConnectionEpoch.current;
    const lifetime = readerLifetime.current;
    try {
      const progress = await requestSessionIndexRetry();
      if (epoch === sessionIndexConnectionEpoch.current) {
        applySessionIndexProgress(progress, "retry");
      }
    } catch (error: unknown) {
      if (epoch === sessionIndexConnectionEpoch.current) {
        setSessionIndexProgressError(errorMessage(error));
      }
    } finally {
      if (mounted.current && lifetime === readerLifetime.current) {
        sessionIndexRetryInFlight.current = false;
        setSessionIndexRetrying(false);
      }
    }
  }, [applySessionIndexProgress]);

  useEffect(() => {
    let disposed = false;
    let unlisten: (() => void) | undefined;

    const changes = listenForSessionIndexChanges((change) => {
      const selectedSessionKey = selectedSessionKeyRef.current;
      if (selectedSessionKey && !semanticLive.current.has(selectedSessionKey) && (
        change.updated_session_keys?.includes(selectedSessionKey)
        || change.attention_session_keys.includes(selectedSessionKey)
      )) {
        // Body refresh is separate from unread attention: a tool/lifecycle
        // update must reach the selected page without creating a dot.
        // Older backends still send only attention_session_keys.
        liveRefresh.current = true;
        setPendingLiveActivity(!followingLive.current);
        if (eventRead.current) queuedRefresh.current ??= "hint";
        else setEventsAttempt((attempt) => attempt + 1);
      }
    }).then((stop) => { if (disposed) stop(); else unlisten = stop; }).catch(() => {});
    let stopList: (() => void) | undefined;
    let retry: ReturnType<typeof setTimeout> | undefined;
    let connected = false;
    const listenLists = async () => {
      try {
        const stop = await subscribe<import("./types").SessionListUpdate>("session-list-updated", ({ payload }) => lists.push(payload));
        if (disposed) { stop(); return; }
        stopList = stop;
        if (connected) lists.reconnect();
        connected = true;
      } catch {
        if (disposed) return;
        // Commands can still supply an initial list while event registration
        // retries. Revalidate the retained prefix after the listener attaches.
        connected = true;
        retry = setTimeout(() => { void listenLists(); }, 3_000);
      }
    };
    void Promise.all([changes, listenLists()]).then(() => {
      if (!disposed) setSessionIndexListenerReady(true);
    });
    let renewing = false;
    const renew = async () => {
      if (renewing || disposed) return;
      renewing = true;
      try { await lists.renew(); } finally { renewing = false; }
    };
    const timer = window.setInterval(renew, 30_000);
    window.addEventListener("focus", renew);
    document.addEventListener("visibilitychange", renew);
    return () => {
      disposed = true;
      clearTimeout(retry);
      window.clearInterval(timer);
      window.removeEventListener("focus", renew);
      document.removeEventListener("visibilitychange", renew);
      stopList?.();
      unlisten?.();
    };
  }, [lists, subscribe]);

  const acknowledgeAcceptedAttention = useCallback((sessionKey: string, attentionRevision: string | null | undefined) => {
    if (!attentionRevision) {
      return;
    }
    void acknowledgeSessionAttention({
      session_key: sessionKey,
      attention_revision: attentionRevision,
    })
      .catch(() => {});
  }, []);

  const requestDetail = useCallback((sessionKey: string, eventKey: string) => {
    const cacheKey = `${sessionKey}:${eventKey}`;
    const pending = detailLoads.current.get(cacheKey);
    if (pending) {
      return pending;
    }
    const generation = detailGeneration.current;
    let request: Promise<EventDetail>;
    const load = async () => {
      const delivered = displayCache.current.detail(sessionKey, eventKey);
      if (delivered) return delivered;
      displayCache.current.resources.set(sessionKey, "tool", eventKey, { status: "loading" });
      const detail = await loadToolDetails({ session_key: sessionKey, event_key: eventKey });
      if (detailGeneration.current !== generation || detailLoads.current.get(cacheKey) !== request) throw new Error("Tool changed while loading; retry its details");
      displayCache.current.resources.set(sessionKey, "tool", eventKey, { status: "complete", ...displayCache.current.coverageVersion(sessionKey, conversationUpdateLevelRef.current) }, detail);
      return detail;
    };
    request = load().catch((error: unknown) => {
      if (detailGeneration.current === generation && detailLoads.current.get(cacheKey) === request) displayCache.current.resources.set(sessionKey, "tool", eventKey, { status: "failed", error: errorMessage(error) });
      throw error;
    }).then((response) => {
      if (detailGeneration.current === generation && detailLoads.current.get(cacheKey) === request) {
        writeCachedDetail(detailCache.current, cacheKey, response);
      }
      return response;
    }).finally(() => {
      if (detailLoads.current.get(cacheKey) === request) {
        detailLoads.current.delete(cacheKey);
      }
    });
    detailLoads.current.set(cacheKey, request);
    return request;
  }, []);

  const requestInspection = useCallback((sessionKey: string, eventKey: string) => {
    // Inspection owns source/native data even while live delivery is suspended.
    // Display payloads may intentionally omit native records and cannot satisfy it.
    const cached = displayCache.current.resources.detail(sessionKey, "inspect", eventKey);
    if (cached) return Promise.resolve(cached);
    const cacheKey = `inspect:${sessionKey}:${eventKey}`;
    const pending = detailLoads.current.get(cacheKey);
    if (pending) return pending;
    const generation = detailGeneration.current;
    displayCache.current.resources.set(sessionKey, "inspect", eventKey, { status: "loading" });
    const request = inspectSessionEvent({ session_key: sessionKey, event_key: eventKey }).then((detail) => {
      if (generation !== detailGeneration.current || detailLoads.current.get(cacheKey) !== request) throw new Error("Event changed while inspecting; retry inspection");
      displayCache.current.resources.set(sessionKey, "inspect", eventKey,
        { status: "complete", ...displayCache.current.coverageVersion(sessionKey, conversationUpdateLevelRef.current) }, detail);
      return detail;
    }).catch((error: unknown) => {
      if (generation === detailGeneration.current && detailLoads.current.get(cacheKey) === request) displayCache.current.resources.set(sessionKey, "inspect", eventKey,
        { status: "failed", error: errorMessage(error) });
      throw error;
    }).finally(() => { if (detailLoads.current.get(cacheKey) === request) detailLoads.current.delete(cacheKey); });
    detailLoads.current.set(cacheKey, request);
    return request;
  }, []);

  const invalidateEventDetails = useCallback((retainVisible: boolean) => {
    detailGeneration.current += 1;
    if (selectedSessionKeyRef.current) displayCache.current.resources.invalidate(selectedSessionKeyRef.current);
    const owner = selectedSessionKeyRef.current;
    for (const key of detailCache.current.keys()) if (!owner || key.startsWith(`${owner}:`)) detailCache.current.delete(key);
    detailLoads.current.clear();
    detailRequest.current += 1;
    expandedDetailRequest.current += 1;
    expandedTrajectoryDetailRequest.current += 1;
    setDetailError(null);
    setExpandedDetailError(null);
    // Appends retain event identities. Keep already displayed content while
    // the cache and requests refresh, so detail cards do not shrink to loaders.
    // Replacement generations can reuse source positions for different events.
    if (!retainVisible) {
      detailOwnerKeyRef.current = null;
      setDetailOwnerKey(null);
      setDetail(null);
      setDetailLoading(false);
      expandedDetailOwnerKeyRef.current = null;
      setExpandedDetailOwnerKey(null);
      setExpandedDetail(null);
      setExpandedDetailLoading(false);
      setExpandedActivities(new Map());
    }
    setDetailRevision((revision) => revision + 1);
  }, []);

  const updateTrajectoryPage = useCallback(
    (
      sessionKey: string,
      trajectoryKey: string,
      update: (current: TrajectoryEventPageState | undefined) => TrajectoryEventPageState,
    ) => {
      const next = new Map(trajectoryPagesRef.current);
      const sessionPages = new Map(next.get(sessionKey) ?? []);
      sessionPages.set(trajectoryKey, update(sessionPages.get(trajectoryKey)));
      next.set(sessionKey, sessionPages);
      trajectoryPagesRef.current = next;
      setTrajectoryPages(next);
    },
    [],
  );

  const clearTrajectoryPages = useCallback(() => {
    trajectoryPageGeneration.current += 1;
    trajectoryPageRequests.current.clear();
    const next = new Map<string, Map<string, TrajectoryEventPageState>>();
    trajectoryPagesRef.current = next;
    setTrajectoryPages(next);
    expandedTrajectoryDetailRequest.current += 1;
    setExpandedTrajectoryEvent(null);
    setExpandedActivityKeys(new Set());
    setExpandedActivities(new Map());
  }, []);

  const invalidateTrajectoryPages = useCallback((reload: boolean, changed?: ReadonlySet<string>) => {
    if (!changed) {
      trajectoryPageGeneration.current += 1;
      trajectoryPageRequests.current.clear();
    }
    let retained: typeof trajectoryPagesRef.current | undefined;
    for (const [sessionKey, pages] of trajectoryPagesRef.current) {
      if (changed && sessionKey !== selectedSessionKeyRef.current) continue;
      let updated: typeof pages | undefined;
      for (const [key, page] of pages) {
        if (changed && !changed.has(key) && !page.events.some((event) => changed.has(event.event_key))) continue;
        trajectoryPageRequests.current.delete(trajectoryRequestKey(sessionKey, key));
        updated ??= new Map(pages);
        const local = changed && reload && displayCache.current.trajectoryGroup(sessionKey, key);
        updated.set(key, local
          ? { ...emptyTrajectoryEventPageState(), events: local.events, total_events: local.total_events, has_loaded: true }
          : { ...page, has_loaded: reload ? false : page.has_loaded, is_loading: false });
        if (!local && reload && key === expandedEventKeyRef.current) setDetailRevision((revision) => revision + 1);
      }
      if (updated) {
        retained ??= new Map(trajectoryPagesRef.current);
        retained.set(sessionKey, updated);
      }
    }
    if (!retained) return;
    // Cancelled requests cannot clear their own loading flags. Keep rows usable
    // if the parent refresh fails, without accepting obsolete child responses.
    trajectoryPagesRef.current = retained;
    setTrajectoryPages(retained);
  }, []);

  const refreshChangedDetails = useCallback((selectedSessionKey: string, changed: ReadonlySet<string>) => {
    // An unrelated update must not cancel in-flight inspection. Every
    // request checks ownership of its own slot before publishing.
    for (const key of changed) {
      const cacheKey = `${selectedSessionKey}:${key}`;
      detailCache.current.delete(cacheKey);
      detailLoads.current.delete(cacheKey);
      detailLoads.current.delete(`inspect:${cacheKey}`);
    }
    if (activeDetailKeys.current.some((key) => changed.has(key))) setDetailRevision((revision) => revision + 1);
    if (changed.size) invalidateTrajectoryPages(true, changed);
  }, [invalidateTrajectoryPages]);

  const showLiveActivity = useCallback(() => {
    setPendingMove(null);
    const sessionKey = selectedSessionKeyRef.current;
    const level = conversationUpdateLevelRef.current;
    const pending = pushedPage.current;
    if (sessionKey && followingLive.current && pending && !pending.next_cursor && !pending.scope?.window_cursor
      && pending === displayCache.current.get(sessionKey, level)) return;
    if (sessionKey) displayCache.current.followLatest(sessionKey);
    pushedPage.current = sessionKey ? windows.latest(sessionKey, level) : null;
    followingLive.current = true;
    setIsFollowingLive(true);
    manualExpansion.current = false;
    expansionRevision.current += 1;
    if (workingTrajectory.current) applyExpandedEventKey(workingTrajectory.current);
    liveRefresh.current = true;
    setPendingLiveActivity(false);
    setEventsAttempt((attempt) => attempt + 1);
  }, [applyExpandedEventKey, windows]);

  const setFollowingLive = useCallback((following: boolean) => {
    const key = selectedSessionKeyRef.current;
    const page = key && displayCache.current.get(key, conversationUpdateLevelRef.current);
    if (following && page && !page.next_cursor && page.scope?.window_cursor) {
      showLiveActivity();
      return;
    }
    followingLive.current = following;
    setIsFollowingLive(following);
    if (following) setPendingLiveActivity(false);
  }, [showLiveActivity]);

  const clearInputRefreshTimers = useCallback(() => {
    for (const timer of inputRefreshTimers.current) window.clearTimeout(timer);
    inputRefreshTimers.current = [];
  }, []);

  const refreshSessionAfterInput = useCallback((sessionKey: string) => {
    if (selectedSessionKeyRef.current !== sessionKey) return;
    clearInputRefreshTimers();
    if (semanticLive.current.has(sessionKey)) return;
    const refresh = () => {
      if (selectedSessionKeyRef.current !== sessionKey) return;
      // Use the normal live path so loaded history, reading position and open
      // turns survive. The provider can acknowledge before persisting a message;
      // bounded follow-up reads also cover delayed writes and missed signals.
      liveRefresh.current = true;
      setPendingLiveActivity(!followingLive.current);
      if (eventRead.current) queuedRefresh.current = "refresh";
      else setEventsAttempt((attempt) => attempt + 1);
    };
    refresh();
    inputRefreshTimers.current = INPUT_REFRESH_DELAYS_MS.map((delay) => window.setTimeout(refresh, delay));
  }, [clearInputRefreshTimers]);

  useEffect(() => clearInputRefreshTimers, [selectedSessionKey, clearInputRefreshTimers]);

  useEffect(() => {
    let disposed = false;
    let stop: (() => void) | undefined;
    void listenForSessionNotifications((notification) => {
      if (disposed) return;
      const update = (session: SessionSummary) => session.session_key === notification.session_key ? { ...session, ...notification } : session;
      setSessions((current) => current.map(update));
      setSelectedSessionMetadata((current) => current ? update(current) : current);
      const children = new Map(sessionChildrenRef.current);
      for (const [key, page] of children) children.set(key, { ...page, sessions: page.sessions.map(update) });
      sessionChildrenRef.current = children; setSessionChildren(children);
    }).then((unlisten) => {
      if (disposed) unlisten();
      else stop = unlisten;
    }).catch(() => {});
    return () => { disposed = true; stop?.(); };
  }, []);

  useEffect(() => {
    let disposed = false;
    let stop: (() => void) | undefined;
    const handle = (update: import("./types").SessionUpdate, lease_acknowledged = false) => {
      if (disposed) return;
      const detached = windows.push(update);
      if (detached === "live") {
        setSubscriptionRevision((revision) => revision + 1);
        if (!followingLive.current) setPendingLiveActivity(true);
      }
      if (detached || !displayCache.current.accepts(update)) return;
      if (!lease_acknowledged && openingSubscriptions.current.has(update.subscription_id)) {
        displayCache.current.queuePush(update);
        return;
      }
      if (!lease_acknowledged && displayCache.current.stale(update)) return;
      if (lease_acknowledged && snapshotSources.current.has(update)
        && !displayCache.current.acceptsSnapshot(update, snapshotSources.current.get(update))) {
        // Recheck at publication: another delivery level may have accepted a
        // source replacement after this request resolved but before its caller.
        return;
      }
      const newFinals = displayCache.current.newFinalCount(update);
      const page = applyDisplayUpdate(update, lease_acknowledged);
      if (update.session_key === selectedSessionKeyRef.current) {
        if (update.level === conversationUpdateLevelRef.current && update.state.error) setEventsError(update.state.error);
      }
      if (!page) {
        semanticLive.current.delete(update.session_key);
        setSubscriptionRevision((revision) => revision + 1);
        if (eventRead.current && update.session_key === selectedSessionKeyRef.current
          && update.level === conversationUpdateLevelRef.current) {
          // A gap can arrive after the snapshot resolves but before its page
          // commits. Let that read finish, then recover from the host once.
          pushedPage.current = null;
          queuedRefresh.current = "refresh";
        } else {
          void recoverSubscriptions([update.subscription_id]);
        }
        return;
      }
      if (update.state.error || page.follow_error) {
        suspendSubscriptions([update.subscription_id]);
      } else if (lease_acknowledged && !displayCache.current.needsBaseline([update.subscription_id])) {
        semanticLive.current.add(update.session_key);
      } else if (displayCache.current.needsBaseline([update.subscription_id])) {
        void recoverSubscriptions([update.subscription_id]);
      }
      if (!update.state.error) {
        const questions = update.state.outstanding_questions ?? [];
        const question_attention = { required_count: 0, available_count: 0 };
        for (const question of questions) {
          if (question.requires_input) question_attention.required_count += question.unanswered_count;
          else question_attention.available_count += question.unanswered_count;
        }
        const liveAttention = !displayCache.current.needsBaseline([update.subscription_id]);
        const updateSummary = (session: SessionSummary) => {
          if (session.session_key !== update.session_key) return session;
          const before = session.question_attention;
          const attentionChanged = liveAttention && (question_attention.required_count !== (before?.required_count ?? 0)
            || question_attention.available_count !== (before?.available_count ?? 0));
          if (!attentionChanged && (!newFinals || session.has_unread && (session.unread_final_count ?? 0) >= newFinals)) return session;
          return { ...session, question_attention: liveAttention ? question_attention : before,
            has_unread: newFinals > 0 || session.has_unread, unread_final_count: Math.max(session.unread_final_count ?? 0, newFinals) };
        };
        const patch = (rows: SessionSummary[]) => {
          const index = rows.findIndex((row) => row.session_key === update.session_key);
          if (index === -1) return rows;
          const changed = updateSummary(rows[index]);
          if (changed === rows[index]) return rows;
          const next = rows.slice();
          next[index] = changed;
          return next;
        };
        setSessions(patch);
        setSelectedSessionMetadata((current) => current ? updateSummary(current) : current);
        let children: typeof sessionChildrenRef.current | undefined;
        for (const [key, child] of sessionChildrenRef.current) {
          const sessions = patch(child.sessions);
          if (sessions === child.sessions) continue;
          children ??= new Map(sessionChildrenRef.current);
          children.set(key, { ...child, sessions });
        }
        if (children) { sessionChildrenRef.current = children; setSessionChildren(children); }
      }
      if (update.level !== conversationUpdateLevelRef.current || update.session_key !== selectedSessionKeyRef.current) return;
      pushedPage.current = page;
      pendingLiveReset.current ||= update.snapshot;
      liveRefresh.current = true;
      setPendingLiveActivity(!followingLive.current);
      if (eventRead.current) queuedRefresh.current = "refresh";
      else setEventsAttempt((attempt) => attempt + 1);
    };
    onSessionUpdate.current = handle;
    const ready = listenForSessionUpdates(handle).then((unlisten) => { if (disposed) unlisten(); else stop = unlisten; });
    sessionUpdatesReady.current = ready;
    void ready.catch((error: unknown) => { if (!disposed) setEventsError(errorMessage(error)); });
    return () => { disposed = true; stop?.(); };
  }, [applyDisplayUpdate, recoverSubscriptions, suspendSubscriptions]);

  const detailSubscriptionKey = JSON.stringify([selectedSessionKey, activeDetailKeys.current]);
  useEffect(() => {
    let disposed = false;
    const renew = async () => {
      if (subscriptionRenewal.current) return;
      const ids = [...displayCache.current.subscriptionIds(), ...windows.ids()];
      if (!ids.length) return;
      subscriptionRenewal.current = true;
      const stale = displayCache.current.liveRecoveryRequests().map((request) => request.subscription_id);
      if (stale.length) suspendSubscriptions(stale);
      try {
        const result = await renewSessionSubscriptions(ids);
        if (disposed) return;
        displayCache.current.acknowledgeRenewal(result?.renewed_ids ?? ids);
        windows.renew(result?.renewed_ids ?? ids);
        if (result?.missing_ids.length) {
          suspendSubscriptions(result.missing_ids);
          await recoverSubscriptions(result.missing_ids);
        }
        await recoverSubscriptions();
        setSubscriptionRevision((revision) => revision + 1);
      } catch {
        if (disposed) return;
        suspendSubscriptions(ids);
        await recoverSubscriptions();
      } finally { subscriptionRenewal.current = false; }
    };
    const timer = window.setInterval(() => { void renew(); }, 30_000);
    const resume = () => { void renew(); };
    window.addEventListener("focus", resume);
    document.addEventListener("visibilitychange", resume);
    return () => {
      disposed = true;
      window.clearInterval(timer);
      window.removeEventListener("focus", resume);
      document.removeEventListener("visibilitychange", resume);
    };
  }, [recoverSubscriptions, renewSessionSubscriptions, suspendSubscriptions]);

  useEffect(() => {
    let disposed = false;
    let stop: (() => void) | undefined;
    void listenForSubscriptionLoss((loss) => {
      if (disposed) return;
      suspendSubscriptions(loss.subscription_ids);
      void recoverSubscriptions(loss.subscription_ids);
    }).then((unlisten) => { if (disposed) unlisten(); else stop = unlisten; }).catch(() => {});
    return () => { disposed = true; stop?.(); };
  }, [listenForSubscriptionLoss, recoverSubscriptions, suspendSubscriptions]);

  useEffect(() => {
    let disposed = false;
    let unlisten: (() => void) | undefined;
    void listenForRelayChanges((change) => {
      if (disposed) return;
      if (change.reset) {
        if (!change.session_key || change.session_key === selectedSessionKeyRef.current) windows.clear();
        const affected = displayCache.current.requests().filter((request) => !change.session_key || request.session_key === change.session_key);
        suspendSubscriptions(affected.map((request) => request.subscription_id));
        displayCache.current.invalidate(change.session_key ?? undefined);
        // The selected timeline refresh below owns its replacement window.
        // Recover any independent levels without reading that timeline twice.
        void recoverSubscriptions(affected.filter((request) => request.session_key !== selectedSessionKeyRef.current
          || request.level !== conversationUpdateLevelRef.current).map((request) => request.subscription_id));
      }
      if (!selectedSessionKeyRef.current) return;
      if (change.session_key === null && !change.reset) return;
      if (change.session_key !== null && change.session_key !== selectedSessionKeyRef.current) return;
      if (change.session_key !== null && !change.reset) {
        if (semanticLive.current.has(change.session_key)) return;
        if (eventRead.current) {
          queuedRefresh.current ??= "hint";
          return;
        }
      }
      if (change.reset) {
        pushedPage.current = null;
      }
      pendingLiveReset.current ||= change.reset;
      // Follow controls scrolling, not whether already displayed items update.
      // Keep tool/progress cards live while the reader is higher in the page.
      liveRefresh.current = true;
      setPendingLiveActivity(!followingLive.current);
      if (eventRead.current) queuedRefresh.current = "refresh";
      else setEventsAttempt((attempt) => attempt + 1);
    }).then((stop) => {
      if (disposed) stop();
      else unlisten = stop;
    }).catch((error: unknown) => setEventsError(errorMessage(error)));
    return () => { disposed = true; unlisten?.(); };
  }, [recoverSubscriptions, showLiveActivity, suspendSubscriptions]);

  useEffect(() => {
    if (selectedSessionKeyRef.current !== selectedSessionKey) return;
    const active = workingTrajectoryEvent(events)?.event_key ?? null;
    const previous = workingTrajectory.current;
    if (active !== previous) {
      workingTrajectory.current = active;
      if (followingLive.current) {
        // Only the turn that was working can finish automatically. A finished
        // turn reopened by the reader must survive newer activity unchanged.
        const expanded = expandedEventKeyRef.current;
        const finished = previous !== null && expanded === previous
          && events.find((event) => event.event_key === previous)?.trajectory?.status === "complete";
        if (finished) {
          manualExpansion.current = false;
          applyExpandedEventKey(active);
        } else if (active && !expanded) {
          manualExpansion.current = false;
          applyExpandedEventKey(active);
        }
      }
    }
  }, [applyExpandedEventKey, events, selectedSessionKey]);

  const requestTrajectoryEventPage = useCallback(
    (
      sessionKey: string,
      trajectoryKey: string,
      retry: boolean,
    ) => {
      const current = trajectoryPagesRef.current.get(sessionKey)?.get(trajectoryKey);
      if (current?.is_loading) {
        return;
      }
      if (current?.has_loaded && !retry) return;

      const generation = trajectoryPageGeneration.current;
      const requestKey = trajectoryRequestKey(sessionKey, trajectoryKey);
      const requestId = Symbol("trajectory request");
      trajectoryPageRequests.current.set(requestKey, requestId);
      updateTrajectoryPage(sessionKey, trajectoryKey, (existing) => {
        const page = existing ?? emptyTrajectoryEventPageState();
        return {
          ...page,
          is_loading: true,
          error: null,
        };
      });

      const working = eventsRef.current.find((event) => event.event_key === trajectoryKey)?.trajectory?.status === "working";
      const request = {
        session_key: sessionKey,
        trajectory_key: trajectoryKey,
        direction: working ? "backward" as const : "forward" as const,
        limit: TRAJECTORY_TRANSPORT_PAGE_SIZE,
      };
      const response = loadCompleteTrajectory(request, loadWorkPage,
        () => trajectoryPageGeneration.current === generation && trajectoryPageRequests.current.get(requestKey) === requestId);
      void response
        .then((response) => {
          if (
            trajectoryPageGeneration.current !== generation
            || trajectoryPageRequests.current.get(requestKey) !== requestId
          ) {
            return;
          }
          updateTrajectoryPage(sessionKey, trajectoryKey, (existing) => {
            const page = existing ?? emptyTrajectoryEventPageState();
            return {
              ...page,
              events: response.events,
              total_events: response.total_events,
              has_loaded: true,
              is_loading: false,
              error: null,
            };
          });
        })
        .catch((error: unknown) => {
          if (
            trajectoryPageGeneration.current !== generation
            || trajectoryPageRequests.current.get(requestKey) !== requestId
          ) {
            return;
          }
          updateTrajectoryPage(sessionKey, trajectoryKey, (existing) => {
            const page = existing ?? emptyTrajectoryEventPageState();
            return {
              ...page,
              is_loading: false,
              error: error instanceof SupersededSessionOpen ? null : errorMessage(error),
            };
          });
        })
        .finally(() => {
          if (
            trajectoryPageGeneration.current === generation
            && trajectoryPageRequests.current.get(requestKey) === requestId
          ) {
            trajectoryPageRequests.current.delete(requestKey);
          }
        });
    },
    [loadWorkPage, updateTrajectoryPage],
  );

  const applyEventSelection = useCallback((eventKey: string | null, openInspector: boolean) => {
    if (selectedEventKeyRef.current !== eventKey) {
      selectedEventKeyRef.current = eventKey;
      detailRequest.current += 1;
      detailOwnerKeyRef.current = null;
      setSelectedEventKey(eventKey);
      setDetailOwnerKey(null);
      setDetail(null);
      setDetailLoading(false);
      setDetailError(null);
    }
    if (!eventKey) {
      inspectorTriggerRef.current = null;
      setInspectorOpen(false);
    } else if (openInspector) {
      setInspectorOpen(true);
    }
  }, []);

  // Keep expanded work in the overlap, including its completed child reads.
  // Drop pending ownership before a late response can restore a removed row.
  const retainWindow = useCallback((sessionKey: string, rows: EventSummary[]) => {
    const visible = new Set(rows.flatMap((row) => [row.event_key, ...(row.child_keys ?? [])]));
    const pages = trajectoryPagesRef.current.get(sessionKey);
    if (pages) {
      for (const row of rows) {
        for (const child of pages.get(row.event_key)?.events ?? []) {
          visible.add(child.event_key);
          for (const key of child.child_keys ?? []) visible.add(key);
        }
      }
      const kept = new Map([...pages].filter(([key]) => visible.has(key)));
      if (kept.size !== pages.size) {
        for (const key of pages.keys()) {
          if (!kept.has(key)) trajectoryPageRequests.current.delete(trajectoryRequestKey(sessionKey, key));
        }
        const next = new Map(trajectoryPagesRef.current).set(sessionKey, kept);
        trajectoryPagesRef.current = next;
        setTrajectoryPages(next);
      }
    }
    const prefix = sessionKey + ":";
    for (const map of [detailCache.current, detailLoads.current]) {
      for (const key of map.keys()) {
        const local = key.startsWith("inspect:") ? key.slice(8) : key;
        if (local.startsWith(prefix) && !visible.has(local.slice(prefix.length))) map.delete(key);
      }
    }
    const retained = (keys: Set<string>) => [...keys].every((key) => visible.has(key))
      ? keys : new Set([...keys].filter((key) => visible.has(key)));
    setExpandedActivityKeys(retained);
    setVisibleActivityGroups(retained);
    setExpandedActivities((previous) => [...previous.keys()].every((key) => visible.has(key))
      ? previous : new Map([...previous].filter(([key]) => visible.has(key))));
    setExpandedTrajectoryEvent((previous) => previous && visible.has(previous.event_key) ? previous : null);
    if (expandedEventKeyRef.current && !visible.has(expandedEventKeyRef.current)) applyExpandedEventKey(null);
    if (selectedEventKeyRef.current && !visible.has(selectedEventKeyRef.current)) applyEventSelection(null, false);
  }, [applyEventSelection, applyExpandedEventKey]);

  const applySessionSelection = useCallback((sessionKey: string | null, metadata?: SessionSummary) => {
    if (selectedSessionKeyRef.current === sessionKey) {
      return;
    }
    const previousKey = selectedSessionKeyRef.current;
    windows.clear();
    if (previousKey) {
      sessionDisclosures.current.delete(previousKey);
      sessionDisclosures.current.set(previousKey, { expanded_event_key: expandedEventKeyRef.current, selected_event_key: selectedEventKeyRef.current, inspector_open: inspectorOpenRef.current, manual_expansion: manualExpansion.current });
      while (sessionDisclosures.current.size > 8) sessionDisclosures.current.delete(sessionDisclosures.current.keys().next().value!);
      for (const level of ["final", "messages", "steps", "all"] as const) {
        const release = displayCache.current.release(previousKey, level);
        if (release) void releaseSession(release).catch(() => {});
      }
      semanticLive.current.delete(previousKey);
    }
    displayCache.current.select(sessionKey);
    selectedSessionKeyRef.current = sessionKey;
    projectionEpoch.current += 1;
    inspectorTriggerRef.current = null;
    eventsRequest.current += 1;
    const cachedPage = sessionKey ? displayCache.current.get(sessionKey, conversationUpdateLevelRef.current) : null;
    const position = sessionKey ? readReadingPosition(sessionKey) : null;
    if (sessionKey && !cachedPage && position?.window_cursor && !position.at_end
      && pendingQuestion.current?.session_key !== sessionKey) {
      displayCache.current.restoreScope(sessionKey, {
        history: "retained", window_cursor: position.window_cursor, group_keys: [],
      });
    }
    // Start the cold read before rendering the loading state. Only the effect
    // for the committed selection publishes the result or reports an error.
    initialRead.current = sessionKey && !cachedPage ? beginWindowRead(sessionKey, "initial") : null;
    void initialRead.current?.page.catch(() => {}); // A later click can supersede this before commit.
    eventRead.current = initialRead.current ? "refresh" : null;
    // Reset now so the commit cannot discard updates queued during the read.
    queuedRefresh.current = null;
    pendingLiveReset.current = false;
    uncommittedLiveReset.current = false;
    pushedPage.current = null;
    liveRefresh.current = !!cachedPage;
    followingLive.current = !position;
    workingTrajectory.current = null;
    setIsFollowingLive(followingLive.current);
    setPendingLiveActivity(false);
    setFollowError(null);
    detailGeneration.current += 1;
    detailLoads.current.clear();
    expandedDetailRequest.current += 1;
    clearTrajectoryPages();
    setVisibleActivityGroups(new Set());
    setSelectedSessionKey(sessionKey);
    // A batched switch away and back still needs to bind a fresh subscription.
    setEventsAttempt((attempt) => attempt + 1);
    setSelectedSessionMetadata(metadata?.session_key === sessionKey ? metadata : null);
    setInitialPageSessionKey(null);
    setEvents(cachedPage?.events ?? []);
    setEventsLoading(sessionKey !== null && !cachedPage);
    setCursors(pageCursors(cachedPage));
    setOlderLoading(false);
    setNewerLoading(false);
    setTotalEvents(cachedPage?.total_events ?? null);
    setHistoryStatus(cachedPage?.history_status ?? null);
    setOutstandingQuestions(cachedPage?.outstanding_questions ?? []);
    setPageQuestionAttention(undefined);
    setQuestionNavigation(null);
    setEventsError(null);
    manualExpansion.current = false;
    expansionRevision.current += 1;
    applyExpandedEventKey(null);
    expandedDetailOwnerKeyRef.current = null;
    setExpandedDetailOwnerKey(null);
    setExpandedDetail(null);
    setExpandedDetailLoading(false);
    setExpandedDetailError(null);
    applyEventSelection(null, false);
    const disclosure = sessionKey && cachedPage ? sessionDisclosures.current.get(sessionKey) : undefined;
    if (disclosure) {
      manualExpansion.current = disclosure.manual_expansion;
      applyExpandedEventKey(disclosure.expanded_event_key);
      applyEventSelection(disclosure.selected_event_key, disclosure.inspector_open);
    }
  }, [applyEventSelection, applyExpandedEventKey, beginWindowRead, clearTrajectoryPages, releaseSession]);

  const applyConversationUpdateLevel = useCallback((level: ConversationUpdateLevel) => {
    if (level === conversationUpdateLevelRef.current) return;
    conversationUpdateLevelRef.current = level;
    windows.clear();
    projectionEpoch.current += 1;
    initialRead.current = null;
    eventsRequest.current += 1;
    const sessionKey = selectedSessionKeyRef.current;
    if (sessionKey) {
      // Auxiliary work-group interests must not reuse their identity after a
      // mode switch; a late group read still needs to release its old ID.
      for (const previousLevel of ["final", "messages", "steps", "all"] as const) {
        const release = displayCache.current.release(sessionKey, previousLevel);
        if (release) void releaseSession(release).catch(() => {});
      }
      semanticLive.current.delete(sessionKey);
      const cached = displayCache.current.get(sessionKey, level);
      // Level coverage is independent. Keep disclosure/resource and reading
      // state; only the chosen projection can replace the conversation rows.
      pushedPage.current = null;
      pendingLiveReset.current = false;
      uncommittedLiveReset.current = false;
      eventRead.current = null;
      queuedRefresh.current = null;
      liveRefresh.current = true;
      setEvents(cached?.events ?? []);
      setCursors(pageCursors(cached));
      setTotalEvents(cached?.total_events ?? null);
      setHistoryStatus(cached?.history_status ?? null);
      setOlderLoading(false);
      setNewerLoading(false);
      setEventsLoading(!cached);
      setEventsError(null);
    }
  }, [releaseSession]);

  // Settings and the quick control share one preference. Retire the old
  // projection before passive history/live effects observe the new level.
  useLayoutEffect(() => {
    applyConversationUpdateLevel(conversationUpdateLevel);
  }, [applyConversationUpdateLevel, conversationUpdateLevel]);

  const setConversationUpdateLevel = useCallback((level: ConversationUpdateLevel) => {
    applyConversationUpdateLevel(level);
    updatePreferences({ conversation_update_level: level });
  }, [applyConversationUpdateLevel, updatePreferences]);

  const closeInspector = useCallback(() => {
    const trigger = inspectorTriggerRef.current;
    const fallbackEventKey = selectedEventKeyRef.current;
    detailRequest.current += 1;
    detailOwnerKeyRef.current = null;
    setInspectorOpen(false);
    setDetailOwnerKey(null);
    setDetail(null);
    setDetailLoading(false);
    setDetailError(null);
    window.requestAnimationFrame(() => {
      if (trigger?.isConnected) {
        trigger.focus();
      } else if (fallbackEventKey) {
        document.getElementById(eventButtonId(fallbackEventKey))?.focus();
      }
    });
  }, []);

  const updateSessionChildren = useCallback(
    (
      parentSessionKey: string,
      update: (current: SessionChildrenState | undefined) => SessionChildrenState,
    ) => {
      const next = new Map(sessionChildrenRef.current);
      next.set(parentSessionKey, update(next.get(parentSessionKey)));
      sessionChildrenRef.current = next;
      setSessionChildren(next);
    },
    [],
  );

  const clearSessionChildren = useCallback(() => {
    lists.clear(true);
    for (const key of previousListRows.current.keys()) if (key !== null) previousListRows.current.delete(key);
    sessionChildrenGeneration.current += 1;
    sessionChildRequests.current.clear();
    const next = new Map<string, SessionChildrenState>();
    sessionChildrenRef.current = next;
    setSessionChildren(next);
  }, [lists]);

  // A notification or accepted timeline may already have patched a visible
  // row. Preserve that row when a list edit only changed one of its neighbors.
  const listRows = useCallback((parent: string | null, rows: SessionSummary[]) => {
    const previous = new Map(previousListRows.current.get(parent)?.map((row) => [row.session_key, row]));
    previousListRows.current.set(parent, rows);
    return (visible: SessionSummary[]) => {
      const displayed = new Map(visible.map((row) => [row.session_key, row]));
      return rows.map((row) => previous.get(row.session_key) === row ? displayed.get(row.session_key) ?? row : row);
    };
  }, []);
  const showRootPage = useCallback((page: import("./types").ListSessionsResponse) => {
    setSessions(listRows(null, page.sessions));
    setSessionsCursor(page.next_cursor);
    setSourceErrors(page.source_errors);
    setPendingProviders(page.pending_providers);
    setSessionsError(null);
  }, [listRows]);
  lists.onPage = (parent, page) => {
    if (!mounted.current) return;
    if (parent === null) { showRootPage(page); return; }
    const merge = listRows(parent, page.sessions);
    updateSessionChildren(parent, (current) => ({ sessions: merge(current?.sessions ?? []),
      next_cursor: page.next_cursor, is_loading: false, is_loading_more: false, error: null }));
  };
  lists.onError = (parent, error) => {
    if (parent === null) setSessionsError(errorMessage(error));
    else updateSessionChildren(parent, (previous) => ({ sessions: previous?.sessions ?? [],
      next_cursor: previous?.next_cursor ?? null, is_loading: false, is_loading_more: false, error: errorMessage(error) }));
  };

  const requestSessionChildPage = useCallback(
    (parentSessionKey: string, cursor: string | null, retry: boolean) => {
      const current = sessionChildrenRef.current.get(parentSessionKey);
      if (cursor !== null) {
        if (
          !current
          || current.next_cursor !== cursor
          || current.is_loading
          || current.is_loading_more
        ) {
          return;
        }
      } else if (current && (current.is_loading || current.is_loading_more || (!retry && lists.limit(parentSessionKey)))) {
        return;
      }

      const generation = sessionChildrenGeneration.current;
      const requestId = ++nextChildRequest.current;
      sessionChildRequests.current.set(parentSessionKey, requestId);
      updateSessionChildren(parentSessionKey, (existing) => ({
        sessions: existing?.sessions ?? [],
        next_cursor: existing?.next_cursor ?? null,
        is_loading: cursor === null,
        is_loading_more: cursor !== null,
        error: null,
      }));

      const limit = lists.limit(parentSessionKey) || Math.max(SESSION_PAGE_SIZE, current?.sessions.length ?? 0);
      void lists.open(parentSessionKey, undefined, cursor ? limit + SESSION_PAGE_SIZE : limit)
        .then((response) => {
          if (
            sessionChildrenGeneration.current !== generation
            || sessionChildRequests.current.get(parentSessionKey) !== requestId
          ) {
            return;
          }
          const previous = previousListRows.current.get(parentSessionKey);
          const merge = listRows(parentSessionKey, response.sessions);
          updateSessionChildren(parentSessionKey, (existing) => {
            const displayed = existing?.sessions ?? [];
            const sessions = merge(displayed);
            // Opening a verified child from a conversation may place it beyond
            // this parent's loaded prefix. Preserve only that optimistic row.
            const selected = displayed.find((row) => row.session_key === selectedSessionKeyRef.current);
            if (selected && !previous?.some((row) => row.session_key === selected.session_key)
              && !sessions.some((row) => row.session_key === selected.session_key)) {
              sessions.push(selected);
              sessions.sort(compareSessionChildren);
            }
            return { sessions, next_cursor: response.next_cursor, is_loading: false, is_loading_more: false, error: null };
          });
        })
        .catch((error: unknown) => {
          if (
            sessionChildrenGeneration.current !== generation
            || sessionChildRequests.current.get(parentSessionKey) !== requestId
          ) {
            return;
          }
          updateSessionChildren(parentSessionKey, (existing) => ({
            sessions: existing?.sessions ?? [],
            next_cursor: existing?.next_cursor ?? null,
            is_loading: false,
            is_loading_more: false,
            error: errorMessage(error),
          }));
        })
        .finally(() => {
          if (
            sessionChildrenGeneration.current === generation
            && sessionChildRequests.current.get(parentSessionKey) === requestId
          ) {
            sessionChildRequests.current.delete(parentSessionKey);
          }
        });
    },
    [listRows, lists, updateSessionChildren],
  );

  const loadSessionChildren = useCallback((parentSessionKey: string) => {
    requestSessionChildPage(parentSessionKey, null, false);
  }, [requestSessionChildPage]);

  const releaseSessionChildren = useCallback((parentSessionKey: string) => {
    lists.drop(parentSessionKey);
    previousListRows.current.delete(parentSessionKey);
    if (!sessionChildRequests.current.delete(parentSessionKey)) return;
    const page = sessionChildrenRef.current.get(parentSessionKey);
    if (page) updateSessionChildren(parentSessionKey, () => ({ ...page, is_loading: false, is_loading_more: false }));
  }, [lists, updateSessionChildren]);

  const retrySessionChildren = useCallback((parentSessionKey: string) => {
    const current = sessionChildrenRef.current.get(parentSessionKey);
    requestSessionChildPage(parentSessionKey, current?.next_cursor ?? null, true);
  }, [requestSessionChildPage]);

  const loadMoreSessionChildren = useCallback((parentSessionKey: string) => {
    const cursor = sessionChildrenRef.current.get(parentSessionKey)?.next_cursor;
    if (cursor) {
      requestSessionChildPage(parentSessionKey, cursor, false);
    }
  }, [requestSessionChildPage]);

  const applyQuestionPage = useCallback((sessionKey: string, questions: OutstandingQuestion[] | undefined) => {
    setOutstandingQuestions(questions ?? []);
    if (questions === undefined) {
      setPageQuestionAttention(undefined);
      return;
    }
    const question_attention = { required_count: 0, available_count: 0 };
    for (const question of questions) {
      if (question.requires_input) question_attention.required_count += question.unanswered_count;
      else question_attention.available_count += question.unanswered_count;
    }
    setPageQuestionAttention(question_attention);
    const update = (session: SessionSummary) => session.session_key === sessionKey
      ? { ...session, question_attention }
      : session;
    // Event pages are fresher than the background catalog. Keep cached child
    // rows in sync too, so switching sessions cannot restore their old badge.
    setSessions((current) => current.map(update));
    setSelectedSessionMetadata((current) => current ? update(current) : current);
    const children = new Map(sessionChildrenRef.current);
    let childrenChanged = false;
    for (const [parent, state] of children) {
      if (state.sessions.some((session) => session.session_key === sessionKey)) {
        children.set(parent, { ...state, sessions: state.sessions.map(update) });
        childrenChanged = true;
      }
    }
    if (childrenChanged) {
      sessionChildrenRef.current = children;
      setSessionChildren(children);
    }
  }, []);

  // Source subscriptions own running state while indexing catches up. Apply
  // this at display time so root/child pages and compact notifications cannot
  // overwrite it with an older indexed snapshot.
  const runningRevision = displayCache.current.runningRevision;
  const previewRevision = displayCache.current.previewRevision;
  const projectSession = useCallback((session: SessionSummary): SessionSummary => {
    const live = windows.liveCache(session.session_key);
    const liveRunning = live.liveRunning(session.session_key);
    const activity = backgroundUpdates.cache.activity(session.session_key);
    const compactPreview = backgroundUpdates.cache.preview(session.session_key);
    const activePreview = live.liveAssistantPreview(session.session_key);
    const latest_assistant_preview = backgroundUpdates.cache.isRemoved(session.session_key) ? null
      : activePreview !== undefined ? activePreview : (compactPreview !== undefined ? compactPreview
        : displayCache.current.assistantPreview(session.session_key) ?? session.latest_assistant_preview);
    const is_running = liveRunning ?? activity?.is_running ?? session.is_running;
    const has_running_descendant = liveRunning === false ? false : activity?.has_running_descendant ?? session.has_running_descendant;
    const question_attention = pageQuestionAttention !== undefined && session.session_key === selectedSessionKey
      ? pageQuestionAttention : activity?.question_attention ?? session.question_attention;
    return is_running === session.is_running && has_running_descendant === session.has_running_descendant
      && latest_assistant_preview === session.latest_assistant_preview && question_attention === session.question_attention
      ? session : { ...session, is_running, has_running_descendant, question_attention, latest_assistant_preview };
  }, [pageQuestionAttention, selectedSessionKey, runningRevision, previewRevision, subscriptionRevision, backgroundUpdates.cache, backgroundUpdates.revision, windows]);
  const displayedSessions = useMemo(() => {
    const projectRows = (rows: SessionSummary[]) => {
      const next = rows.map(projectSession);
      return next.some((row, index) => row !== rows[index]) ? next : rows;
    };
    let childrenChanged = false;
    const children = new Map([...sessionChildren].map(([parent, state]) => {
      const rows = projectRows(state.sessions);
      childrenChanged ||= rows !== state.sessions;
      return [parent, rows === state.sessions ? state : { ...state, sessions: rows }] as const;
    }));
    return { sessions: projectRows(sessions), children: childrenChanged ? children : sessionChildren };
  }, [projectSession, sessionChildren, sessions]);
  const selectedSession = useMemo(() => findKnownSession(displayedSessions.sessions, displayedSessions.children, selectedSessionKey)
    ?? (selectedSessionMetadata?.session_key === selectedSessionKey ? projectSession(selectedSessionMetadata) : null),
    [displayedSessions, selectedSessionKey, selectedSessionMetadata, projectSession]);
  // Live runs and question answers can update a visible row before the host
  // publishes its departure from the index-backed queue.
  const queuedSessions = useMemo(() => activityFilter === "all" ? displayedSessions.sessions
    : displayedSessions.sessions.filter((session) => matchesSessionActivity(session, activityFilter)), [activityFilter, displayedSessions.sessions]);
  useSessionView(selectedSessionKey, selectedSession, sessions, sessionChildren, visible);

  const applySessionOrder = useCallback((order: SessionOrder) => {
    if (order === sessionOrderRef.current) return;
    sessionOrderRef.current = order;
    sessionsRequest.current += 1;
    sessionListInFlight.current = null;
    setSessions((current) => [...current].sort(order === "project" ? compareProjects : compareActivity));
    setSessionsCursor(null);
    setSelectedSessionMetadata(selectedSession);
  }, [selectedSession]);
  useLayoutEffect(() => {
    applySessionOrder(sessionOrder);
  }, [applySessionOrder, sessionOrder]);

  const sourceKey = selectedSession?.session_key;
  const sourceId = selectedSession?.session_id;
  const sourceProvider = selectedSession?.provider;
  const openRelatedSession = useCallback((sourceSessionKey: string, target: SessionSummary) => {
    // The target came from an activity event in this exact source timeline.
    // Ignore a stale card after the user has already selected another session.
    if (selectedSessionKeyRef.current !== sourceSessionKey || sourceKey !== sourceSessionKey) {
      return;
    }
    const isDirectChild = target.session_key !== sourceSessionKey
      && target.provider === sourceProvider
      && target.is_subagent
      && target.parent_session_id === sourceId;
    if (isDirectChild) {
      updateSessionChildren(sourceSessionKey, (existing) => ({
        sessions: mergeSessions(existing?.sessions ?? [], [target]).sort(compareSessionChildren),
        next_cursor: existing?.next_cursor ?? null,
        is_loading: existing?.is_loading ?? false,
        is_loading_more: existing?.is_loading_more ?? false,
        error: existing?.error ?? null,
      }));
      // Fetch the normal sidebar page for verified direct children only.
      // Parent, sibling, and deeper sender links must not rewrite this tree.
      requestSessionChildPage(sourceSessionKey, null, true);
    }
    applySessionSelection(target.session_key, target);
    setMobileSidebarOpen(false);
  }, [applySessionSelection, requestSessionChildPage, sourceId, sourceKey, sourceProvider, updateSessionChildren]);

  const selectFromList = useRef(applySessionSelection);
  selectFromList.current = applySessionSelection;
  useEffect(() => {
    if (!sessionIndexListenerReady) {
      return;
    }
    const scope = JSON.stringify([providerKey, debouncedSearch]);
    const scopeChanged = previousSessionFilter.current?.scope !== scope;
    const filtersChanged = scopeChanged || previousSessionFilter.current?.activity !== activityFilter;
    const requestId = ++sessionsRequest.current;
    const selectionRevision = createdSelectionRevision.current;
    sessionListInFlight.current = null;
    previousSessionFilter.current = { scope, activity: activityFilter };
    setSessionsLoadingMore(false);
    if (enabledProviders.size === 0) {
      lists.drop(null);
      previousListRows.current.delete(null);
      clearSessionChildren();
      setSessions([]);
      setSessionsCursor(null);
      setSessionsLoading(false);
      setSessionsError(null);
      setSourceErrors([]);
      setPendingProviders([]);
      // An explicitly opened created session can sit outside sidebar filters.
      // Changing filters clears the prior selection.
      if (filtersChanged) selectFromList.current(null);
      return;
    }

    setSessionsLoading(true);
    setSessionsError(null);
    sessionListInFlight.current = requestId;
    const limit = filtersChanged ? SESSION_PAGE_SIZE : lists.limit(null) || SESSION_PAGE_SIZE;
    void lists.open(null, sessionQuery, limit)
      .then((response) => {
        if (sessionsRequest.current !== requestId) {
          return;
        }
        showRootPage(response);
        if (filtersChanged) {
          // Root responses deliberately omit lazy child rows. Replace the
          // tree only once the changed query is accepted, retaining an
          // explicit root selection only when it still belongs to the new
          // first page. Edits to the same list preserve its cached tree.
          clearSessionChildren();
          const currentSelection = selectedSessionKeyRef.current;
          const selectedRootIsVisible = currentSelection !== null
            && response.sessions.some((session) => session.session_key === currentSelection);
          if (scopeChanged && createdSelectionRevision.current === selectionRevision) selectFromList.current(selectedRootIsVisible ? currentSelection : null);
        } else {
          selectFromList.current(preserveSessionSelection(selectedSessionKeyRef.current));
        }
      })
      .catch((error: unknown) => {
        if (sessionsRequest.current === requestId) {
          if (filtersChanged) {
            clearSessionChildren();
            setSessions([]);
            setSessionsCursor(null);
            setSourceErrors([]);
            setPendingProviders([]);
            if (scopeChanged) selectFromList.current(null);
          }
          setSessionsError(errorMessage(error));
        }
      })
      .finally(() => {
        if (sessionsRequest.current === requestId) {
          setSessionsLoading(false);
        }
        finishSessionListRequest(requestId);
      });
  }, [
    clearSessionChildren,
    activityFilter,
    debouncedSearch,
    enabledProviders,
    lists,
    finishSessionListRequest,
    showRootPage,
    providerKey,
    sessionQuery,
    sessionIndexListenerReady,
    sessionsAttempt,
  ]);

  useEffect(() => {
    if (selectedSessionKeyRef.current !== selectedSessionKey || conversationUpdateLevelRef.current !== conversationUpdateLevel) return;
    const opening = initialRead.current;
    initialRead.current = null;
    const requestId = ++eventsRequest.current;
    // An acknowledgement belongs to one exact newest-page request. A retry
    // or selected-session change invalidates any response that has not yet
    // reached a committed React render.
    setAcceptedInitialEventPage(null);
    if (!selectedSessionKey) return;

    // A failed or superseded replacement keeps its reset semantics until commit.
    const reset = !opening && (pendingLiveReset.current || uncommittedLiveReset.current);
    const isLiveRefresh = !opening && (liveRefresh.current || reset);
    if (!opening) {
      liveRefresh.current = false;
      pendingLiveReset.current = false;
      uncommittedLiveReset.current = reset;
      if (isLiveRefresh) {
        if (reset || !semanticLive.current.has(selectedSessionKey)) invalidateTrajectoryPages(false);
      } else {
        clearTrajectoryPages();
        setCursors(pageCursors(null));
        setTotalEvents(null);
        setHistoryStatus(null);
        setOutstandingQuestions([]);
        setPageQuestionAttention(undefined);
        setQuestionNavigation(null);
      }
      setOlderLoading(false);
      setNewerLoading(false);
      setEventsError(null);
      setEventsLoading(true);
      eventRead.current = "refresh";
    }

    const refreshExpansionRevision = expansionRevision.current;
    const { page, preview: previewReadToken } = opening
      ?? beginWindowRead(selectedSessionKey, isLiveRefresh ? "refresh" : "initial");
    // Only recover a missing reading anchor. Following a rolling tail must
    // never reopen the page that just scrolled out of the window.
    const retainedStart = isLiveRefresh && !followingLive.current
      ? eventsRef.current.find(isVisiblePrompt) ?? eventsRef.current[0]
      : undefined;
    void page
      .then(async (response) => {
        if (eventsRequest.current !== requestId) {
          return;
        }
        const saved = readReadingPosition(selectedSessionKey);
        // A cold open only searches history for a deliberately paged view.
        // A different tab can save its own reading line under the same key.
        const recover = isLiveRefresh
          ? !followingLive.current && saved && eventsRef.current.some((row) => matchesReadingAnchor(row, saved.anchors[0]))
          : saved?.window_cursor;
        const bookmark = saved && !saved.at_end && recover ? saved
          : retainedStart ? {
            anchors: [{ slot_key: retainedStart.slot_key ?? retainedStart.event_key,
              type: retainedStart.type, timestamp: retainedStart.timestamp, top: 0 }],
          } : null;
        // Live edits can fold or remove the row at the reading line. When
        // the start cursor hasn't moved, the missing row cannot have scrolled
        // into an older page. Keep the surviving on-screen anchors instead.
        const sameRange = isLiveRefresh && !windowCursor && olderCursor === response.previous_cursor;
        if (bookmark && !sameRange && !response.scope?.window_cursor && pendingQuestion.current?.session_key !== selectedSessionKey) {
          response = await loadReadingWindow(selectedSessionKey, bookmark, loadDisplayPage,
            () => eventsRequest.current === requestId, response);
          if (eventsRequest.current !== requestId) return;
          // A removed bookmark can fall back to an earlier search result.
          // Its subscription must match the rows we are about to display.
          if (displayCache.current.get(selectedSessionKey, conversationUpdateLevel) !== response) {
            displayCache.current.restoreScope(selectedSessionKey, response.scope);
            response = await refreshEventWindow(selectedSessionKey, loadDisplayPage);
            if (eventsRequest.current !== requestId) return;
          }
        }
        if (!isLiveRefresh) {
          const position = saved;
          const last = response.events[response.events.length - 1];
          const following = !response.next_cursor && (!position || (position.at_end && !!last && position.last_event === readingEventKey(last)));
          followingLive.current = following;
          setIsFollowingLive(following);
          setPendingLiveActivity(!!position && !!last && position.last_event !== readingEventKey(last));
        }
        const active = reset ? workingTrajectoryEvent(response.events) : undefined;
        let replacement: { trajectory_key: string; page: TrajectoryEventPageResponse } | null = null;
        let finishedExpandedTurn = false;
        while (isLiveRefresh && reset) {
          const revision = expansionRevision.current;
          const expanded = eventsRef.current.find((event) => event.event_key === expandedEventKeyRef.current);
          // Disclosure state can stay open for a surviving trajectory slot.
          // Its old child rows and detail ownership are never reused on reset.
          const retained = expanded?.type === "trajectory"
            ? response.events.find((event) => (event.slot_key ?? event.event_key) === (expanded.slot_key ?? expanded.event_key)
              && event.type === "trajectory" && event.provider === expanded.provider)
            : undefined;
          finishedExpandedTurn = followingLive.current && expanded?.event_key === workingTrajectory.current
            && expanded?.trajectory?.status === "working" && retained?.trajectory?.status === "complete";
          const autoOpen = followingLive.current && (!manualExpansion.current
            || (revision === refreshExpansionRevision && active?.event_key !== workingTrajectory.current));
          const target = (finishedExpandedTurn ? undefined : retained) ?? (autoOpen ? active : undefined);
          replacement = null;
          if (!target) break;
          const selectionIsCurrent = () => expansionRevision.current === revision
            && (target === retained || followingLive.current);
          // Publish replacement summaries and complete group contents together;
          // preserve the last good view until every child page arrives.
          let refreshed: TrajectoryEventPageResponse;
          try {
            refreshed = await loadCompleteTrajectory({
              session_key: selectedSessionKey,
              trajectory_key: target.event_key,
              direction: target.trajectory?.status === "working"
                ? "backward" : "forward",
              limit: TRAJECTORY_TRANSPORT_PAGE_SIZE,
            }, loadWorkPage,
            () => eventsRequest.current === requestId && selectionIsCurrent());
          } catch (error: unknown) {
            if (eventsRequest.current !== requestId) return;
            if (!selectionIsCurrent()) continue;
            throw error;
          }
          if (eventsRequest.current !== requestId) return;
          // A disclosure click during loading wins over the staged choice.
          if (!selectionIsCurrent()) continue;
          replacement = { trajectory_key: target.event_key, page: refreshed };
          break;
        }
        if (reset) {
          // Publish the replacement as one React update. Old source positions
          // cannot continue to own expanded detail or Inspector selection.
          uncommittedLiveReset.current = false;
          clearTrajectoryPages();
          applyEventSelection(null, false);
          workingTrajectory.current = active?.event_key ?? null;
          if (finishedExpandedTurn) manualExpansion.current = false;
          applyExpandedEventKey(replacement?.trajectory_key ?? null);
          if (replacement) {
            const ready = replacement;
            updateTrajectoryPage(selectedSessionKey, ready.trajectory_key, () => ({
              ...emptyTrajectoryEventPageState(),
              events: ready.page.events,
              total_events: ready.page.total_events,
              has_loaded: true,
            }));
          }
        }
        const changed = displayCache.current.commit(selectedSessionKey, response);
        if (isLiveRefresh && eventsRef.current[0] && !reset
          && response.events[0]?.event_key !== eventsRef.current[0].event_key) {
          retainWindow(selectedSessionKey, response.events);
        }
        displayCache.current.rememberLoadedPage(selectedSessionKey, response);
        if (conversationUpdateLevel !== "final") {
          backgroundUpdates.rememberPage(selectedSessionKey, displayCache.current.assistantPreview(selectedSessionKey), previewReadToken);
        }
        if (isLiveRefresh && !reset && changed && semanticLive.current.has(selectedSessionKey)) {
          refreshChangedDetails(selectedSessionKey, changed);
        } else {
          // Without an active subscription, a fresh read can have the same
          // summaries while expanded tool output or group members have changed.
          invalidateEventDetails(isLiveRefresh && !reset);
          if (isLiveRefresh && !reset) invalidateTrajectoryPages(true);
        }
        const sourceError = (response as import("./types").EventPageResponse & { error?: string }).error;
        if (sourceError) setEventsError(sourceError);
        setEvents(response.events);
        setCursors(pageCursors(response));
        setTotalEvents(response.total_events);
        setHistoryStatus(response.history_status);
        setFollowError(response.follow_error ?? null);
        applyQuestionPage(selectedSessionKey, response.outstanding_questions);
        setInitialPageSessionKey(selectedSessionKey);
        if (pendingQuestion.current?.session_key === selectedSessionKey) {
          const { event_key } = pendingQuestion.current;
          pendingQuestion.current = null;
          const question = response.outstanding_questions?.find((row) => !event_key || event_key === row.event_key);
          if (question) {
            manualExpansion.current = true;
            expansionRevision.current += 1;
            applyExpandedEventKey(question.event_key);
            setQuestionNavigation((current) => ({ event_key: question.event_key, revision: (current?.revision ?? 0) + 1 }));
          }
        }
        applyEventSelection(
          preserveEventSelection(selectedEventKeyRef.current, response.events)
            ?? (selectedEventKeyRef.current && displayCache.current.activityGroupForEvent(selectedSessionKey, selectedEventKeyRef.current)
              ? selectedEventKeyRef.current : null),
          false,
        );
        if (response.attention_revision && !response.next_cursor) {
          setAcceptedInitialEventPage({
            sessionKey: selectedSessionKey,
            requestId,
            attentionRevision: response.attention_revision,
          });
        }
      })
      .catch((error: unknown) => {
        if (!(error instanceof SupersededSessionOpen) && eventsRequest.current === requestId) {
          setEventsError(errorMessage(error));
        }
      })
      .finally(() => {
        if (eventsRequest.current === requestId) {
          setEventsLoading(false);
          finishEventRead(selectedSessionKey);
        }
      });
  }, [
    applyEventSelection,
    applyExpandedEventKey,
    applyQuestionPage,
    beginWindowRead,
    finishEventRead,
    clearTrajectoryPages,
    eventsAttempt,
    invalidateEventDetails,
    invalidateTrajectoryPages,
    loadDisplayPage,
    loadWorkPage,
    refreshChangedDetails,
    retainWindow,
    selectedSessionKey,
    conversationUpdateLevel,
    updateTrajectoryPage,
  ]);

  useEffect(() => {
    if (!visible || !acceptedInitialEventPage) {
      return;
    }

    const { attentionRevision, requestId, sessionKey } = acceptedInitialEventPage;
    const matchesCommittedCurrentPage = (
      selectedSessionKey === sessionKey
      && selectedSessionKeyRef.current === sessionKey
      && initialPageSessionKey === sessionKey
      && eventsRequest.current === requestId
    );
    if (!matchesCommittedCurrentPage) {
      // A new selection or refresh won before this page was rendered. Do not
      // advance the seen cursor for a timeline the user never actually saw.
      setAcceptedInitialEventPage((current) => (
        current?.requestId === requestId ? null : current
      ));
      return;
    }

    if (!isFollowingLive || !followingLive.current) return;

    if (acknowledgedInitialPageRequest.current === requestId) {
      return;
    }
    // Consume the request before the asynchronous IPC call. This keeps a
    // Strict Mode effect replay or an unrelated render from issuing a second
    // acknowledgement for the same accepted page.
    acknowledgedInitialPageRequest.current = requestId;
    setAcceptedInitialEventPage((current) => (
      current?.requestId === requestId ? null : current
    ));
    acknowledgeAcceptedAttention(sessionKey, attentionRevision);
  }, [
    visible,
    acceptedInitialEventPage,
    isFollowingLive,
    acknowledgeAcceptedAttention,
    initialPageSessionKey,
    selectedSessionKey,
  ]);

  useEffect(() => {
    const requestId = ++detailRequest.current;
    setDetailError(null);

    if (!inspectorOpen || !selectedSessionKey || !selectedEventKey) {
      detailOwnerKeyRef.current = null;
      setDetailOwnerKey(null);
      setDetail(null);
      setDetailLoading(false);
      return;
    }

    const cacheKey = `${selectedSessionKey}:${selectedEventKey}`;
    if (detailOwnerKeyRef.current !== cacheKey) setDetail(null);
    detailOwnerKeyRef.current = cacheKey;
    setDetailOwnerKey(cacheKey);
    const cached = displayCache.current.resources.detail(selectedSessionKey, "inspect", selectedEventKey);
    if (cached) {
      setDetail(cached);
      setDetailLoading(false);
      return;
    }

    setDetailLoading(true);
    void requestInspection(selectedSessionKey, selectedEventKey)
      .then((response) => {
        if (detailRequest.current !== requestId) {
          return;
        }
        setDetail(response);
      })
      .catch((error: unknown) => {
        if (detailRequest.current === requestId) {
          setDetailError(errorMessage(error));
        }
      })
      .finally(() => {
        if (detailRequest.current === requestId) {
          setDetailLoading(false);
        }
      });
  }, [
    detailAttempt,
    detailRevision,
    inspectorOpen,
    requestInspection,
    selectedEventKey,
    selectedSessionKey,
  ]);

  useEffect(() => {
    const requestId = ++expandedDetailRequest.current;
    setExpandedDetailError(null);

    const expandedEvent = events.find((event) => event.event_key === expandedEventKey);
    if (!selectedSessionKey || !expandedEventKey || !expandedEventNeedsDetail(expandedEvent)) {
      expandedDetailOwnerKeyRef.current = null;
      setExpandedDetailOwnerKey(null);
      setExpandedDetail(null);
      setExpandedDetailLoading(false);
      return;
    }

    const cacheKey = `${selectedSessionKey}:${expandedEventKey}`;
    if (expandedDetailOwnerKeyRef.current !== cacheKey) setExpandedDetail(null);
    expandedDetailOwnerKeyRef.current = cacheKey;
    setExpandedDetailOwnerKey(cacheKey);
    const cached = readCachedDetail(detailCache.current, cacheKey);
    if (cached) {
      setExpandedDetail(cached);
      setExpandedDetailLoading(false);
      return;
    }

    setExpandedDetailLoading(true);
    void requestDetail(selectedSessionKey, expandedEventKey)
      .then((response) => {
        if (expandedDetailRequest.current === requestId) {
          setExpandedDetail(response);
        }
      })
      .catch((error: unknown) => {
        if (expandedDetailRequest.current === requestId) {
          setExpandedDetailError(errorMessage(error));
        }
      })
      .finally(() => {
        if (expandedDetailRequest.current === requestId) {
          setExpandedDetailLoading(false);
        }
      });
  }, [
    detailRevision,
    events,
    expandedDetailAttempt,
    expandedEventKey,
    requestDetail,
    selectedSessionKey,
  ]);

  useEffect(() => {
    if (!selectedSessionKey || !expandedEventKey) {
      return;
    }
    const event = events.find((candidate) => candidate.event_key === expandedEventKey);
    if (event?.type !== "trajectory") {
      return;
    }
    requestTrajectoryEventPage(
      selectedSessionKey,
      event.event_key,
      false,
    );
  }, [detailRevision, events, expandedEventKey, requestTrajectoryEventPage, selectedSessionKey]);

  useEffect(() => {
    const requestId = ++expandedTrajectoryDetailRequest.current;
    if (!selectedSessionKey || !expandedEventKey) return;
    const pages = trajectoryPages.get(selectedSessionKey);
    const children = pages?.get(expandedEventKey)?.events.flatMap((child) => child.type === "activity_group"
      ? pages.get(child.event_key)?.events ?? [] : [child]) ?? [];
    for (const child of children) {
      if (!activeDetailKeys.current.includes(child.event_key) || !expandedEventNeedsDetail(child)) continue;
      const cacheKey = `${selectedSessionKey}:${child.event_key}`;
      const cached = readCachedDetail(detailCache.current, cacheKey);
      setExpandedActivities((current) => {
        const next = new Map(current);
        next.set(child.event_key, { detail: cached ?? current.get(child.event_key)?.detail ?? null,
          error: null, is_loading: !cached });
        return next;
      });
      if (cached) continue;
      void requestDetail(selectedSessionKey, child.event_key).then((detail) => {
        if (expandedTrajectoryDetailRequest.current !== requestId) return;
        setExpandedActivities((current) => new Map(current).set(child.event_key,
          { detail, error: null, is_loading: false }));
      }).catch((error: unknown) => {
        if (expandedTrajectoryDetailRequest.current !== requestId) return;
        setExpandedActivities((current) => new Map(current).set(child.event_key,
          { detail: current.get(child.event_key)?.detail ?? null, error: errorMessage(error), is_loading: false }));
      });
    }
  }, [detailRevision, expandedTrajectoryDetailAttempt, expandedActivityKeys,
    expandedEventKey, requestDetail, selectedSessionKey, trajectoryPages, detailSubscriptionKey]);

  useEffect(() => {
    if (!visible) return;
    function onKeyDown(event: KeyboardEvent) {
      if (event.key !== "Escape") {
        return;
      }
      if (mobileSidebarOpen) {
        setMobileSidebarOpen(false);
      } else if (inspectorOpen) {
        closeInspector();
      }
    }
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [visible, closeInspector, inspectorOpen, mobileSidebarOpen]);

  const selectedEvent = useMemo(() => {
    const timelineEvent = events.find((event) => event.event_key === selectedEventKey) ?? null;
    if (timelineEvent || !selectedSessionKey || !selectedEventKey) {
      return timelineEvent;
    }
    const pages = trajectoryPages.get(selectedSessionKey);
    if (!pages) {
      return null;
    }
    for (const page of pages.values()) {
      const trajectoryEvent = page.events.find((event) => event.event_key === selectedEventKey);
      if (trajectoryEvent) {
        return trajectoryEvent;
      }
    }
    return null;
  }, [events, selectedEventKey, selectedSessionKey, trajectoryPages]);
  const detailTargetKey = selectedSessionKey && selectedEventKey
    ? `${selectedSessionKey}:${selectedEventKey}`
    : null;
  const detailIsOwned = detailTargetKey !== null && detailOwnerKey === detailTargetKey;
  const expandedVisibleEvent = expandedEventKey === null
    ? null
    : events.find((event) => event.event_key === expandedEventKey) ?? null;
  const expandedEventIsVisible = expandedVisibleEvent !== null;
  const expandedDetailTargetKey = selectedSessionKey
    && expandedEventNeedsDetail(expandedVisibleEvent)
    ? `${selectedSessionKey}:${expandedEventKey}`
    : null;
  const expandedDetailIsOwned = expandedDetailTargetKey !== null
    && expandedDetailOwnerKey === expandedDetailTargetKey;
  const expandedTrajectoryChild = useMemo(() => {
    if (
      !selectedSessionKey
      || !expandedTrajectoryEvent
      || !expandedActivityKeys.has(expandedTrajectoryEvent.event_key)
      || expandedEventKey !== expandedTrajectoryEvent.trajectory_key
    ) {
      return null;
    }
    return trajectoryPages
      .get(selectedSessionKey)
      ?.get(expandedTrajectoryEvent.trajectory_key)
      ?.events.find((event) => event.event_key === expandedTrajectoryEvent.event_key)
      ?? null;
  }, [expandedActivityKeys, expandedEventKey, expandedTrajectoryEvent, selectedSessionKey, trajectoryPages]);
  const currentActivity = expandedTrajectoryChild
    ? expandedActivities.get(expandedTrajectoryChild.event_key) : null;
  const expandedTrajectoryDetail = currentActivity?.detail ?? null;
  const expandedTrajectoryDetailError = currentActivity?.error ?? null;
  const expandedTrajectoryDetailLoading = expandedTrajectoryChild !== null
    && expandedEventNeedsDetail(expandedTrajectoryChild) && (currentActivity?.is_loading ?? true);

  const toggleProvider = useCallback((provider: ViewerProvider) => {
    sessionsRequest.current += 1;
    setSessionsLoading(true);
    setEnabledProviders((current) => {
      const next = new Set(current);
      if (next.has(provider)) {
        next.delete(provider);
      } else {
        next.add(provider);
      }
      return next;
    });
  }, []);

  const changeSessionOrder = useCallback((order: SessionOrder) => {
    applySessionOrder(order);
    updatePreferences({ sidebar_order: order });
  }, [applySessionOrder, updatePreferences]);

  const changeSearch = useCallback((value: string) => {
    setSearchValue(value);
  }, []);

  const changeActivityFilter = useCallback((next: SessionActivityFilter) => {
    if (next === activityFilter) return;
    // A changed queue can contain children absent from the normal root list.
    // Retire its lease before accepting another push or displaying the new tab.
    sessionsRequest.current += 1;
    lists.drop(null);
    setSessions([]);
    setSessionsCursor(null);
    setSessionsError(null);
    setSessionsLoading(true);
    setActivityFilter(next);
  }, [activityFilter, lists]);

  const selectSession = useCallback((sessionKey: string) => {
    pendingQuestion.current = null;
    applySessionSelection(sessionKey, findKnownSession(displayedSessions.sessions, displayedSessions.children, sessionKey) ?? undefined);
    setMobileSidebarOpen(false);
  }, [applySessionSelection, displayedSessions]);

  const clearSessionSelection = useCallback(() => {
    pendingQuestion.current = null;
    applySessionSelection(null);
    setMobileSidebarOpen(false);
  }, [applySessionSelection]);

  const openCreatedSession = useCallback((session: SessionSummary) => {
    // A creation can complete while the first filtered page is loading.
    // Accept that list's rows without letting its selection erase the new draft.
    createdSelectionRevision.current += 1;
    pendingQuestion.current = null;
    applySessionSelection(session.session_key, session);
    setMobileSidebarOpen(false);
  }, [applySessionSelection]);

  const openQuestion = useCallback((eventKey: string) => {
    const session_key = selectedSessionKeyRef.current;
    if (session_key && !eventsRef.current.some((row) => row.event_key === eventKey)) {
      pendingQuestion.current = { session_key, event_key: eventKey };
      showLiveActivity();
      return;
    }
    manualExpansion.current = true;
    expansionRevision.current += 1;
    applyExpandedEventKey(eventKey);
    setQuestionNavigation((current) => ({ event_key: eventKey, revision: (current?.revision ?? 0) + 1 }));
  }, [applyExpandedEventKey, showLiveActivity]);

  const selectQuestionSession = useCallback((sessionKey: string) => {
    if (sessionKey === selectedSessionKey && outstandingQuestions.length) {
      openQuestion(outstandingQuestions[0].event_key);
    } else {
      pendingQuestion.current = { session_key: sessionKey };
      displayCache.current.followLatest(sessionKey);
      applySessionSelection(sessionKey, findKnownSession(displayedSessions.sessions, displayedSessions.children, sessionKey) ?? undefined);
    }
    setMobileSidebarOpen(false);
  }, [applySessionSelection, displayedSessions, openQuestion, outstandingQuestions, selectedSessionKey]);

  const selectEvent = useCallback((eventKey: string) => {
    inspectorTriggerRef.current = document.getElementById(eventButtonId(eventKey));
    applyEventSelection(eventKey, true);
  }, [applyEventSelection]);

  const toggleEventExpanded = useCallback((eventKey: string) => {
    manualExpansion.current = true;
    expansionRevision.current += 1;
    applyExpandedEventKey(expandedEventKeyRef.current === eventKey ? null : eventKey);
  }, [applyExpandedEventKey]);

  const toggleTrajectoryEventExpanded = useCallback((trajectoryKey: string, eventKey: string) => {
    setExpandedActivityKeys((current) => {
      const next = new Set(current);
      if (next.has(eventKey)) next.delete(eventKey);
      else next.add(eventKey);
      return next;
    });
    setExpandedTrajectoryEvent({ trajectory_key: trajectoryKey, event_key: eventKey });
    setExpandedActivities((current) => {
      const next = new Map(current);
      next.delete(eventKey);
      return next;
    });
  }, []);

  const retryExpandedDetail = useCallback(() => setExpandedDetailAttempt((attempt) => attempt + 1), []);

  const retryExpandedTrajectoryDetail = useCallback((trajectoryKey: string, eventKey: string) => {
    setExpandedTrajectoryEvent({ trajectory_key: trajectoryKey, event_key: eventKey });
    setExpandedActivityKeys((current) => new Set(current).add(eventKey));
    setExpandedTrajectoryDetailAttempt((attempt) => attempt + 1);
  }, []);

  const loadActivityGroup = useCallback((groupKey: string) => {
    const sessionKey = selectedSessionKeyRef.current;
    if (sessionKey) requestTrajectoryEventPage(sessionKey, groupKey, false);
  }, [requestTrajectoryEventPage]);

  const retryTrajectoryEvents = useCallback((trajectoryKey: string) => {
    if (!selectedSessionKey) {
      return;
    }
    requestTrajectoryEventPage(selectedSessionKey, trajectoryKey, true);
  }, [requestTrajectoryEventPage, selectedSessionKey]);

  const toggleInspector = useCallback(() => {
    if (inspectorOpen) {
      closeInspector();
      return;
    }
    if (!selectedEventKeyRef.current) {
      return;
    }
    if (document.activeElement instanceof HTMLElement) {
      inspectorTriggerRef.current = document.activeElement;
    }
    setInspectorOpen(true);
  }, [closeInspector, inspectorOpen]);

  const loadMoreSessions = useCallback(() => {
    if (!sessionsCursor || sessionsLoading || sessionsLoadingMore || sessionListInFlight.current !== null) {
      return;
    }
    const requestGeneration = sessionsRequest.current;
    sessionListInFlight.current = requestGeneration;
    setSessionsLoadingMore(true);
    setSessionsError(null);
    void lists.open(null, sessionQuery, lists.limit(null) + SESSION_PAGE_SIZE)
      .then((response) => {
        if (sessionsRequest.current !== requestGeneration) {
          return;
        }
        showRootPage(response);
      })
      .catch((error: unknown) => {
        if (sessionsRequest.current === requestGeneration) {
          setSessionsError(errorMessage(error));
        }
      })
      .finally(() => {
        if (sessionsRequest.current === requestGeneration) {
          setSessionsLoadingMore(false);
        }
        finishSessionListRequest(requestGeneration);
      });
  }, [finishSessionListRequest, lists, showRootPage, sessionQuery, sessionsCursor, sessionsLoading, sessionsLoadingMore]);

  const canReadAhead = useCallback(() => {
    if (!selectedSessionKey || selectedSessionKeyRef.current !== selectedSessionKey
      || (selectedSession?.provider !== "codex" && selectedSession?.provider !== "pi")) return false;
    return semanticLive.current.has(selectedSessionKey)
      && windows.canPrepare(selectedSessionKey, conversationUpdateLevelRef.current);
  }, [selectedSessionKey, selectedSession?.provider, windows]);
  const prefetchWindow = useCallback((earlier: boolean) => {
    const cursor = earlier ? olderCursor : newerCursor;
    if (!cursor || !selectedSessionKey || eventRead.current || !canReadAhead()) return;
    windows.prefetch(selectedSessionKey, conversationUpdateLevelRef.current, cursor);
  }, [canReadAhead, windows, selectedSessionKey, olderCursor, newerCursor]);
  const moveWindow = useCallback((earlier: boolean) => {
    const cursor = earlier ? olderCursor : newerCursor;
    if (!selectedSessionKey || selectedSessionKeyRef.current !== selectedSessionKey || !cursor) return;
    if (eventRead.current) {
      // A pushed update can be committing at the same time as a wheel or
      // swipe. Keep one direction, never the cursor from before that update.
      if (eventRead.current === "refresh") setPendingMove({ epoch: projectionEpoch.current, earlier });
      return;
    }
    followingLive.current = false;
    setIsFollowingLive(false);
    const requestGeneration = eventsRequest.current;
    eventRead.current = "paging";
    const setLoading = earlier ? setOlderLoading : setNewerLoading;
    setLoading(true);
    setEventsError(null);
    setAcceptedInitialEventPage(null);
    const read = async () => {
      if (canReadAhead()) {
        const current = () => eventsRequest.current === requestGeneration && !followingLive.current;
        const page = await windows.move(selectedSessionKey, conversationUpdateLevelRef.current, cursor, earlier, current);
        if (!current()) throw new SupersededSessionOpen("Window move was superseded");
        if (page) {
          // Any queued push for the displaced interest belongs to its parked
          // replica. A later push for the incoming ID can still replace this page.
          if (pushedPage.current !== displayCache.current.get(selectedSessionKey, conversationUpdateLevelRef.current)) {
            pushedPage.current = null;
            if (queuedRefresh.current === "refresh" && !pendingLiveReset.current) queuedRefresh.current = null;
          }
          return page;
        }
      }
      return loadDisplayPage({ session_key: selectedSessionKey, history_cursor: cursor });
    };
    void read()
      .then((response) => {
        if (eventsRequest.current !== requestGeneration) return;
        const changed = displayCache.current.commit(selectedSessionKey, response);
        if (changed) refreshChangedDetails(selectedSessionKey, changed);
        retainWindow(selectedSessionKey, response.events);
        setEvents(response.events);
        setCursors(pageCursors(response));
        setTotalEvents(response.total_events);
        setHistoryStatus(response.history_status);
        setFollowError(response.follow_error ?? null);
        applyQuestionPage(selectedSessionKey, response.outstanding_questions);
        if (!response.next_cursor && response.attention_revision) {
          setAcceptedInitialEventPage({ sessionKey: selectedSessionKey, requestId: requestGeneration,
            attentionRevision: response.attention_revision });
        }
      })
      .catch((error: unknown) => {
        if (!(error instanceof SupersededSessionOpen) && eventsRequest.current === requestGeneration) {
          setEventsError(errorMessage(error));
        }
      })
      .finally(() => {
        if (eventsRequest.current === requestGeneration) {
          setLoading(false);
          finishEventRead(selectedSessionKey);
        }
      });
  }, [applyQuestionPage, canReadAhead, finishEventRead, loadDisplayPage, newerCursor, olderCursor, refreshChangedDetails, retainWindow, selectedSessionKey, windows]);
  useEffect(() => {
    if (!pendingMove || eventsLoading || eventRead.current) return;
    setPendingMove(null);
    if (pendingMove.epoch === projectionEpoch.current) moveWindow(pendingMove.earlier);
  }, [pendingMove, eventsLoading, moveWindow]);
  const loadOlderEvents = useCallback(() => moveWindow(true), [moveWindow]);
  const loadNewerEvents = useCallback(() => moveWindow(false), [moveWindow]);

  const retrySessions = useCallback(() => {
    // Preserve the old immediate SQLite reread so a previously committed
    // catalog remains visible, while also waking the actual provider indexer.
    setSessionsAttempt((attempt) => attempt + 1);
    void retrySessionIndex();
  }, [retrySessionIndex]);

  return {
    backgroundUpdatesScope: backgroundUpdates.scope,
    setBackgroundUpdatesScope: backgroundUpdates.changeScope,
    conversationUpdateLevel,
    setConversationUpdateLevel,
    backgroundUpdatesLevel: backgroundUpdates.level,
    setBackgroundUpdatesLevel: backgroundUpdates.changeLevel,
    backgroundUpdatesStatus: backgroundUpdates.status,
    sessionOrder,
    activityFilter,
    setActivityFilter: changeActivityFilter,
    setSessionOrder: changeSessionOrder,
    search,
    setSearch: changeSearch,
    enabledProviders,
    toggleProvider,
    sessions: queuedSessions,
    sessionChildren: displayedSessions.children,
    loadSessionChildren,
    releaseSessionChildren,
    retrySessionChildren,
    loadMoreSessionChildren,
    openRelatedSession,
    selectedSession,
    currentModel: selectedSessionKey ? displayCache.current.currentModel(selectedSessionKey) : undefined,
    selectedSessionKey,
    selectSession,
    clearSessionSelection,
    openCreatedSession,
    sessionsLoading,
    sessionsLoadingMore,
    sessionsError,
    sourceErrors,
    pendingProviders,
    sessionsCursor,
    retrySessions,
    loadMoreSessions,
    sessionIndexProgress,
    sessionIndexProgressLoading,
    sessionIndexProgressError,
    sessionIndexRetrying,
    retrySessionIndex,
    events,
    outstandingQuestions,
    questionNavigation,
    openQuestion,
    selectQuestionSession,
    eventsOwnerKey: selectedSessionKey,
    initialPageLoaded: selectedSessionKey !== null && initialPageSessionKey === selectedSessionKey,
    selectedEvent,
    selectedEventKey,
    selectEvent,
    expandedEventKey: expandedEventIsVisible ? expandedEventKey : null,
    toggleEventExpanded,
    trajectoryPages,
    retryTrajectoryEvents,
    loadActivityGroup,
    setActivityGroupVisibility,
    expandedTrajectoryKey: expandedTrajectoryChild ? expandedTrajectoryEvent?.trajectory_key ?? null : null,
    expandedTrajectoryEventKey: expandedTrajectoryChild ? expandedTrajectoryEvent?.event_key ?? null : null,
    expandedActivityKeys,
    expandedActivities,
    expandedTrajectoryDetail,
    expandedTrajectoryDetailLoading,
    expandedTrajectoryDetailError,
    toggleTrajectoryEventExpanded,
    retryExpandedTrajectoryDetail,
    expandedDetail: expandedDetailIsOwned ? expandedDetail : null,
    expandedDetailLoading: expandedDetailTargetKey !== null
      && (!expandedDetailIsOwned || expandedDetailLoading),
    expandedDetailError: expandedDetailIsOwned ? expandedDetailError : null,
    retryExpandedDetail,
    eventsLoading,
    olderLoading,
    newerLoading,
    eventsError: selectedSessionKey ? eventsError : null,
    followError,
    olderCursor,
    newerCursor,
    windowCursor,
    totalEvents,
    historyStatus,
    retryEvents: () => setEventsAttempt((attempt) => attempt + 1),
    pendingLiveActivity,
    showLiveActivity,
    refreshSessionAfterInput,
    setFollowingLive,
    loadOlderEvents,
    loadNewerEvents,
    prefetchWindow,
    inspectorOpen,
    closeInspector,
    toggleInspector,
    mobileSidebarOpen,
    setMobileSidebarOpen,
    detail: detailIsOwned ? detail : null,
    detailLoading: inspectorOpen && detailTargetKey !== null && (!detailIsOwned || detailLoading),
    detailError: detailIsOwned ? detailError : null,
    retryDetail: () => {
      if (!selectedSessionKey || !selectedEventKey) return;
      displayCache.current.resources.set(selectedSessionKey, "inspect", selectedEventKey, { status: "stale" });
      setDetailAttempt((attempt) => attempt + 1);
    },
  };
}
