import { createContext, useContext, useEffect, useId, useRef, useState, type FormEvent, type ReactNode } from "react";
import { createUuid } from "../lib/id";
import { providerLabel } from "../lib/state";
import { getDashboardCoordinatorTaskStatus, readDashboardPrivateCoordinator, sendDashboardCoordinatorTask } from "../lib/tauri";
import {
  PROVIDERS, type DashboardCoordinatorError, type DashboardCoordinatorTaskIntent, type DashboardCoordinatorTaskReceipt,
  type DashboardPrivateCoordinator,
} from "../lib/types";
import { dashboardErrorCode } from "./DashboardWorktreeInspection";
import { DashboardCoordinatorConversation } from "./DashboardCoordinatorConversation";
import "./DashboardTaskCoordinator.css";

export const DASHBOARD_COORDINATOR_PROBLEMS = {
  invalid_profile: "Reconnect with the original teammate profile.",
  access_revoked: "This profile no longer has access to the Dashboard project.",
  unavailable: "Could not reach the project or private coordinator. Try again.",
  cursor_reset: "Reconnect to refresh the shared task.",
  protocol_error: "Tokn could not verify the coordinator request.",
  closed: "Reconnect to check the coordinator request.",
  busy: "Tokn is finishing a coordinator request. Try again.",
  invalid_state_dir: "Tokn could not read the local coordinator state folder.",
  coordinator_unavailable: "Check that your private coordinator is running, then refresh it here.",
  coordinator_changed: "Your private coordinator changed. Refresh it before sending a new outcome.",
  coordinator_task_changed: "The shared task or board revision changed. Review the current selection before sending again.",
  invalid_coordinator_outcome: "Use plain text and shorten the outcome so it fits with the selected task context.",
  coordinator_request_unavailable: "Tokn could not verify the original coordinator request in this profile.",
  coordinator_unconfirmed: "Delivery is unconfirmed. Check the status of the original request.",
} satisfies Record<DashboardCoordinatorError, string>;

const DELIVERY = {
  accepted: "Private coordinator accepted the outcome",
  not_sent: "The outcome was not sent",
  pending: "Waiting for the private coordinator to acknowledge the outcome",
  unknown: "Could not confirm delivery to the private coordinator",
} satisfies Record<DashboardCoordinatorTaskReceipt["status"], string>;

const READINESS = {
  pending: "Starting",
  ready: "Ready",
  unavailable: "Unavailable",
} satisfies Record<DashboardPrivateCoordinator["status"], string>;

type Attempt = Omit<DashboardCoordinatorTaskIntent, "outcome"> & {
  action: "sending" | "checking" | null;
  status: DashboardCoordinatorTaskReceipt["status"] | "missing" | null;
  problem?: DashboardCoordinatorError;
};

type Target = { coordinator: DashboardPrivateCoordinator | null } | { problem: DashboardCoordinatorError } | null;

const Tracker = createContext<{
  attempts: ReadonlyMap<string, Attempt>;
  in_flight: Set<string>;
  save: (key: string, attempt: Attempt) => void;
  target: Target;
  refresh: () => void;
} | null>(null);

export function DashboardCoordinatorProvider({ children, connection_id, on_connection_lost }: {
  children: ReactNode;
  connection_id?: string;
  on_connection_lost?: (problem: "access_revoked" | "closed") => void;
}) {
  const [attempts, setAttempts] = useState<ReadonlyMap<string, Attempt>>(() => new Map());
  const in_flight = useRef(new Set<string>());
  const [read, setRead] = useState<{ connection_id: string; refresh_id: number; target: Target } | null>(null);
  const [refresh_id, setRefreshId] = useState(0);
  const target = read?.connection_id === connection_id && read?.refresh_id === refresh_id ? read.target : null;

  useEffect(() => {
    if (!connection_id) {
      setRead(null);
      return;
    }
    const cancellation = new AbortController();
    void (async () => {
      try {
        const coordinator = await readDashboardPrivateCoordinator(connection_id);
        if (coordinator && !Object.prototype.hasOwnProperty.call(READINESS, coordinator.status)) throw new Error("protocol_error");
        if (!cancellation.signal.aborted) setRead({ connection_id, refresh_id, target: { coordinator } });
      } catch (error) {
        if (cancellation.signal.aborted) return;
        const problem = dashboardErrorCode(error, DASHBOARD_COORDINATOR_PROBLEMS);
        setRead({ connection_id, refresh_id, target: { problem } });
        if (problem === "access_revoked" || problem === "closed") on_connection_lost?.(problem);
      }
    })();
    return () => cancellation.abort();
  }, [connection_id, refresh_id]);

  return <Tracker.Provider value={{ attempts, in_flight: in_flight.current, target,
    refresh() { setRefreshId((revision) => revision + 1); },
    save(key, attempt) { setAttempts((current) => new Map(current).set(key, attempt)); },
  }}>{children}</Tracker.Provider>;
}

