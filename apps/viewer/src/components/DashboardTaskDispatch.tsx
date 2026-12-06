import { createContext, useContext, useEffect, useRef, useState, type FormEvent, type ReactNode } from "react";
import { providerLabel } from "../lib/state";
import { confirmDashboardDispatch, getDashboardDispatchStatus, previewDashboardDispatch } from "../lib/tauri";
import {
  DASHBOARD_DISPATCH_PROVIDERS, type DashboardDispatchError, type DashboardDispatchPreview, type DashboardDispatchProvider,
  type DashboardDispatchRequest, type DashboardDispatchStatus,
} from "../lib/types";
import { dashboardErrorCode } from "./DashboardWorktreeInspection";
import "./DashboardTaskDispatch.css";

const PROBLEMS = {
  invalid_profile: "Reconnect with the original Dashboard profile.",
  access_revoked: "This profile no longer has access to the Dashboard project.",
  unavailable: "The project host is unavailable. Reconnect to check this launch.",
  cursor_reset: "Refresh the Dashboard connection.",
  protocol_error: "Tokn could not verify the dispatch response.",
  closed: "Reconnect to check this launch.",
  busy: "A dispatch request is already in progress.",
  not_local_runner: "Check this dispatch on its original local runner.",
  invalid_state_dir: "Enter an absolute path to a valid local runner state folder.",
  dispatch_changed: "The task or checkout changed. Preview the current target before launching.",
  dispatch_unassigned: "The current assignee can launch a worker for this task.",
  dispatch_target_unavailable: "Could not verify this local worktree and base.",
  dispatch_request_unavailable: "The original launch request is unavailable on this runner.",
  dispatch_unconfirmed: "The launch could not be confirmed. Check the same request before retrying.",
  dispatch_observer_unavailable: "Could not start the progress observer. Check this request, then retry it to recover progress.",
} satisfies Record<DashboardDispatchError, string>;

const PROJECT_STATUS = {
  not_admitted: "Project has no admission for this request", admitted: "Job admitted", unavailable: "Waiting for the project host",
} satisfies Record<DashboardDispatchStatus["project"], string>;

const WORKER_STATUS = {
  not_checked: "Waiting for admission", not_found: "Waiting for a worker receipt",
  unavailable: "Local worker receipt unavailable", confirmed: "Worker receipt verified",
} satisfies Record<DashboardDispatchStatus["worker"], string>;

type Intent = Omit<DashboardDispatchRequest, "connection_id">;
type Attempt = {
  intent: Intent;
  action: "confirm" | "status" | null;
  status: DashboardDispatchStatus | null;
  problem: DashboardDispatchError | null;
  checked: boolean;
  confirmations: number;
};

const DispatchTracker = createContext<{
  attempts: ReadonlyMap<string, Attempt>;
  running: Set<string>;
  record: (key: string, attempt: Attempt | null) => void;
} | null>(null);

export function DashboardDispatchProvider({ children }: { children: ReactNode }) {
  const [attempts, setAttempts] = useState<ReadonlyMap<string, Attempt>>(() => new Map());
  const running = useRef(new Set<string>());
  return <DispatchTracker.Provider value={{ attempts, running: running.current, record(key, attempt) {
    setAttempts((current) => {
      const next = new Map(current);
      if (attempt) next.set(key, attempt);
      else next.delete(key);
      return next;
    });
  } }}>{children}</DispatchTracker.Provider>;
}

