import { memo, useCallback, useLayoutEffect, useMemo, type ComponentProps, type ReactNode } from "react";
import { useSessionModel } from "../lib/useSessionModel";
import { SessionControlContext, useSessionControl } from "../lib/useSessionControl";
import { readingEventKey } from "../lib/readingPosition";
import { useTimelineScroll } from "../lib/useTimelineScroll";
import { useViewerPreferences } from "../lib/viewerPreferences";
import { isBookkeepingEvent } from "../lib/eventFilter";
import type {
  EventDetail,
  ExpandedActivityState,
  EventSummary,
  OutstandingQuestion,
  SessionHistoryStatus,
  SessionSummary,
  SessionModelState,
  TrajectoryEventPageState,
} from "../lib/types";
import { eventButtonId, isVisiblePrompt } from "../lib/state";
import { InspectorIcon, PanelIcon, SendIcon } from "./Icons";
import { EventCard } from "./EventCard";
import { PromptNavigator } from "./PromptNavigator";
import { sessionActivity } from "../lib/sessionActivity";
import "./ConversationHeader.css";
import { LoadingRows, StateView } from "./StateView";
import { SessionDetails } from "./SessionDetails";
import { SessionComposer } from "./SessionComposer";
import { SessionInteractions } from "./SessionInteractions";
import { SessionLiveOutput } from "./SessionLiveOutput";

interface ConversationProps {
  current_model?: SessionModelState;
  managed_controls?: ReactNode;
  input_refresh_key?: number;
  outstanding_questions?: OutstandingQuestion[];
  question_navigation?: { event_key: string; revision: number } | null;
  on_question_open?: (event_key: string) => void;
  pending_live_activity?: boolean;
  on_show_live_activity?: () => void;
  on_follow_change?: (following: boolean) => void;
  on_input_accepted?: (session_key: string) => void;
  session: SessionSummary;
  events: EventSummary[];
  selected_event_key: string | null;
  expanded_event_key: string | null;
  expanded_activity_keys?: Set<string>;
  expanded_activities?: Map<string, ExpandedActivityState>;
  expanded_detail: EventDetail | null;
  expanded_detail_error: string | null;
  expanded_detail_loading: boolean;
  initial_page_loaded: boolean;
  is_loading: boolean;
  is_loading_older: boolean;
  is_loading_newer: boolean;
  error: string | null;
  follow_error?: string | null;
  has_older: boolean;
  has_newer: boolean;
  window_cursor?: string;
  total_events: number | null;
  history_status: SessionHistoryStatus | null;
  inspector_open: boolean;
  on_sidebar_open: () => void;
  on_inspector_toggle: () => void;
  on_event_select: (event_key: string) => void;
  on_event_toggle: (event_key: string) => void;
  on_activity_load?: (group_key: string) => void;
  on_activity_visibility?: (group_key: string, visible: boolean) => void;
  trajectory_pages: ReadonlyMap<string, ReadonlyMap<string, TrajectoryEventPageState>>;
  trajectory_expanded_key: string | null;
  trajectory_expanded_event_key: string | null;
  trajectory_expanded_detail: EventDetail | null;
  trajectory_expanded_detail_error: string | null;
  trajectory_expanded_detail_loading: boolean;
  on_trajectory_retry: (trajectory_key: string) => void;
  on_trajectory_event_toggle: (trajectory_key: string, event_key: string) => void;
  on_trajectory_retry_expanded_detail: (trajectory_key: string, event_key: string) => void;
  on_open_related_session: (source_session_key: string, target: SessionSummary) => void;
  on_load_older: () => void;
  on_load_newer: () => void;
  on_prefetch?: (earlier: boolean) => void;
  on_retry: () => void;
  on_retry_expanded_detail: () => void;
}

// Keep row DOM and expensive message/tool content stable while unrelated
// controls, group pages or the selection change elsewhere in the timeline.
const TimelineRow = memo(function TimelineRow({ event, ...props }: Omit<ComponentProps<typeof EventCard>, "button_id">) {
  return (
    <div
      tabIndex={-1}
      data-reading-slot={event.slot_key ?? event.event_key}
      data-reading-type={event.type}
      data-goal-kind={event.goal?.kind}
      data-reading-timestamp={event.timestamp ?? ""}
      data-reading-prompt={isVisiblePrompt(event) || undefined}
      data-event-key={event.event_key}
      data-scroll-key={readingEventKey(event)}
    >
      <EventCard {...props} button_id={eventButtonId(event.event_key)} event={event} />
    </div>
  );
});

