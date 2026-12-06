import { useId, useLayoutEffect, useRef, useState, type ReactNode } from "react";
import { ImageAttachmentPreviews, ImageAttachmentPicker, imagePaste, imageDrop } from "./ImageAttachments";
import { ChevronIcon, RefreshIcon, SendIcon } from "./Icons";
import { ComposerToolbar } from "./ComposerToolbar";
import { useSessionInput } from "../lib/useSessionInput";
import type { SessionSummary } from "../lib/types";
import { providerLabel } from "../lib/state";
import type { SessionModelController } from "../lib/useSessionModel";
import { SessionModelPicker } from "./SessionModelPicker";
import { SessionControlSelector } from "./SessionControlSelector";
import type { SessionControlController } from "../lib/useSessionControl";

function ReadOnlyInput({ title, needs_attention, children }: { title: string; needs_attention: boolean; children: ReactNode }) {
  const [open, setOpen] = useState(needs_attention);
  const panelId = useId();
  useLayoutEffect(() => { if (needs_attention) setOpen(true); }, [needs_attention]);
  return <div className="composer-read-only">
    {needs_attention ? <strong className="composer-read-only__heading">{title}</strong> : (
      <button type="button" className="composer-read-only__toggle" aria-expanded={open} aria-controls={panelId}
        onClick={() => setOpen(!open)}>{title}<ChevronIcon /></button>
    )}
    <div className="composer-read-only__panel" id={panelId} hidden={!needs_attention && !open}>
      {children}
    </div>
  </div>;
}

