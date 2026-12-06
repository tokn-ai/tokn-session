import { useEffect, useId, useRef, useState, type FormEvent } from "react";
import { inspectDashboardWorktree } from "../lib/tauri";
import type { DashboardLocalWorktree, DashboardWorktreeInspectionError } from "../lib/types";

const PROBLEMS = {
  not_local_runner: "Inspect this worktree on the runner that dispatched the worker. If it used a custom Dashboard state folder, choose that folder.",
  invalid_state_dir: "Enter the absolute path to the Dashboard state folder used to dispatch this worker.",
  invalid_profile: "Reconnect using the teammate profile that dispatched this worker.",
  access_revoked: "This profile no longer has access to the Dashboard project.",
  unavailable: "Worktree inspection is unavailable. Check the project host and try again.",
  cursor_reset: "Project activity changed. Refresh the Dashboard connection and try again.",
  protocol_error: "Tokn could not verify the local worktree inspection.",
  closed: "The Dashboard connection closed. Reconnect to inspect the worktree.",
  busy: "Tokn is finishing a Dashboard request. Try again.",
} satisfies Record<DashboardWorktreeInspectionError, string>;

const STATUS_LABELS = {
  missing: "Missing",
  unavailable: "Unavailable",
  detached: "Detached HEAD",
  changed: "Changed checkout",
  active: "Worker active",
  dirty: "Local changes",
  ready: "Clean",
  safe_to_clean_up: "Safe to clean up when inspected",
} satisfies Record<DashboardLocalWorktree["status"], string>;

export function dashboardErrorCode<Code extends string>(error: unknown, problems: Record<Code, string>): Code | "protocol_error" {
  const message = typeof error === "string" ? error : error instanceof Error ? error.message
    : error && typeof error === "object" && "code" in error && typeof error.code === "string" ? error.code : "";
  const words = message.split(/[^a-z_]+/);
  return (Object.keys(problems) as Code[]).find((code) => words.includes(code)) ?? "protocol_error";
}

type InspectionView = { kind: "hidden" } | { kind: "loading" }
  | { kind: "error"; code: DashboardWorktreeInspectionError }
  | { kind: "result"; report: DashboardLocalWorktree };

export function DashboardWorktreeInspection({ connection_id, job, task, on_connection_lost }: {
  connection_id: string;
  job: string;
  task: string;
  on_connection_lost: (problem: "access_revoked" | "closed") => void;
}) {
  const [view, setView] = useState<InspectionView>({ kind: "hidden" });
  const [custom_state_dir, setCustomStateDir] = useState<string | null>(null);
  const pending = useRef<AbortController | null>(null);
  const result_id = useId();

  useEffect(() => () => pending.current?.abort(), []);

  function hide() {
    pending.current?.abort();
    pending.current = null;
    setView({ kind: "hidden" });
    setCustomStateDir(null);
  }

  async function inspect(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    const state_dir = custom_state_dir ?? undefined;
    if (pending.current || state_dir?.trim() === "") return;
    const operation = new AbortController();
    pending.current = operation;
    setView({ kind: "loading" });
    try {
      const result = await inspectDashboardWorktree(state_dir ? { connection_id, job, state_dir } : { connection_id, job });
      if (operation.signal.aborted) return;
      if (result.job !== job || result.task !== task) {
        setView({ kind: "error", code: "protocol_error" });
        return;
      }
      setView({ kind: "result", report: result });
    } catch (error) {
      if (operation.signal.aborted) return;
      const code = dashboardErrorCode(error, PROBLEMS);
      if (code === "access_revoked" || code === "closed") on_connection_lost(code);
      else setView({ kind: "error", code });
    } finally {
      if (pending.current === operation) pending.current = null;
    }
  }

  const loading = view.kind === "loading";
  const show_state_dir_action = custom_state_dir === null && view.kind === "error"
    && (view.code === "not_local_runner" || view.code === "invalid_state_dir");
  const action_label = custom_state_dir !== null ? "Inspect with state folder"
    : view.kind === "result" || view.kind === "error" ? "Inspect again" : "Inspect local worktree";
  return <form className="dashboard-workspace__inspection" onSubmit={(event) => { void inspect(event); }}>
    {custom_state_dir !== null && <label className="dashboard-workspace__inspection-folder">
      Local Dashboard state folder
      <input type="text" autoComplete="off" spellCheck={false} required disabled={loading} value={custom_state_dir}
        onChange={(event) => setCustomStateDir(event.target.value)} />
    </label>}
    <div className="dashboard-workspace__inspection-actions">
      <button type="submit" className="secondary-button" disabled={loading || custom_state_dir?.trim() === ""}
        aria-expanded={view.kind !== "hidden"} aria-controls={result_id}>{action_label}</button>
      {show_state_dir_action && <button type="button" className="secondary-button" onClick={() => setCustomStateDir("")}>Use a custom state folder</button>}
      {view.kind !== "hidden" && <button type="button" className="secondary-button" onClick={hide}>Hide inspection</button>}
    </div>
    <div id={result_id}>
      {loading && <p className="dashboard-workspace__muted" role="status">Inspecting local worktree…</p>}
      {view.kind === "error" && <p className="dashboard-workspace__notice" role="alert">{PROBLEMS[view.code]}</p>}
      {view.kind === "result" && <InspectionReport report={view.report} />}
    </div>
  </form>;
}

function InspectionReport({ report }: { report: DashboardLocalWorktree }) {
  const status = report.status === "safe_to_clean_up" && !report.safe_to_clean_up
    ? "Cleanup eligibility unconfirmed" : STATUS_LABELS[report.status];
  return <section className="dashboard-workspace__inspection-result" aria-label="Local worktree inspection">
    <h5>Local worktree inspection</h5>
    <dl className="dashboard-workspace__facts">
      <div className="dashboard-workspace__inspection-path"><dt>Checkout path</dt><dd><code>{report.checkout_path}</code></dd></div>
      <div><dt>Status at inspection</dt><dd>{status}</dd></div>
      {report.checkout_branch && <div><dt>Checkout branch</dt><dd>{report.checkout_branch}</dd></div>}
      {report.checkout_head && <div><dt>Checkout commit</dt><dd><code>{report.checkout_head}</code></dd></div>}
      <div className="dashboard-workspace__inspection-path"><dt>Cleanup assessment</dt><dd>{report.cleanup_reason}</dd></div>
    </dl>
  </section>;
}