export function DashboardTaskDispatch({ project_id, member_id, task, assignee, connection_id, board_revision,
  may_launch, prepared_revision, worker_anchor, on_connection_lost }: {
  project_id: string;
  member_id: string;
  task: string;
  assignee: string;
  connection_id?: string;
  board_revision: number;
  may_launch: boolean;
  prepared_revision?: number;
  worker_anchor: (job: string) => string | null;
  on_connection_lost?: (problem: "access_revoked" | "closed") => void;
}) {
  const tracker = useContext(DispatchTracker);
  if (!tracker) throw new Error("Dashboard dispatch requires its workspace tracker");
  const scope = JSON.stringify([project_id, member_id, task]);
  const attempt = tracker.attempts.get(scope);
  const [opened, setOpened] = useState(false);
  const [provider, setProvider] = useState<DashboardDispatchProvider>("grok");
  const [checkout_kind, setCheckoutKind] = useState<"prepared" | "local">(prepared_revision === undefined ? "local" : "prepared");
  const [checkout_path, setCheckoutPath] = useState("");
  const [base, setBase] = useState("");
  const [remote, setRemote] = useState("");
  const [state_dir, setStateDir] = useState("");
  const [preview, setPreview] = useState<DashboardDispatchPreview | null>(null);
  const [previewing, setPreviewing] = useState(false);
  const [problem, setProblem] = useState<DashboardDispatchError | null>(null);
  const observed_request = useRef<string | null>(null);

  const active = may_launch && !!connection_id;
  const runner_state_dir = state_dir.trim() ? state_dir : undefined;
  const valid_checkout = checkout_kind === "prepared" ? prepared_revision !== undefined : !!checkout_path.trim() && !!base.trim();
  const preview_current = preview?.board_revision === board_revision && preview.assignee === assignee
    && (preview.preparation_revision === null || preview.preparation_revision === prepared_revision);

  function connectionProblem(error: unknown): DashboardDispatchError {
    const code = dashboardErrorCode(error, PROBLEMS);
    if (code === "access_revoked" || code === "closed") on_connection_lost?.(code);
    return code;
  }

  async function inspect(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    if (!active || !connection_id || !valid_checkout || previewing || !tracker || tracker.running.has(scope)) return;
    const checkout = checkout_kind === "prepared" && prepared_revision !== undefined
      ? { kind: "prepared" as const, revision: prepared_revision }
      : { kind: "local" as const, path: checkout_path, base: base.trim(), remote: remote.trim() || undefined };
    tracker.running.add(scope);
    setPreviewing(true);
    setProblem(null);
    try {
      const selected = { task, provider, board_revision, checkout };
      const inspected = await previewDashboardDispatch({ connection_id, selection: selected, state_dir: runner_state_dir });
      const revision = checkout.kind === "prepared" ? checkout.revision : null;
      if (inspected.task !== task || inspected.assignee !== assignee || inspected.provider !== provider
        || inspected.board_revision !== board_revision || inspected.preparation_revision !== revision || !inspected.request_id) {
        throw new Error("protocol_error");
      }
      setPreview(inspected);
    } catch (error) {
      setProblem(connectionProblem(error));
    } finally {
      tracker.running.delete(scope);
      setPreviewing(false);
    }
  }

  async function run(attempt: Attempt, action: "confirm" | "status") {
    if (!connection_id || !tracker || tracker.running.has(scope)) return;
    const { intent } = attempt;
    const running_attempt = { ...attempt, action, confirmations: attempt.confirmations + Number(action === "confirm") };
    tracker.running.add(scope);
    tracker.record(scope, running_attempt);
    try {
      const request = { connection_id, ...intent };
      const status = action === "confirm" ? await confirmDashboardDispatch(request) : await getDashboardDispatchStatus(request);
      if (status.task !== task || status.request_id !== intent.request_id
        || status.job !== (status.project === "admitted" ? intent.request_id : null)) throw new Error("protocol_error");
      const keep_problem = action === "status" && (attempt.problem === "dispatch_changed"
        || attempt.problem === "dispatch_target_unavailable" || attempt.problem === "dispatch_observer_unavailable");
      tracker.record(scope, { ...running_attempt, status, action: null,
        problem: keep_problem ? attempt.problem : null, checked: action === "status" });
    } catch (error) {
      const code = connectionProblem(error);
      tracker.record(scope, { ...running_attempt, action: null, problem: code, checked: false });
    } finally {
      tracker.running.delete(scope);
    }
  }

  const request_id = attempt?.intent.request_id;
  useEffect(() => {
    // Returning to a task or profile checks the existing request. It never starts a worker.
    const check_key = JSON.stringify([connection_id, scope, request_id]);
    if (connection_id && attempt && !attempt.action && attempt.status?.worker !== "confirmed"
      && observed_request.current !== check_key) {
      observed_request.current = check_key;
      void run(attempt, "status");
    }
  }, [connection_id, scope, request_id, attempt?.action]);

  function launch() {
    if (!active || !preview_current || !preview || attempt) return;
    const intent = { task, request_id: preview.request_id, state_dir: runner_state_dir };
    setPreview(null);
    setOpened(false);
    void run({ intent, action: null, status: null, problem: null, checked: false, confirmations: 0 }, "confirm");
  }

  if (!active && !attempt) return null;
  const job = attempt?.status?.job;
  const anchor = job && worker_anchor(job);
  const no_saved_launch = attempt?.status?.project === "not_admitted" && attempt.status.approval_saved === false;
  const rejected_before_native_launch = attempt?.confirmations === 1
    && (attempt.problem === "dispatch_changed" || attempt.problem === "dispatch_target_unavailable")
    && (attempt.status?.project === "not_admitted" || attempt.status?.worker === "not_found");
  const expired_preview = attempt?.checked && (no_saved_launch || rejected_before_native_launch);
  const can_retry = active && attempt?.checked && attempt.status?.approval_saved && !expired_preview && (attempt.status.worker !== "confirmed"
    || attempt.problem === "dispatch_observer_unavailable");
  const can_reset = active && (expired_preview || attempt?.status?.worker === "confirmed" && attempt.problem !== "dispatch_observer_unavailable");

  return <section className="dashboard-task-dispatch" aria-label="Worker dispatch">
    {attempt ? <>
      <h3>Worker dispatch</h3>
      <dl className="dashboard-workspace__facts">
        <div><dt>Launch request</dt><dd><code>{attempt.intent.request_id}</code></dd></div>
        {attempt.status && <>
          <div><dt>Project</dt><dd>{PROJECT_STATUS[attempt.status.project]}</dd></div>
          <div><dt>Local worker</dt><dd>{WORKER_STATUS[attempt.status.worker]}</dd></div>
        </>}
      </dl>
      {attempt.action && <p role="status">{attempt.action === "confirm" ? "Confirming worker launch…" : "Checking dispatch status…"}</p>}
      {attempt.problem && <p className="dashboard-workspace__notice" role="alert">{PROBLEMS[attempt.problem]}</p>}
      <div className="dashboard-task-dispatch__actions">
        {anchor && <a className="dashboard-workspace__worker-link" href={`#${anchor}`}>View dispatched worker</a>}
        <button className="secondary-button" type="button" disabled={!connection_id || attempt.action !== null}
          onClick={() => void run(attempt, "status")}>Check dispatch status</button>
        {can_retry && <button className="secondary-button" type="button" disabled={attempt.action !== null}
          onClick={() => void run(attempt, "confirm")}>Retry same launch</button>}
        {can_reset && <button className="secondary-button" type="button" disabled={attempt.action !== null}
          onClick={() => { tracker.record(scope, null); setOpened(true); }}>Preview another launch</button>}
      </div>
    </> : !opened ? <button className="secondary-button" type="button" onClick={() => setOpened(true)}>Launch worker</button>
      : <>
        <h3>Launch worker</h3>
        {preview ? <>
          <dl className="dashboard-workspace__facts">
            <div><dt>Assignee</dt><dd>{preview.assignee}</dd></div>
            <div><dt>Provider</dt><dd>{providerLabel(preview.provider)}</dd></div>
            <div><dt>Repository</dt><dd>{preview.repository ?? "Local repository"}</dd></div>
            <div><dt>Worktree</dt><dd><code>{preview.checkout_path}</code></dd></div>
            <div><dt>Branch</dt><dd>{preview.branch ?? "Detached HEAD"}</dd></div>
            <div><dt>Checkout commit</dt><dd><code>{preview.head}</code></dd></div>
            <div><dt>Base</dt><dd>{preview.base_ref}<code>{preview.base_head}</code></dd></div>
            <div><dt>Checkout state</dt><dd>{preview.dirty ? "Dirty" : "Clean"}</dd></div>
            {preview.preparation_revision !== null && <div><dt>Prepared worktree revision</dt><dd>{preview.preparation_revision}</dd></div>}
          </dl>
          {!preview_current && <p className="dashboard-workspace__notice" role="alert">{PROBLEMS.dispatch_changed}</p>}
          <div className="dashboard-task-dispatch__actions">
            <button className="secondary-button" type="button" disabled={!active || !preview_current} onClick={launch}>Confirm launch</button>
            <button className="secondary-button" type="button" onClick={() => setPreview(null)}>Change target</button>
          </div>
        </> : <form className="dashboard-task-dispatch__form" onSubmit={(event) => void inspect(event)}>
          <fieldset disabled={!active || previewing}>
            <label>Provider
              <select value={provider} onChange={(event) => setProvider(event.target.value as DashboardDispatchProvider)}>
                {DASHBOARD_DISPATCH_PROVIDERS.map((item) => <option key={item} value={item}>{providerLabel(item)}</option>)}
              </select>
            </label>
            <label>Checkout
              <select value={checkout_kind} onChange={(event) => setCheckoutKind(event.target.value === "prepared" ? "prepared" : "local")}>
                <option value="local">Local worktree</option>
                {(prepared_revision !== undefined || checkout_kind === "prepared") &&
                  <option value="prepared" disabled={prepared_revision === undefined}>Prepared worktree</option>}
              </select>
            </label>
            {checkout_kind === "local" && <>
              <label>Worktree path<input value={checkout_path} autoComplete="off" spellCheck={false} required
                onChange={(event) => setCheckoutPath(event.target.value)} /></label>
              <label>Base ref<input value={base} placeholder="refs/heads/main" autoComplete="off" spellCheck={false} required
                onChange={(event) => setBase(event.target.value)} /></label>
            </>}
            <details>
              <summary>Runner options</summary>
              {checkout_kind === "local" && <label>Git remote<input value={remote} placeholder="origin" autoComplete="off"
                onChange={(event) => setRemote(event.target.value)} /></label>}
              <label>Runner state folder<input value={state_dir} autoComplete="off" spellCheck={false}
                onChange={(event) => setStateDir(event.target.value)} /></label>
            </details>
          </fieldset>
          {problem && <p className="dashboard-workspace__notice" role="alert">{PROBLEMS[problem]}</p>}
          {previewing && <p role="status">Inspecting the selected checkout…</p>}
          <div className="dashboard-task-dispatch__actions">
            <button className="secondary-button" type="submit" disabled={!active || !valid_checkout || previewing}>Preview launch</button>
            <button className="secondary-button" type="button" disabled={previewing} onClick={() => setOpened(false)}>Cancel launch</button>
          </div>
        </form>}
      </>}
  </section>;
}
