import { useId, useLayoutEffect, useMemo, useRef, useState } from "react";
import { DASHBOARD_COORDINATOR_PROBLEMS } from "../lib/dashboardCoordinatorErrors";
import { formatTimestamp } from "../lib/state";
import {
  readDashboardCoordinatorConversation, readDashboardCoordinatorInteractions, respondDashboardCoordinatorInteraction,
} from "../lib/tauri";
import type { DashboardCoordinatorConversation as Conversation } from "../lib/types";
import type { ScopedSessionInteractions } from "../lib/useSessionInteractions";
import { SessionInteractions } from "./SessionInteractions";
import { dashboardErrorCode } from "./DashboardWorktreeInspection";

const REFRESH_MS = 2500;
const PROBLEMS = {
  access_revoked: "This profile no longer has access to the Dashboard project.",
  closed: "Reconnect to open your private conversation.",
  coordinator_changed: "Your private coordinator changed. Reopen the conversation to continue.",
  coordinator_unavailable: "Waiting for the local coordinator history to become available…",
  coordinator_incompatible: DASHBOARD_COORDINATOR_PROBLEMS.coordinator_incompatible,
  unavailable: "Could not load the private conversation. Retrying…",
  busy: "The coordinator is finishing another request. Retrying…",
  protocol_error: "Tokn could not verify this private conversation.",
};

type ConversationView = { kind: "loading" | "empty" }
  | { kind: "ready"; value: Conversation }
  | { kind: "error"; code: keyof typeof PROBLEMS };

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
  const active = useRef(false);
  const incompatible = useRef(false);
  const request = useMemo(() => ({ connection_id, coordinator_id }), [connection_id, coordinator_id]);
  const value = view.kind === "ready" ? view.value : null;
  const request_id = value?.request_id;

  useLayoutEffect(() => { heading.current?.focus(); }, []);
  useLayoutEffect(() => {
    if (timeline.current && follow_latest.current) timeline.current.scrollTop = timeline.current.scrollHeight;
  }, [value]);
  useLayoutEffect(() => {
    let cancelled = false;
    let timer: ReturnType<typeof setTimeout> | undefined;
    let pin: string | undefined;
    active.current = true;
    incompatible.current = false;
    async function refresh() {
      if (incompatible.current) return;
      try {
        const next = await readDashboardCoordinatorConversation(request);
        if (cancelled || incompatible.current) return;
        if (next && (next.coordinator_id !== coordinator_id || !next.request_id)) throw new Error("protocol_error");
        if (next && pin && next.request_id !== pin) throw new Error("coordinator_changed");
        if (next) pin = next.request_id;
        setView(next ? { kind: "ready", value: next } : { kind: "empty" });
      } catch (error) {
        if (cancelled || incompatible.current) return;
        const code = dashboardErrorCode(error, PROBLEMS);
        if (code === "coordinator_incompatible") incompatible.current = true;
        setView({ kind: "error", code });
        if (code === "access_revoked" || code === "closed") loss.current?.(code);
        if (code !== "coordinator_unavailable" && code !== "unavailable" && code !== "busy") return;
      }
      timer = setTimeout(() => { void refresh(); }, REFRESH_MS);
    }
    void refresh();
    return () => {
      active.current = false;
      cancelled = true;
      clearTimeout(timer);
    };
  }, [coordinator_id, request]);

  const scoped = useMemo<ScopedSessionInteractions>(() => {
    function unavailable(error: unknown): never {
      const code = dashboardErrorCode(error, PROBLEMS);
      if (active.current && (code === "access_revoked" || code === "closed")) loss.current?.(code);
      if (active.current && code === "coordinator_incompatible") {
        incompatible.current = true;
        setView({ kind: "error", code });
      }
      throw new Error(code === "coordinator_changed" || code === "coordinator_incompatible"
        ? PROBLEMS[code] : "Could not verify the private coordinator request. Refresh requests to check it again.");
    }
    return {
      owner: JSON.stringify([connection_id, coordinator_id, request_id]),
      refresh_interval_ms: 4000,
      async read() {
        if (!active.current) throw new Error(PROBLEMS.closed);
        if (incompatible.current) throw new Error(PROBLEMS.coordinator_incompatible);
        return readDashboardCoordinatorInteractions(request).catch(unavailable);
      },
      async respond(response) {
        if (!active.current || response.session_key !== coordinator_id) throw new Error(PROBLEMS.closed);
        if (incompatible.current) throw new Error(PROBLEMS.coordinator_incompatible);
        return respondDashboardCoordinatorInteraction(request, response).catch(unavailable);
      },
    };
  }, [connection_id, coordinator_id, request, request_id]);

  const events = value?.timeline.events.filter((event) => !event.is_bookkeeping);
  return <section className="dashboard-coordinator-conversation" aria-labelledby={heading_id}>
    <header>
      <h4 id={heading_id} ref={heading} tabIndex={-1}>Private coordinator conversation</h4>
      <button type="button" className="secondary-button" onClick={on_close}>Close conversation</button>
    </header>
    {view.kind === "loading" && <p role="status">Opening your private conversation…</p>}
    {view.kind === "empty" && <p role="status">Waiting for your coordinator’s conversation to become available…</p>}
    {view.kind === "error" && <p className="dashboard-workspace__notice" role="alert">{PROBLEMS[view.code]}</p>}
    {value && <>
      <p className="dashboard-workspace__muted">{value.session.is_running ? "Working" : "Session"} · <code>{value.session.session_id}</code></p>
      <SessionInteractions session={{ session_key: coordinator_id, provider: value.session.provider, is_subagent: false }} scoped={scoped} />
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
