import { useEffect, useId, useRef, useState, type FormEvent } from "react";
import { DASHBOARD_COORDINATOR_PROBLEMS } from "../lib/dashboardCoordinatorErrors";
import { confirmDashboardCoordinatorStart, getDashboardCoordinatorStartStatus, previewDashboardCoordinatorStart } from "../lib/tauri";
import {
  DASHBOARD_COORDINATOR_PROVIDERS, type DashboardCoordinatorProviderName, type DashboardCoordinatorStartError,
  type DashboardCoordinatorStartPreview, type DashboardCoordinatorStartStatus,
} from "../lib/types";
import {
  dashboardCoordinatorProviderLabel, useDashboardCoordinator, validDashboardCoordinatorMessage,
} from "./DashboardTaskCoordinator";
import { dashboardErrorCode } from "./DashboardWorktreeInspection";
import "./DashboardCoordinatorSetup.css";

const PROBLEMS = {
  ...DASHBOARD_COORDINATOR_PROBLEMS,
  invalid_coordinator_outcome: "Enter a plain-text first message within the 16,384-character limit.",
  coordinator_start_conflict: "This profile has a coordinator with a different setup or first message.",
  coordinator_start_changed: "The checkout or project board changed. Review the original setup before starting.",
  coordinator_start_target_unavailable: "Check the local worktree path, base ref, and Git remote.",
  coordinator_unconfirmed: "Startup is unconfirmed. Check this request before trying again.",
} satisfies Record<DashboardCoordinatorStartError, string>;

const START_STATUS = {
  previewed: "Ready to confirm",
  reserved: "Startup saved · Confirm the original first message to continue",
  pending: "Starting your private coordinator…",
  ready: "Private coordinator ready",
  unavailable: "Private coordinator unavailable",
} satisfies Record<DashboardCoordinatorStartStatus["status"], string>;

type Launch = {
  preview: DashboardCoordinatorStartPreview;
  status: DashboardCoordinatorStartStatus["status"] | "check_required" | "missing";
};

