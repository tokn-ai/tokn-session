import type { SessionControlController } from "../lib/useSessionControl";
import "./SessionControls.css";

export function SessionControls({ control, input_busy = false, running = false, native_history = false }: {
  control: SessionControlController; input_busy?: boolean; running?: boolean; native_history?: boolean;
}) {
  if (!control.enabled || control.status?.read_only) return null;
  const { status, checking, stopping, error, notice } = control;
  const can_stop = status?.available && status.connected && status.cancel_target && (status.is_running ?? running);
  const show_state = control.provider === "codex";
  if (!show_state && !can_stop && !control.blocked && !error && !notice) return null;

  const following = !checking && status?.available && !status.connected && native_history;
  const state = checking ? "Checking…" : !status?.available ? "Unavailable"
    : following ? "Following" : !status.connected ? "History" : status.is_running ? "Running" : "Connected";
  const title = following ? "Following this thread through the shared Codex daemon without taking control."
    : !checking && status?.available ? status.message : undefined;
  const detail = error ?? notice ?? (!checking && !status?.available ? status?.message : null);
  const retry = (error || !status?.available) && !checking && !stopping && !input_busy;
  return <div className="session-control" role="group" aria-label="Session control">
    {show_state && <span className="session-control__state" role="status"
      data-connected={!checking && status?.available && status.connected || undefined}
      data-following={following || undefined}
      data-unavailable={!checking && !status?.available || undefined}
      title={title}>{state}</span>}
    {can_stop && <button type="button" className="session-control__stop"
      disabled={checking || stopping} onClick={() => { void control.cancel(); }}>{stopping ? "Stopping…" : "Stop"}</button>}
    {detail && <span className="session-control__status" role="status">{detail}</span>}
    {retry && <button type="button" className="text-button" onClick={() => { void control.refresh(); }}>Retry control</button>}
  </div>;
}
