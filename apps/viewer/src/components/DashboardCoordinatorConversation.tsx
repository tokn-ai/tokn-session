import { useId, useLayoutEffect, useMemo, useRef, useState } from "react";
import { DASHBOARD_COORDINATOR_PROBLEMS } from "../lib/dashboardCoordinatorErrors";
import { createUuid } from "../lib/id";
import { formatTimestamp } from "../lib/state";
import {
  cancelDashboardCoordinatorConversationObservation, observeDashboardCoordinatorConversation,
  readDashboardCoordinatorInteractions, respondDashboardCoordinatorInteraction,
} from "../lib/tauri";
import type {
  DashboardCoordinatorConversation as Conversation, DashboardCoordinatorConversationRequest, DashboardCoordinatorConversationUpdate,
} from "../lib/types";
import type { ScopedSessionInteractions } from "../lib/useSessionInteractions";
import { SessionInteractions } from "./SessionInteractions";
import { dashboardErrorCode } from "./DashboardWorktreeInspection";

const WATCH_RETRY_MS = 125;
const WATCH_RETRIES = 8;

const PROBLEMS = {
  access_revoked: "This profile no longer has access to the Dashboard project.",
  closed: "Reconnect to open your private conversation.",
  invalid_profile: "This Dashboard profile changed. Reconnect to open your private conversation.",
  coordinator_changed: "Your private coordinator changed. Reopen the conversation to continue.",
  coordinator_unavailable: "Could not follow the local coordinator. Reopen the conversation to try again.",
  coordinator_incompatible: DASHBOARD_COORDINATOR_PROBLEMS.coordinator_incompatible,
  unavailable: "Could not follow the private conversation. Reopen it to try again.",
  busy: "The coordinator is finishing another request. Reopen the conversation to try again.",
  protocol_error: "Tokn could not verify this private conversation.",
};

type ObservedConversation = {
  kind: "observed";
  value: Conversation | null;
  stale: boolean;
  generation: number;
  interactions_ready: boolean;
  refresh_key: number;
};
type ConversationView = { kind: "loading" }
  | ObservedConversation
  | { kind: "error"; code: keyof typeof PROBLEMS };
type Observation = {
  request: DashboardCoordinatorConversationRequest;
  can_interact: (generation: number) => boolean;
  fail: (code: keyof typeof PROBLEMS) => void;
};