export function DashboardCoordinatorSetup({ connection_id, board_revision, member_name, on_connection_lost }: {
  connection_id?: string;
  board_revision: number;
  member_name: string;
  on_connection_lost?: (problem: "access_revoked" | "closed") => void;
}) {
  const { target, refresh } = useDashboardCoordinator();
  const coordinator = target && "coordinator" in target ? target.coordinator : null;
  const heading_id = useId();
  const [editing, setEditing] = useState(false);
  const [provider, setProvider] = useState<DashboardCoordinatorProviderName>("grok");
  const [checkout_path, setCheckoutPath] = useState("");
  const [base, setBase] = useState("");
  const [remote, setRemote] = useState("");
  const [tools_enabled, setToolsEnabled] = useState(false);
  const [first_message, setFirstMessage] = useState("");
  const [launch, setLaunch] = useState<Launch | null>(null);
  const [busy, setBusy] = useState<"preview" | "confirm" | "status" | null>(null);
  const [problem, setProblem] = useState<DashboardCoordinatorStartError | null>(null);
  const in_flight = useRef(false);
  const inspected = useRef<string | null>(null);
  const incompatible = problem === "coordinator_incompatible"
    || (target !== null && "problem" in target && target.problem === "coordinator_incompatible");
  const may_preview = Boolean(connection_id && target && "coordinator" in target && !coordinator && !incompatible);

  function begin(action: NonNullable<typeof busy>): boolean {
    if (!connection_id || incompatible || in_flight.current) return false;
    in_flight.current = true;
    setBusy(action);
    setProblem(null);
    return true;
  }

  function finish() {
    in_flight.current = false;
    setBusy(null);
  }

  function setRequestProblem(error: unknown): DashboardCoordinatorStartError {
    const code = dashboardErrorCode(error, PROBLEMS);
    setProblem(code);
    if (code === "access_revoked" || code === "closed") on_connection_lost?.(code);
    return code;
  }

  async function inspectCheckout(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    if (!connection_id || !may_preview || !checkout_path.trim() || !base.trim() || !begin("preview")) return;
    try {
      const result = await previewDashboardCoordinatorStart(connection_id, {
        provider, checkout_path, base: base.trim(), remote: remote.trim() || undefined, tools_enabled, board_revision,
      });
      if (!result.request_id || result.provider !== provider || result.tools_enabled !== tools_enabled
        || result.board_revision !== board_revision) throw new Error("protocol_error");
      setLaunch({ preview: result, status: "previewed" });
    } catch (error) {
      if (setRequestProblem(error) === "coordinator_start_conflict") refresh();
    } finally {
      finish();
    }
  }

  function applyStatus(result: DashboardCoordinatorStartStatus, request_id: string) {
    if (result.request_id !== request_id || result.preview.request_id !== request_id
      || !Object.prototype.hasOwnProperty.call(START_STATUS, result.status)) throw new Error("protocol_error");
    setLaunch({ preview: result.preview, status: result.status });
    if (result.status === "ready" || result.status === "pending" || result.status === "unavailable") setFirstMessage("");
    if (result.status !== launch?.status && result.status !== "previewed") refresh();
  }

  async function checkStartup(request_id: string) {
    if (!connection_id || !begin("status")) return;
    try {
      const result = await getDashboardCoordinatorStartStatus(connection_id, request_id);
      if (result) applyStatus(result, request_id);
      else {
        setLaunch((current) => current?.preview.request_id === request_id ? { ...current, status: "missing" } : current);
        refresh();
      }
    } catch (error) {
      setRequestProblem(error);
    } finally {
      finish();
    }
  }

  const preview = launch?.preview;
  const launch_id = preview?.request_id;
  const recover_id = launch_id && (launch?.status === "check_required" || launch?.status === "reserved" || launch?.status === "pending")
    ? launch_id : coordinator?.status !== "ready" ? coordinator?.coordinator_id : undefined;

  useEffect(() => {
    if (!connection_id || !target || !recover_id || busy || incompatible) return;
    const key = JSON.stringify([connection_id, recover_id]);
    if (inspected.current === key) return;
    inspected.current = key;
    void checkStartup(recover_id);
  }, [connection_id, target, recover_id, busy, incompatible]);

  useEffect(() => {
    if (!connection_id || !target || !launch_id || launch?.status !== "pending" || busy || problem || incompatible) return;
    const timer = setTimeout(() => void checkStartup(launch_id), 1500);
    return () => clearTimeout(timer);
  }, [connection_id, target, launch, launch_id, busy, problem, incompatible]);

  const preview_current = preview?.board_revision === board_revision;
  const may_confirm = launch?.status === "reserved" && (!coordinator || coordinator.coordinator_id === launch_id)
    || (launch?.status === "previewed" && preview_current && may_preview);
  const first_message_valid = validDashboardCoordinatorMessage(first_message);

  async function confirm(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    if (!connection_id || !launch || !may_confirm || !first_message_valid || !begin("confirm")) return;
    const request_id = launch.preview.request_id;
    inspected.current = JSON.stringify([connection_id, request_id]);
    try {
      const result = await confirmDashboardCoordinatorStart(connection_id, { request_id, first_message });
      applyStatus(result, request_id);
    } catch (error) {
      const code = setRequestProblem(error);
      if (code !== "invalid_coordinator_outcome") setLaunch({ ...launch, status: "check_required" });
      if (code === "coordinator_start_changed") inspected.current = null;
      if (code === "coordinator_start_conflict" || code === "coordinator_start_changed") refresh();
    } finally {
      finish();
    }
  }

  function changeSetup() {
    setLaunch(null);
    setProblem(null);
    setEditing(true);
  }

  return <section className="dashboard-coordinator-setup" aria-labelledby={heading_id}>
    <h2 id={heading_id}>Project coordinator</h2>
    {!connection_id ? <p className="dashboard-workspace__muted" role="status">Reconnect to manage your coordinator.</p>
      : target && "problem" in target ? <>
        <p className="dashboard-workspace__notice" role="alert">{PROBLEMS[target.problem]}</p>
        {!incompatible && <button className="secondary-button" type="button" onClick={refresh} disabled={busy !== null}>Refresh coordinator</button>}
      </> : !target ? <p className="dashboard-workspace__muted" role="status">Checking coordinator setup…</p>
      : coordinator ? <p>{member_name}’s {dashboardCoordinatorProviderLabel(coordinator.provider)} coordinator
          {coordinator.status === "ready" ? " · Ready" : coordinator.status === "pending" ? " · Starting" : " · Unavailable"}</p>
      : !launch && !editing && !incompatible && <button className="secondary-button" type="button" onClick={() => setEditing(true)}>Set up coordinator</button>}
    {may_preview && editing && !launch && <form onSubmit={(event) => void inspectCheckout(event)}>
      <fieldset disabled={busy !== null}>
        <label>Provider
          <select value={provider} onChange={(event) => setProvider(event.target.value as DashboardCoordinatorProviderName)}>
            {DASHBOARD_COORDINATOR_PROVIDERS.map((item) => <option key={item} value={item}>{dashboardCoordinatorProviderLabel(item)}</option>)}
          </select>
        </label>
        <label>Worktree path
          <input value={checkout_path} placeholder="/path/to/worktree" autoComplete="off" spellCheck={false} required
            onChange={(event) => setCheckoutPath(event.target.value)} />
        </label>
        <label>Base ref
          <input value={base} placeholder="refs/heads/dev" autoComplete="off" spellCheck={false} required
            onChange={(event) => setBase(event.target.value)} />
        </label>
        <label>Git remote (optional)
          <input value={remote} placeholder="origin" autoComplete="off" spellCheck={false} onChange={(event) => setRemote(event.target.value)} />
        </label>
        <label className="dashboard-coordinator-setup__consent">
          <input type="checkbox" checked={tools_enabled} onChange={(event) => setToolsEnabled(event.target.checked)} />
          <span>Allow scoped Dashboard tools</span>
        </label>
        <p className="dashboard-workspace__muted">Scoped tools let the coordinator read and add shared tasks, exchange requests with teammates, and start workers you’ve approved.</p>
      </fieldset>
      <div className="dashboard-coordinator-setup__actions">
        <button className="secondary-button" type="submit" disabled={busy !== null || !checkout_path.trim() || !base.trim()}>Preview setup</button>
        <button className="secondary-button" type="button" disabled={busy !== null} onClick={() => { setEditing(false); setProblem(null); }}>Cancel setup</button>
      </div>
    </form>}
    {launch?.status === "ready" && <p role="status">{START_STATUS.ready}</p>}
    {launch && launch.status !== "ready" && <>
      <dl className="dashboard-workspace__facts">
        <div><dt>Teammate</dt><dd>{member_name}</dd></div>
        <div><dt>Provider</dt><dd>{dashboardCoordinatorProviderLabel(launch.preview.provider)}</dd></div>
        <div><dt>Repository</dt><dd>{launch.preview.repository ?? "Local repository"}</dd></div>
        <div><dt>Worktree</dt><dd><code>{launch.preview.checkout_path}</code></dd></div>
        <div><dt>Branch</dt><dd>{launch.preview.branch ?? "Detached HEAD"}</dd></div>
        <div><dt>Checkout commit</dt><dd><code>{launch.preview.head}</code></dd></div>
        <div><dt>Base</dt><dd>{launch.preview.base_ref}<code>{launch.preview.base_head}</code></dd></div>
        <div><dt>Checkout state</dt><dd>{launch.preview.dirty ? "Dirty" : "Clean"}</dd></div>
        <div><dt>Tool access</dt><dd>{launch.preview.tools_enabled ? "Scoped Dashboard tools" : "Private conversation"}</dd></div>
        <div><dt>Board revision</dt><dd>{launch.preview.board_revision}</dd></div>
      </dl>
      {!incompatible && busy === null && launch.status !== "previewed" && <p role="status">{launch.status === "check_required"
        ? "Check whether this start request reached the coordinator."
        : launch.status === "missing" ? "Preview the setup again to start a coordinator." : START_STATUS[launch.status]}</p>}
      {launch.status === "previewed" && !preview_current && <p className="dashboard-workspace__notice" role="alert">
        The shared board changed. Preview the setup again before starting.
      </p>}
      {!incompatible && (launch.status === "previewed" || launch.status === "reserved") && <form onSubmit={(event) => void confirm(event)}>
        <label>{launch.status === "reserved" ? "Original first message" : "First message"}
          <textarea value={first_message} rows={3} disabled={!connection_id || busy !== null} required
            onChange={(event) => setFirstMessage(event.target.value)} />
        </label>
        <p className="dashboard-workspace__muted">The first message goes to your private conversation with the shared project brief.</p>
        <button className="secondary-button" type="submit" disabled={!connection_id || busy !== null || !may_confirm || !first_message_valid}>
          {launch.status === "reserved" ? "Retry same start" : "Start private coordinator"}
        </button>
      </form>}
      <div className="dashboard-coordinator-setup__actions">
        {!incompatible && (launch.status === "check_required" || launch.status === "pending" || launch.status === "reserved" || launch.status === "unavailable")
          && <button className="secondary-button" type="button" disabled={!connection_id || busy !== null}
            onClick={() => void checkStartup(launch.preview.request_id)}>Check startup status</button>}
        {(launch.status === "previewed" || launch.status === "missing") && may_preview &&
          <button className="secondary-button" type="button" disabled={busy !== null} onClick={changeSetup}>Change setup</button>}
      </div>
    </>}
    {coordinator && !launch && !incompatible && coordinator.status !== "ready" && <button className="secondary-button" type="button"
      disabled={!connection_id || busy !== null} onClick={() => void checkStartup(coordinator.coordinator_id)}>Check startup status</button>}
    {busy && <p role="status">{busy === "preview" ? "Inspecting the worktree…" : busy === "confirm" ? "Starting your private coordinator…" : "Checking startup status…"}</p>}
    {problem && <p className="dashboard-workspace__notice" role="alert">{PROBLEMS[problem]}</p>}
  </section>;
}