export function useDashboardCoordinator() {
  const tracker = useContext(Tracker);
  if (!tracker) throw new Error("Dashboard coordinator requires its workspace provider");
  return tracker;
}

function needsStatus(attempt: Attempt): boolean {
  return attempt.status === null || attempt.status === "pending" || attempt.status === "unknown";
}

export function dashboardCoordinatorProviderLabel(provider: string): string {
  const known = PROVIDERS.find((candidate) => candidate === provider);
  return known ? providerLabel(known) : provider;
}

export function validDashboardCoordinatorMessage(message: string): boolean {
  return message.trim().length > 0 && Array.from(message).length <= 16_384
    && !/[\u0000-\u0008\u000b\u000c\u000e-\u001f\u007f-\u009f]/u.test(message);
}

export function DashboardTaskCoordinator({ project_id, member_id, member_name, task, board_revision, connection_id,
  on_connection_lost }: {
  project_id: string;
  member_id: string;
  member_name: string;
  task: string;
  board_revision: number;
  connection_id?: string;
  on_connection_lost?: (problem: "access_revoked" | "closed") => void;
}) {
  const tracker = useDashboardCoordinator();
  const scope = JSON.stringify([project_id, member_id]);
  const attempt = tracker.attempts.get(scope);
  const { target, refresh } = tracker;
  const [outcome, setOutcome] = useState("");
  const [local_problem, setLocalProblem] = useState<DashboardCoordinatorError | null>(null);
  const [open_conversation, setOpenConversation] = useState<string | null>(null);
  const checked_on_open = useRef<string | null>(null);
  const heading_id = useId();

  function reportConnectionLoss(problem: DashboardCoordinatorError) {
    if (problem === "access_revoked" || problem === "closed") on_connection_lost?.(problem);
  }

  async function run(original: Attempt, input?: string) {
    if (!connection_id || tracker.in_flight.has(scope)) return;
    const { coordinator_id, request_id, task, board_revision } = original;
    tracker.in_flight.add(scope);
    tracker.save(scope, { ...original, action: input === undefined ? "checking" : "sending", problem: undefined });
    try {
      const receipt = input === undefined
        ? await getDashboardCoordinatorTaskStatus({ connection_id, coordinator_id, request_id })
        : await sendDashboardCoordinatorTask(connection_id, { coordinator_id, request_id, task, board_revision, outcome: input });
      if (receipt && (receipt.coordinator_id !== coordinator_id || receipt.request_id !== request_id
        || !Object.prototype.hasOwnProperty.call(DELIVERY, receipt.status))) throw new Error("protocol_error");
      tracker.save(scope, { ...original, action: null, status: receipt?.status ?? "missing", problem: undefined });
    } catch (error) {
      const problem = dashboardErrorCode(error, DASHBOARD_COORDINATOR_PROBLEMS);
      const rejected = input !== undefined && (problem === "invalid_coordinator_outcome" || problem === "coordinator_changed"
        || problem === "coordinator_task_changed" || problem === "coordinator_unavailable");
      tracker.save(scope, { ...original, action: null, status: rejected ? "not_sent" : original.status, problem });
      if (rejected) setOutcome(input);
      if (problem === "coordinator_changed" || problem === "coordinator_unavailable") refresh();
      reportConnectionLoss(problem);
    } finally {
      tracker.in_flight.delete(scope);
    }
  }

  useEffect(() => {
    if (!connection_id || !target || !attempt || attempt.action || !needsStatus(attempt)
      || checked_on_open.current === attempt.request_id) return;
    checked_on_open.current = attempt.request_id;
    void run(attempt);
  }, [connection_id, target, attempt]);

  const coordinator = target && "coordinator" in target ? target.coordinator : null;
  const conversation_key = connection_id && coordinator ? JSON.stringify([connection_id, coordinator.coordinator_id]) : null;
  const conversation_open = conversation_key !== null && open_conversation === conversation_key;
  const awaiting = attempt && (attempt.action !== null || needsStatus(attempt));
  const can_send = Boolean(connection_id && coordinator?.status === "ready" && !awaiting);
  const trimmed = outcome.trim();
  const valid = validDashboardCoordinatorMessage(trimmed);

  function submit(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    if (!coordinator || !can_send || !valid || tracker.in_flight.has(scope)) return;
    let request_id: string;
    try {
      request_id = createUuid();
    } catch {
      setLocalProblem("protocol_error");
      return;
    }
    checked_on_open.current = request_id;
    setLocalProblem(null);
    setOutcome("");
    void run({ coordinator_id: coordinator.coordinator_id, request_id, task, board_revision, action: null, status: null }, trimmed);
  }

  return <section className="dashboard-task-coordinator" aria-labelledby={heading_id}>
    <h3 id={heading_id}>Private coordinator</h3>
    {!connection_id ? <p className="dashboard-workspace__muted" role="status">Reconnect to send an outcome or check its delivery.</p>
      : !target ? <p className="dashboard-workspace__muted" role="status">Checking your private coordinator…</p>
      : "problem" in target ? <p className="dashboard-workspace__notice" role="alert">{DASHBOARD_COORDINATOR_PROBLEMS[target.problem]}</p>
      : !coordinator ? <p className="dashboard-workspace__muted" role="status">Start a private coordinator for this profile to send an outcome.</p>
      : <dl className="dashboard-workspace__facts">
        <div><dt>Recipient</dt><dd>{member_name}’s {dashboardCoordinatorProviderLabel(coordinator.provider)} coordinator</dd></div>
        <div><dt>Coordinator status</dt><dd>{READINESS[coordinator.status]} · {coordinator.tools_enabled ? "Dashboard tools enabled" : "Conversation only"}</dd></div>
        <div><dt>Selected task</dt><dd>{task}</dd></div>
        <div><dt>Board revision</dt><dd>{board_revision}</dd></div>
      </dl>}
    {connection_id && target && coordinator?.status !== "ready" && <button type="button" className="secondary-button"
      onClick={refresh} disabled={Boolean(attempt?.action)}>Refresh coordinator</button>}
    {conversation_key && coordinator?.status === "ready" && !conversation_open && <button type="button" className="secondary-button"
      onClick={() => setOpenConversation(conversation_key)}>Open private conversation</button>}
    {connection_id && coordinator && conversation_open && <DashboardCoordinatorConversation key={conversation_key}
      connection_id={connection_id} coordinator_id={coordinator.coordinator_id}
      on_close={() => setOpenConversation(null)} on_connection_lost={on_connection_lost} />}
    {attempt && <div className="dashboard-task-coordinator__receipt">
      <p className="dashboard-workspace__muted">Last request for {attempt.task} · Board revision {attempt.board_revision}</p>
      {attempt.action && <p role="status">{attempt.action === "sending" ? "Sending private outcome…" : "Checking delivery status…"}</p>}
      {attempt.status && <p role="status">{attempt.status === "missing" ? "No delivery record was found for this request." : DELIVERY[attempt.status]}</p>}
      {attempt.problem && <p className="dashboard-workspace__notice" role="alert">{DASHBOARD_COORDINATOR_PROBLEMS[attempt.problem]}</p>}
      {needsStatus(attempt) && <button type="button" className="secondary-button"
        disabled={!connection_id || !target || attempt.action !== null} onClick={() => void run(attempt)}>Check delivery status</button>}
    </div>}
    {connection_id && coordinator?.status === "ready" && <form onSubmit={submit}>
      <label>Outcome
        <textarea rows={3} value={outcome} onChange={(event) => setOutcome(event.target.value)} disabled={Boolean(awaiting)} required />
      </label>
      <p className="dashboard-workspace__muted">The outcome goes to your private conversation.</p>
      {outcome.length > 0 && !valid && <p className="dashboard-workspace__muted">Enter a plain-text outcome that fits with the task context.</p>}
      {local_problem && <p className="dashboard-workspace__notice" role="alert">{DASHBOARD_COORDINATOR_PROBLEMS[local_problem]}</p>}
      <button className="secondary-button" type="submit" disabled={!can_send || !valid}>Send to coordinator</button>
    </form>}
  </section>;
}