export function SessionComposer({ session, on_accepted, input_refresh_key, model, control }: {
  session: SessionSummary | null;
  on_accepted?: (session_key: string) => void;
  input_refresh_key?: number;
  model?: SessionModelController;
  control?: SessionControlController;
}) {
  const input = useSessionInput(session?.session_key ?? null, (session_key) => {
    if (session?.session_key === session_key && control) void control.refresh();
    return on_accepted?.(session_key);
  }, input_refresh_key, model, control);
  const inputId = useId();
  const textarea = useRef<HTMLTextAreaElement>(null);
  const retry_focus = useRef<string | null>(null);
  const [focused_session, setFocusedSession] = useState<string | null>(null);
  const expanded = !!input.draft || !!input.images.length || (!!session && focused_session === session.session_key);
  const read_only = input.availability?.available === false;
  const control_failed = !!control?.blocked && !control.checking && !control.changing && !!control.error;
  const show_editor = (!read_only && !control_failed) || !!input.draft || !!input.images.length || input.delivery_uncertain;

  useLayoutEffect(() => {
    if (!session || retry_focus.current !== session.session_key) {
      retry_focus.current = null;
      return;
    }
    if (input.checking) return;
    retry_focus.current = null;
    if (input.availability?.available && document.activeElement === document.body) {
      textarea.current?.focus({ preventScroll: true });
    }
  }, [input.checking, input.availability?.available, session?.session_key]);

  useLayoutEffect(() => {
    const field = textarea.current;
    if (!field) return;
    function resize() {
      if (!field) return;
      field.style.height = "auto";
      field.style.height = `${field.scrollHeight}px`;
    }
    resize();
    window.addEventListener("resize", resize);
    return () => window.removeEventListener("resize", resize);
  }, [input.draft, expanded, session?.session_key, show_editor]);
  if (!session) return null;

  const disabled = input.checking || !input.availability?.available
    || input.sending || input.delivery_uncertain;
  const overLimit = input.length > input.max_length;
  const guide_available = input.availability?.delivery_modes?.includes("guide") === true;
  const has_start = input.availability?.delivery_modes?.includes("start") === true;
  const advisory_send = guide_available && !has_start;
  const provider = providerLabel(session.provider);
  const picker = model && <SessionModelPicker key={session.session_key} model={model} provider={provider}
    input_busy={input.sending || input.delivery_uncertain} selected_model={input.model_draft}
    on_select={input.setModel} on_clear={input.clearModel} />;
  const shared_desktop_failure = read_only && !input.availability_error && !input.sending && !input.delivery_uncertain
    && session.provider === "codex" && control?.enabled && control.status?.can_select
    && control.status.session_key === session.session_key && control.status.transport === "desktop"
    && !control.checking && !control.changing && !control.stopping && !control.error && !control.notice
    && ((input.checking_connection && control.status.available) || (!control.status.available && !!control.status.message.trim()
      && control.status.message.trim() === input.availability?.message.trim()));
  const retryAvailability = (button: HTMLButtonElement, checkControl = false) => {
    if (document.activeElement === button) retry_focus.current = session.session_key;
    input.retryAvailability(checkControl);
    if (model) void model.refresh();
  };
  const status_text = input.sending ? input.resuming ? `Resuming ${provider} and sending your message…` : "Sending your message…"
    : input.notice ?? input.validation_notice ?? (control_failed ? (show_editor ? "Check the session connection to send your draft." : null)
      : input.checking ? "Checking message availability…" : shared_desktop_failure ? null : input.availability?.message);
  const shared_reason_only = shared_desktop_failure && !status_text;
  const connection = control && <SessionControlSelector control={control} input_busy={input.sending || input.delivery_uncertain}
    running={session.is_running} shared_connection={shared_desktop_failure ? {
      status_id: shared_reason_only ? `${inputId}-status` : undefined,
      checking: input.checking,
      retry: (button) => retryAvailability(button, true),
    } : undefined} />;
  const foldConnection = !show_editor && !(control?.status?.is_running ?? session.is_running)
    && !control?.changing && !control?.stopping && !control?.error && !control?.notice;
  const needs_attention = show_editor || control_failed || input.availability_error || !!input.notice || !!input.validation_notice;
  const read_only_title = input.availability_error ? "Couldn’t check message availability" : "Read-only session";
  const status = shared_reason_only ? null : <div className="session-composer__status" id={`${inputId}-status`} role="status">
    {status_text && <span>{status_text}</span>}
    {read_only && !shared_desktop_failure && !input.checking && input.availability?.message && input.availability.message !== status_text
      ? <span>{input.availability.message}</span> : null}
    {input.delivery_uncertain && <>
      <button className="text-button" onClick={input.checkDelivery} disabled={input.checking_delivery}
        type="button">{input.checking_delivery ? "Checking delivery…" : "Check delivery"}</button>
      <button className="text-button" type="button" onClick={() => {
        input.editDraft();
        requestAnimationFrame(() => textarea.current?.focus());
      }}>Edit draft</button>
    </>}
    {read_only && !shared_desktop_failure && <button className="text-button composer-read-only__retry" disabled={input.checking}
      onClick={(event) => retryAvailability(event.currentTarget)} type="button"><RefreshIcon />Retry availability</button>}
  </div>;

  return (
    <form
      aria-label={read_only || control_failed ? "Session input" : "Send a message to this session"}
      className="session-composer"
      data-expanded={expanded}
      data-compact={!needs_attention || undefined}
      onPaste={(event) => { if (!disabled && input.image_limits) imagePaste(event, input.addImages); }}
      onDragOver={(event) => { if (!disabled && input.image_limits && event.dataTransfer.types.includes("Files")) event.preventDefault(); }}
      onDrop={(event) => { if (!disabled && input.image_limits) imageDrop(event, input.addImages); }}
      onBlur={(event) => {
        const in_model_panel = event.relatedTarget instanceof Element && event.relatedTarget.closest(".session-model__panel");
        if (!event.currentTarget.contains(event.relatedTarget) && !in_model_panel) setFocusedSession(null);
      }}
      onSubmit={(event) => {
        event.preventDefault();
        void input.send();
      }}
    >
      <div className="session-composer__content">
        {!foldConnection && connection}
        {show_editor && <>
          <label className="sr-only" htmlFor={inputId}>Message this session</label>
          <div className="session-composer__box">
            <ImageAttachmentPreviews images={input.images} disabled={disabled} on_remove={input.removeImage} />
            <textarea
              id={inputId}
              ref={textarea}
              aria-describedby={`${inputId}-status ${inputId}-hint`}
              aria-invalid={overLimit || undefined}
              disabled={disabled}
              onFocus={() => setFocusedSession(session.session_key)}
              onChange={(event) => input.setDraft(event.target.value)}
              onKeyDown={(event) => {
                if (event.key === "Enter" && (event.metaKey || event.ctrlKey)
                  && !event.nativeEvent.isComposing && event.keyCode !== 229) {
                  event.preventDefault();
                  void input.send();
                }
              }}
              placeholder={`Message ${provider}…`}
              rows={expanded ? 3 : 1}
              value={input.draft}
            />
            <ComposerToolbar options={<>
              <ImageAttachmentPicker image_count={input.images.length} limits={input.image_limits} disabled={disabled} on_add={input.addImages} />
              {picker ?? <span className="session-composer__provider">{provider}</span>}
            </>}>
              {guide_available && has_start ? <button type="button" className="text-button"
                disabled={!input.can_guide} title="Start if idle, guide active work when possible, or queue a follow-up."
                onClick={() => { void input.send("guide"); }}>Guide</button> : null}
              {input.availability?.delivery_modes?.includes("queue") ? <button type="button" className="text-button"
                disabled={!input.can_queue} title="Add a follow-up, or start immediately when idle."
                onClick={() => { void input.send("queue"); }}>Queue</button> : null}
              <button
                aria-label={input.sending ? input.resuming ? `Resuming ${provider}…` : "Sending…" : "Send"}
                className="session-composer__send"
                disabled={!input.can_send}
                title={advisory_send ? "Start if idle, guide active work when possible, or queue a follow-up." : "Send message (⌘ / Ctrl + Enter)"}
                type="submit"
              >
                {input.sending ? <span aria-hidden="true" className="inline-spinner" /> : <SendIcon />}
              </button>
            </ComposerToolbar>
          </div>
          <div className={expanded || overLimit ? "session-composer__actions" : "sr-only"}>
            <span id={`${inputId}-hint`} className={overLimit ? "session-composer__limit" : undefined}>
              {overLimit
                ? `${input.length.toLocaleString()} / ${input.max_length.toLocaleString()} characters`
                : `⌘ / Ctrl + Enter to send · Enter for a new line${advisory_send
                  ? " · Send may guide active work or become a follow-up"
                  : guide_available ? " · Guide may become a follow-up" : ""}`}
            </span>
          </div>
        </>}
        {read_only ? <ReadOnlyInput key={session.session_key} title={read_only_title} needs_attention={needs_attention}>
          {status}
          {foldConnection && connection}
          {!show_editor && picker}
        </ReadOnlyInput> : status}
      </div>
    </form>
  );
}
