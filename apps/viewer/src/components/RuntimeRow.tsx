import { canRestartRuntime } from "../lib/types";
import { useId } from "react";
import type { RuntimeInfo } from "../lib/types";
import { ActivityIcon, ConnectionIcon, RestartIcon, ServerIcon, TechnicalIcon, TerminalIcon } from "./Icons";
import "./RuntimeSettings.css";

const OWNER_LABELS = { daemon: "Daemon-managed", viewer: "Viewer-managed", external: "Externally managed" };
const EXECUTION_LABELS = { subprocess: "Subprocess", embedded: "In-process", external: "External connection" };
const RUNTIME_ICONS = { pi: TerminalIcon, reader: ActivityIcon, hosting: ServerIcon, hub_connection: ConnectionIcon, background_api: ServerIcon, background_connector: ConnectionIcon };
function statusLabel(runtime: RuntimeInfo): string {
  return runtime.status.replace(/_/g, " ").replace(/^./, (letter) => letter.toUpperCase());
}

function statusTone(runtime: RuntimeInfo, restarting: boolean): string {
  if (restarting) return "transition";
  if (["failed", "error", "unavailable"].includes(runtime.status)) return "danger";
  if (["starting", "connecting", "reconnecting", "retrying", "restarting", "stopping", "loading", "pending"].includes(runtime.status)) return "transition";
  if (["live", "running", "online", "idle"].includes(runtime.status)) {
    return runtime.ownership === "external" || runtime.kind === "hub_connection" ? "info" : "success";
  }
  if (["open", "registered", "background", "local", "external", "loaded", "connected"].includes(runtime.status)) return "info";
  return "neutral";
}

export function RuntimeRow({ runtime, heading: Heading = "h3", restarting = false, restart_error, restart_disabled, on_restart }: {
  runtime: RuntimeInfo;
  heading?: "h3" | "h4";
  restarting?: boolean;
  restart_error?: string | null;
  restart_disabled?: boolean;
  on_restart: () => void;
}) {
  const id = useId();
  const restartable = canRestartRuntime(runtime);
  const RuntimeIcon = RUNTIME_ICONS[runtime.kind] ?? TechnicalIcon;
  const fields = [
    ["Process ID", runtime.pid === null ? null : String(runtime.pid)],
    ["Started", runtime.started_at_ms === null ? null : new Date(runtime.started_at_ms).toLocaleString()],
    ["Folder", runtime.working_directory], ["Endpoint", runtime.endpoint],
    ["Session", runtime.session_id], ["Project ID", runtime.project_id],
    ["Runtime ID", runtime.runtime_id], ["Instance ID", runtime.instance_id],
  ].filter(([, value]) => value !== null);
  return <article className="runtime-row" aria-labelledby={`${id}-name`} aria-busy={restarting || undefined}>
    <div className="runtime-row__heading">
      <span className="runtime-row__icon" data-kind={runtime.kind} aria-hidden="true"><RuntimeIcon /></span>
      <Heading id={`${id}-name`} title={runtime.name}>{runtime.name}</Heading>
      <span className="runtime-row__status" data-tone={statusTone(runtime, restarting)} data-status={restarting ? "restarting" : runtime.status} title={restarting ? "Restarting" : runtime.status}>
        <span className="runtime-row__status-dot" aria-hidden="true" />{restarting ? "Restarting" : statusLabel(runtime)}
      </span>
      {runtime.ownership === "external" && runtime.status !== "external" && <span className="runtime-row__external">External</span>}
      {(restartable || restarting) && <button type="button" disabled={restarting || restart_disabled}
        aria-label={`${restarting ? "Restarting" : "Restart"} ${runtime.name}`}
        onClick={on_restart}><RestartIcon className={`runtime-control-icon${restarting ? " runtime-control-icon--spinning" : ""}`} />{restarting ? "Restarting…" : "Restart"}</button>}
    </div>
    {restartable && runtime.kind === "pi" && runtime.status === "running" && <p className="runtime-row__warning">Restart interrupts the current turn.</p>}
    {runtime.last_error && <p className="settings-page__error" role="alert"><strong>Last error: </strong>{runtime.last_error}</p>}
    {restart_error && <p className="settings-page__error" role="alert"><strong>Restart failed. </strong>{restart_error}</p>}
    <details className="runtime-row__details"><summary>Details</summary><div className="runtime-row__metadata">
      <p className="runtime-row__ownership">{OWNER_LABELS[runtime.ownership] ?? "Unknown owner"} · {EXECUTION_LABELS[runtime.execution_kind]}</p>
      {runtime.detail && <p className="runtime-row__detail">{runtime.detail}</p>}
      {!restartable && <p className="runtime-row__reason">{runtime.restart_disabled_reason ?? "This runtime cannot be restarted by this viewer."}</p>}
      <dl>{fields.map(([label, value]) => <div key={label}><dt>{label}</dt><dd>{value}</dd></div>)}</dl>
    </div></details>
  </article>;
}