export function Conversation({
  current_model,
  managed_controls,
  input_refresh_key,
  outstanding_questions = [],
  question_navigation,
  on_question_open,
  pending_live_activity = false,
  on_show_live_activity,
  on_follow_change,
  on_input_accepted,
  session,
  events,
  selected_event_key,
  expanded_event_key,
  expanded_activity_keys,
  expanded_activities,
  expanded_detail,
  expanded_detail_error,
  expanded_detail_loading,
  initial_page_loaded,
  is_loading,
  is_loading_older,
  is_loading_newer,
  error,
  follow_error = null,
  has_older,
  has_newer,
  window_cursor,
  total_events,
  history_status,
  inspector_open,
  on_sidebar_open,
  on_inspector_toggle,
  on_event_select,
  on_event_toggle,
  trajectory_pages,
  on_activity_load,
  on_activity_visibility,
  trajectory_expanded_key,
  trajectory_expanded_event_key,
  trajectory_expanded_detail,
  trajectory_expanded_detail_error,
  trajectory_expanded_detail_loading,
  on_trajectory_retry,
  on_trajectory_event_toggle,
  on_trajectory_retry_expanded_detail,
  on_open_related_session,
  on_load_older,
  on_load_newer,
  on_prefetch,
  on_retry,
  on_retry_expanded_detail,
}: ConversationProps) {
  const pending = session.discovery_pending === true;
  const control = useSessionControl(pending ? null : session, input_refresh_key, on_input_accepted);
  const blocked = pending || control.blocked;
  const model = useSessionModel(blocked ? null : session.session_key, current_model, session.is_running,
    input_refresh_key, control.enabled ? control.revision : undefined);
  const { preferences, updatePreferences } = useViewerPreferences();
  const hideLifecycle = !preferences.show_lifecycle;
  const visibleEvents = useMemo(
    () => hideLifecycle ? events.filter((event) => !isBookkeepingEvent(event)) : events,
    [events, hideLifecycle],
  );
  const openRelatedSession = useCallback(
    (target: SessionSummary) => on_open_related_session(session.session_key, target),
    [session.session_key, on_open_related_session],
  );
  const activityPages = trajectory_pages.get(session.session_key);
  const hiddenCount = events.length - visibleEvents.length;
  const paging = is_loading_older || is_loading_newer;
  const scroll = useTimelineScroll({
    session_key: session.session_key,
    initial_page_loaded,
    last_event: events.length ? readingEventKey(events[events.length - 1]) : undefined,
    on_follow_change,
    has_newer,
    window_cursor,
    on_older: !paging && has_older ? on_load_older : undefined,
    on_newer: !paging && has_newer ? on_load_newer : undefined,
    on_prefetch,
  });

  useLayoutEffect(() => {
    if (question_navigation) {
      scroll.reveal(document.getElementById(`${eventButtonId(question_navigation.event_key)}-label`)?.closest("button"));
    }
  }, [question_navigation, session.session_key]);

  function loadOlder() {
    scroll.pause();
    on_load_older();
  }

  const eventCount = total_events ?? session.event_count;
  const countLabel = eventCount !== null ? `${eventCount} events`
    : session.message_count !== null ? `${session.message_count} messages` : "Event count unavailable";
  const hiddenLabel = hiddenCount ? `${hiddenCount} ${hiddenCount === 1 ? "event hidden" : "events hidden"} in this loaded range.` : null;
  // A live response belongs at the latest end, never after a partial older page.
  const liveOutput = has_newer ? undefined : control.status?.live_output;
  const hasLiveOutput = Boolean(liveOutput?.parts.length);
  // Messages and Final can both have empty pages during a long run of work.
  const hasTimeline = events.length > 0 || hasLiveOutput || has_older || has_newer;
  const activity = sessionActivity(session);

  function jumpToLatest() {
    scroll.jumpToLatest();
    scroll.timelineRef.current?.focus({ preventScroll: true });
    on_show_live_activity?.();
  }

  const showLatest = pending_live_activity || !scroll.isFollowing || has_newer;

  return (
    <SessionControlContext.Provider value={{ session_key: session.session_key, revision: control.revision, blocked }}>
    <main className="conversation">
      <header className="conversation__header session-header" data-tauri-drag-region>
        <button
          aria-label="Open sessions"
          className="icon-button mobile-sidebar-button"
          onClick={on_sidebar_open}
          type="button"
        >
          <PanelIcon />
        </button>
        <div className="conversation__identity">
          <SessionDetails key={session.session_key} session={session} model={model.state} count_label={countLabel}
            hidden_label={visibleEvents.length ? hiddenLabel : null} show_lifecycle={!hideLifecycle}
            on_lifecycle_change={show_lifecycle => updatePreferences({ show_lifecycle })} />
          {activity.label && <span className="activity-label" data-tone={activity.tone}>{activity.label}</span>}
        </div>
        <PromptNavigator key={session.session_key} events={events} has_older={has_older} loading_older={is_loading_older}
          following={scroll.isFollowing} timeline_ref={scroll.timelineRef} on_older={loadOlder} on_jump={scroll.reveal} />
        {selected_event_key && <button
          aria-label={inspector_open ? "Close event inspector" : "Open event inspector"}
          aria-pressed={inspector_open}
          className="icon-button inspector-toggle"
          onClick={on_inspector_toggle}
          title="Event inspector"
          type="button"
        >
          <InspectorIcon />
        </button>}
      </header>

      {managed_controls}

      {outstanding_questions.length > 0 ? <div className="question-attention" role="status" aria-label="Unanswered questions">
        {outstanding_questions.map((question) => <button type="button" key={question.event_key}
          className="question-attention__item" data-blocking={question.requires_input}
          onClick={() => { scroll.pause(); on_question_open?.(question.event_key); }}>
          <strong>{question.requires_input ? "Input required" : "Question available"}</strong>
          <span>{question.unanswered_count} unanswered {question.unanswered_count === 1 ? "question" : "questions"} · View</span>
        </button>)}
      </div> : null}

      <div className="conversation__history">
        <div
          className="conversation__timeline"
          role="region"
          aria-label="Conversation history"
          tabIndex={0}
          ref={scroll.timelineRef}
          onClickCapture={(event) => {
            // Pointer and keyboard activation both reach capture before the disclosure changes layout.
            if (!(event.target instanceof Element)) return;
            const toggle = event.target.closest(
              '[data-reading-slot] button[aria-expanded="false"]:not(:disabled), .timeline details:not([open]) > summary',
            );
            if (toggle instanceof HTMLButtonElement && toggle.classList.contains("message-disclosure")) {
              scroll.pause(toggle);
            } else if (toggle) {
              scroll.pause();
            }
          }}
          onScroll={scroll.onScroll}
          onWheel={scroll.wheel}
          onTouchStart={scroll.touch}
          onTouchMove={scroll.touch}
          onPointerDown={(event) => {
            if (event.target === event.currentTarget) scroll.noteUserScroll();
          }}
          onKeyDown={(event) => {
            if (event.defaultPrevented || event.altKey || event.ctrlKey || event.metaKey
              || !event.currentTarget.contains(event.target as Node)
              || (event.target as Element).closest("input, textarea, select, [contenteditable], [role=slider]")) return;
            if (event.key === " " && event.target === event.currentTarget) {
              scroll.noteUserScroll(event.shiftKey);
              return;
            }
            if (event.shiftKey) return;
            if (event.key === "End" && showLatest && !(event.target as Element).closest("button, a")) {
              event.preventDefault();
              jumpToLatest();
            } else if (["ArrowUp", "ArrowDown", "PageUp", "PageDown", "Home", "End"].includes(event.key)) {
              scroll.noteUserScroll(["ArrowUp", "PageUp", "Home"].includes(event.key));
            }
          }}
        >
          {follow_error ? (
            <div className="pagination-error" role="alert">
              Showing last loaded history while live updates retry: {follow_error}
            </div>
          ) : null}
          {is_loading && !hasTimeline ? (
            <div className="timeline-loading">
              <LoadingRows count={5} />
            </div>
          ) : null}

          {!is_loading && error && !hasTimeline ? (
            <StateView
              action_label="Try again"
              message={error}
              on_action={on_retry}
              title="Conversation unavailable"
              tone="error"
            />
          ) : null}

          {!is_loading && !error && !hasTimeline ? (
            <StateView
              message="The provider returned a valid session with no normalized events."
              title="No events in this session"
            />
          ) : null}

          {hasTimeline ? (
            <div className="timeline" aria-label="Session event timeline" ref={scroll.contentRef} data-reading-window={window_cursor}>
              {history_status && history_status !== "complete" ? (
                <div className="history-notice" role="status">
                  This provider exposes only part of the subagent history.
                </div>
              ) : null}
              {error ? (
                <div className="pagination-error" role="alert">
                  <span>{error}</span>
                  <button className="text-button" onClick={on_retry} type="button">
                    Reload
                  </button>
                </div>
              ) : null}
              {has_older ? (
                <button
                  className="page-button"
                  disabled={paging}
                  onClick={loadOlder}
                  type="button"
                >
                  {is_loading_older ? "Loading earlier turns…" : "Load earlier turns"}
                </button>
              ) : null}

              {!visibleEvents.length && !hasLiveOutput && (
                <p className="event-filter-notice" role="status">
                  {hiddenLabel ? `No events match this filter in the loaded range. ${hiddenLabel}`
                    : "No messages in this part of the conversation. Scroll to continue reading."}
                </p>
              )}

              {visibleEvents.map((event) => (
                <TimelineRow
                  question_is_pending={outstanding_questions.some((question) => question.event_key === event.event_key)}
                  on_question_accepted={on_input_accepted}
                  session_key={session.session_key}
                  hide_lifecycle={hideLifecycle}
                  event={event}
                  detail={event.event_key === expanded_event_key ? expanded_detail : null}
                  detail_error={event.event_key === expanded_event_key ? expanded_detail_error : null}
                  detail_loading={
                    event.event_key === expanded_event_key && expanded_detail_loading
                  }
                  is_expanded={event.event_key === expanded_event_key}
                  is_selected={event.event_key === selected_event_key}
                  key={`${session.session_key}:${event.event_key}`}
                  on_select={on_event_select}
                  on_toggle={on_event_toggle}
                  on_open_related_session={openRelatedSession}
                  on_retry_detail={on_retry_expanded_detail}
                  trajectory_page={event.type === "trajectory" ? activityPages?.get(event.event_key) : undefined}
                  {...(event.type === "trajectory" && event.event_key === expanded_event_key && {
                    on_trajectory_retry,
                    expanded_activity_keys,
                    expanded_activities,
                    activity_pages: activityPages,
                    on_activity_load,
                    on_activity_visibility,
                    on_trajectory_event_toggle,
                    on_trajectory_retry_expanded_detail,
                    selected_event_key,
                    ...(event.event_key === trajectory_expanded_key && {
                      trajectory_expanded_detail,
                      trajectory_expanded_detail_error,
                      trajectory_expanded_detail_loading,
                      trajectory_expanded_event_key,
                    }),
                  })}
                />
              ))}

              {has_newer ? (
                <button
                  className="page-button"
                  disabled={paging}
                  onClick={() => { scroll.pause(); on_load_newer(); }}
                  type="button"
                >
                  {is_loading_newer ? "Loading newer events…" : "Load newer events"}
                </button>
              ) : null}
              <SessionLiveOutput output={liveOutput} />
            </div>
          ) : null}
        </div>
        {showLatest && <div className="conversation__reading-actions">
          {scroll.canReturn && <button type="button" className="conversation__jump" onClick={scroll.returnToPosition}>
            Back to reading position
          </button>}
          <button
            aria-label={pending_live_activity ? "New activity · Jump to latest" : "Jump to latest"}
            className="conversation__jump"
            data-new={pending_live_activity || undefined}
            title="Jump to latest (End)"
            type="button"
            onClick={jumpToLatest}
          >
            <span>{pending_live_activity ? "New activity" : "Jump to latest"}</span>
            <SendIcon />
          </button>
        </div>}
      </div>
      {pending ? <div className="session-composer session-composer__status" role="status">
        Read-only while the Viewer verifies this session.
      </div> : <>
        <SessionInteractions session={session} refresh_key={input_refresh_key} on_accepted={on_input_accepted} />
        <SessionComposer session={session} on_accepted={on_input_accepted} model={model}
          control={control.enabled ? control : undefined}
          input_refresh_key={(input_refresh_key ?? 0) + model.input_revision} />
      </>}
    </main>
    </SessionControlContext.Provider>
  );
}
