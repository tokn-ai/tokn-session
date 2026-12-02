import { useId } from "react";
import { useViewerRuntimes } from "../lib/useViewerRuntimes";
import { RefreshIcon } from "./Icons";
import { RuntimeRow } from "./RuntimeRow";
import "./RuntimeSettings.css";

export function ViewerServicesSettings({ active, heading_id }: { active: boolean; heading_id?: string }) {
  const fallback_id = useId();
  const state = useViewerRuntimes(active);
  const services = state.inventory?.runtimes.filter((runtime) => runtime.kind !== "pi");
  return <div className="runtime-settings">
    <header className="runtime-settings__header">
      <h2 id={heading_id ?? fallback_id}>Viewer services</h2><span>This viewer</span>
      {state.desktop && <button className="runtime-settings__refresh" aria-label="Refresh viewer services" type="button" disabled={state.loading} onClick={() => { void state.refresh(); }}>
        <RefreshIcon className={`runtime-control-icon${state.loading ? " runtime-control-icon--spinning" : ""}`} />Refresh
      </button>}
    </header>
    {!state.desktop ? <p className="runtime-settings__notice">Viewer services are available in this computer’s desktop app.</p> : <>
      {state.error && <div className="runtime-settings__notice" role="alert">
        <strong>{state.inventory ? "Status may be outdated." : "Viewer services unavailable."}</strong>
        <p>{state.error}</p><button aria-label="Retry viewer services" type="button" disabled={state.loading} onClick={() => { void state.refresh(); }}>Retry</button>
      </div>}
      {state.live_error && <p className="runtime-settings__notice" role="status">{state.live_error}</p>}
      {state.loading && <p className="runtime-settings__loading" role="status">{state.inventory ? "Refreshing viewer services…" : "Loading viewer services…"}</p>}
      {!state.inventory && !state.error && !state.loading && <p role="status">Loading viewer services…</p>}
      {services?.length === 0 && <div className="settings-page__empty"><p>No services are known to this viewer.</p></div>}
      {services?.map((runtime) => {
        const action = state.actions.get(runtime.runtime_id);
        return <RuntimeRow key={runtime.runtime_id} runtime={runtime} restarting={action?.busy} restart_error={action?.error}
          on_restart={() => { void state.restart(runtime); }} />;
      })}
      <p className="runtime-settings__footer">Desktop hosting stops when you quit. The daemon keeps its session reader and agents running.</p>
    </>}
  </div>;
}