export function DashboardCoordinatorConversation({ connection_id, coordinator_id, on_close, on_connection_lost }: {
  connection_id: string;
  coordinator_id: string;
  on_close: () => void;
  on_connection_lost?: (problem: "access_revoked" | "closed") => void;
}) {
  const heading_id = useId();
  const heading = useRef<HTMLHeadingElement>(null);
  const timeline = useRef<HTMLOListElement>(null);
  const follow_latest = useRef(true);
  const [view, setView] = useState<ConversationView>({ kind: "loading" });
  const loss = useRef(on_connection_lost);
  loss.current = on_connection_lost;
  const active = useRef<Observation | null>(null);
  const request = useMemo(() => ({ connection_id, coordinator_id }), [connection_id, coordinator_id]);
  const value = view.kind === "observed" ? view.value : null;
  const request_id = value?.request_id;
  const generation = view.kind === "observed" ? view.generation : 0;
  const paused = view.kind !== "observed" || !view.interactions_ready;

  useLayoutEffect(() => { heading.current?.focus(); }, []);
  useLayoutEffect(() => {
    if (timeline.current && follow_latest.current) timeline.current.scrollTop = timeline.current.scrollHeight;
  }, [value]);
  useLayoutEffect(() => {
    setView({ kind: "loading" });
    let watch_id: string;
    try {
      watch_id = createUuid();
    } catch {
      setView({ kind: "error", code: "protocol_error" });
      return;
    }
    let pin: string | undefined;
    let stopped = false;
    let retry: ReturnType<typeof setTimeout> | undefined;
    let observed: ObservedConversation = {
      kind: "observed", value: null, stale: false, generation: 0, interactions_ready: false, refresh_key: 0,
    };
    const source: Observation = {
      request,
      can_interact: (generation) => !stopped && observed.interactions_ready && observed.generation === generation,
      fail(code) {
        if (stopped) return;
        stop();
        setView({ kind: "error", code });
        if (code === "access_revoked" || code === "closed") loss.current?.(code);
      },
    };
    function stop() {
      if (stopped) return;
      stopped = true;
      clearTimeout(retry);
      if (active.current === source) active.current = null;
      void cancelDashboardCoordinatorConversationObservation({ connection_id, watch_id }).catch(() => {});
    }
    function receive(update: DashboardCoordinatorConversationUpdate) {
      if (stopped) return;
      if (update.type === "stale" || update.type === "snapshot" && update.conversation === null && observed.value !== null) {
        if (observed.stale) return;
        observed = { ...observed, stale: true, interactions_ready: false, generation: observed.generation + 1 };
      } else if (update.type === "snapshot") {
        const next = update.conversation;
        if (next && (next.coordinator_id !== coordinator_id || !next.request_id)) {
          source.fail("protocol_error");
          return;
        }
        if (next && pin && next.request_id !== pin) {
          source.fail("coordinator_changed");
          return;
        }
        if (next) pin = next.request_id;
        const refresh = next !== null && update.refresh_interactions;
        observed = {
          ...observed,
          value: next,
          stale: false,
          interactions_ready: next !== null && (observed.interactions_ready || refresh),
          refresh_key: observed.refresh_key + (refresh ? 1 : 0),
        };
      } else {
        source.fail("protocol_error");
        return;
      }
      setView(observed);
    }
    active.current = source;
    function start(remaining: number) {
      if (stopped) return;
      void observeDashboardCoordinatorConversation({ ...request, watch_id }, receive).then(
        () => source.fail("closed"),
        (error) => {
          if (stopped) return;
          const code = dashboardErrorCode(error, PROBLEMS);
          if (code === "busy" && remaining > 0) {
            // Native cancellation of the previous panel can arrive after this registration.
            retry = setTimeout(() => start(remaining - 1), WATCH_RETRY_MS);
          } else {
            source.fail(code);
          }
        },
      );
    }
    start(WATCH_RETRIES);
    return stop;
  }, [connection_id, coordinator_id, request]);

  const scoped = useMemo<ScopedSessionInteractions>(() => {
    function currentObservation(): Observation {
      const source = active.current;
      if (!source || source.request !== request) throw new Error(PROBLEMS.closed);
      if (!source.can_interact(generation)) throw new Error("Waiting for current coordinator requests.");
      return source;
    }
    function unavailable(source: Observation, error: unknown): never {
      const code = dashboardErrorCode(error, PROBLEMS);
      if (active.current === source && (code === "access_revoked" || code === "closed"
        || code === "invalid_profile" || code === "coordinator_incompatible" || code === "coordinator_changed")) {
        source.fail(code);
      }
      throw new Error(code === "invalid_profile" || code === "coordinator_changed" || code === "coordinator_incompatible"
        ? PROBLEMS[code] : "Could not verify the private coordinator request. Refresh requests to check it again.");
    }
    return {
      owner: JSON.stringify([connection_id, coordinator_id, request_id]),
      generation,
      paused,
      async read() {
        const source = currentObservation();
        return readDashboardCoordinatorInteractions(request).catch((error) => unavailable(source, error));
      },
      async respond(response) {
        if (response.session_key !== coordinator_id) throw new Error(PROBLEMS.closed);
        const source = currentObservation();
        return respondDashboardCoordinatorInteraction(request, response).catch((error) => unavailable(source, error));
      },
    };
  }, [connection_id, coordinator_id, request, request_id, generation, paused]);

  const events = value?.timeline.events.filter((event) => !event.is_bookkeeping);
  return <section className="dashboard-coordinator-conversation" aria-labelledby={heading_id}>
    <header>
      <h4 id={heading_id} ref={heading} tabIndex={-1}>Private coordinator conversation</h4>
      <button type="button" className="secondary-button" onClick={on_close}>Close conversation</button>
    </header>
    {view.kind === "loading" && <p role="status">Opening your private conversation…</p>}
    {view.kind === "observed" && (view.stale ? <p role="status">Waiting for the local coordinator to reconnect…</p>
      : !view.value && <p role="status">Waiting for your coordinator’s conversation to become available…</p>)}
    {view.kind === "error" && <p className="dashboard-workspace__notice" role="alert">{PROBLEMS[view.code]}</p>}
    {value && <>
      <p className="dashboard-workspace__muted">{view.kind === "observed" && !view.stale && value.session.is_running ? "Working" : "Session"}
        {" · "}<code>{value.session.session_id}</code></p>
      <SessionInteractions session={{ session_key: coordinator_id, provider: value.session.provider, is_subagent: false }}
        refresh_key={view.kind === "observed" ? view.refresh_key : 0} scoped={scoped} />
      {events?.length ? <ol className="dashboard-coordinator-conversation__events" aria-label="Recent conversation" ref={timeline}
        onScroll={({ currentTarget }) => {
          follow_latest.current = currentTarget.scrollHeight - currentTarget.scrollTop - currentTarget.clientHeight <= 24;
        }}>
        {events.map((event) => <li key={event.event_key} data-role={event.role}>
          <header>
            <strong>{event.type === "message" && event.role === "user" ? "Input"
              : event.type === "message" && event.role === "assistant" ? "Coordinator" : event.title}</strong>
            {event.timestamp && <time dateTime={event.timestamp}>{formatTimestamp(event.timestamp)}</time>}
          </header>
          <p>{event.summary}{event.summary_truncated ? "…" : ""}</p>
        </li>)}
      </ol> : <p role="status">No conversation activity yet.</p>}
      {value.timeline.has_earlier && <p className="dashboard-workspace__muted">Showing recent activity.</p>}
    </>}
  </section>;
}
