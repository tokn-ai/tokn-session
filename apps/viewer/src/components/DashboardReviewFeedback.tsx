import { createContext, useContext, useEffect, useRef, useState, type FormEvent, type ReactNode } from "react";
import { createUuid } from "../lib/id";
import { getDashboardReviewFeedbackStatus, sendDashboardReviewFeedback } from "../lib/tauri";
import type {
  DashboardReviewFeedbackError, DashboardReviewFeedbackReceipt, DashboardReviewPin, DashboardSendReviewFeedbackRequest,
} from "../lib/types";
import { dashboardErrorCode } from "./DashboardWorktreeInspection";
import "./DashboardReviewFeedback.css";

const MAX_NOTE_BYTES = 1024;

const PROBLEMS = {
  invalid_profile: "Reconnect with the original Dashboard teammate profile.",
  access_revoked: "This profile no longer has access to the Dashboard project.",
  unavailable: "Feedback could not be confirmed. Check its status after reconnecting.",
  cursor_reset: "Refresh the Dashboard connection and check feedback status.",
  protocol_error: "Tokn could not verify this feedback request.",
  closed: "Reconnect to check this feedback request.",
  busy: "Another feedback request is finishing. Try again.",
  invalid_feedback: "Enter a note of up to 1024 UTF-8 bytes using plain text.",
  feedback_rejected: "The project rejected the feedback request.",
  review_changed: "The pull request revision changed. Open the current review to send new feedback.",
  review_unavailable: "The selected pull request or revision is unavailable.",
  forge_unavailable: "Could not verify the pull request. Check your GitHub access.",
} satisfies Record<DashboardReviewFeedbackError, string>;

const DELIVERY = {
  pending: "Feedback queued", claimed: "The original worker’s runner claimed the feedback",
  delivered: "Delivered to the original worker", not_sent: "Feedback was not sent to the worker",
  uncertain: "The original runner needs to confirm delivery",
} satisfies Record<DashboardReviewFeedbackReceipt["delivery"], string>;

export type ReviewFeedbackScope = { project_id: string; member_id: string };
type Intent = Omit<DashboardSendReviewFeedbackRequest, "connection_id">;
type Attempt = {
  intent: Intent;
  action: "sending" | "checking" | null;
  receipt: DashboardReviewFeedbackReceipt | null;
  missing: boolean;
  problem: DashboardReviewFeedbackError | null;
};

const Tracker = createContext<{
  attempts: ReadonlyMap<string, Attempt>;
  in_flight: Set<string>;
  save: (key: string, attempt: Attempt | null) => void;
} | null>(null);

export function DashboardReviewFeedbackProvider({ children }: { children: ReactNode }) {
  const [attempts, setAttempts] = useState<ReadonlyMap<string, Attempt>>(() => new Map());
  const in_flight = useRef(new Set<string>());
  return <Tracker.Provider value={{ attempts, in_flight: in_flight.current, save(key, attempt) {
    setAttempts((current) => {
      const next = new Map(current);
      if (attempt) next.set(key, attempt);
      else next.delete(key);
      return next;
    });
  } }}>{children}</Tracker.Provider>;
}

function samePin(first: DashboardReviewPin, second: DashboardReviewPin): boolean {
  return first.epoch === second.epoch && first.base_sha === second.base_sha && first.head_sha === second.head_sha;
}

export function DashboardReviewFeedback({ scope, connection_id, job, pin, may_send, can_route, pending_feedback, on_connection_lost }: {
  scope: ReviewFeedbackScope;
  connection_id: string;
  job: string;
  pin: DashboardReviewPin;
  may_send: boolean;
  can_route: boolean;
  pending_feedback: number;
  on_connection_lost: (code: "access_revoked" | "closed") => void;
}) {
  const tracker = useContext(Tracker);
  if (!tracker) throw new Error("Dashboard review feedback requires its workspace tracker");
  const scope_key = JSON.stringify([scope.project_id, scope.member_id, job]);
  const attempt = tracker.attempts.get(scope_key);
  const [note, setNote] = useState("");
  const [route, setRoute] = useState(false);
  const [local_problem, setLocalProblem] = useState<DashboardReviewFeedbackError | null>(null);
  const [opened, setOpened] = useState(false);

  async function run(attempt: Attempt, action: "sending" | "checking") {
    if (!tracker || tracker.in_flight.has(scope_key)) return;
    const { intent } = attempt;
    tracker.in_flight.add(scope_key);
    tracker.save(scope_key, { ...attempt, action, problem: null });
    try {
      const result = action === "sending"
        ? await sendDashboardReviewFeedback({ connection_id, ...intent })
        : await getDashboardReviewFeedbackStatus({ connection_id, job, request_id: intent.request_id, pin: intent.pin });
      if (result && (result.job !== job || result.id !== intent.request_id || !samePin(result, intent.pin)
        || result.route_to_worker !== intent.route_to_worker
        || !Object.prototype.hasOwnProperty.call(DELIVERY, result.delivery))) {
        throw new Error("protocol_error");
      }
      tracker.save(scope_key, { ...attempt, action: null, receipt: result ?? attempt.receipt, missing: result === null, problem: null });
    } catch (error) {
      const problem = dashboardErrorCode(error, PROBLEMS);
      if (action === "sending" && problem === "invalid_feedback") {
        tracker.save(scope_key, null);
        setNote(intent.note);
        setRoute(intent.route_to_worker);
        setLocalProblem(problem);
      } else {
        tracker.save(scope_key, { ...attempt, action: null, missing: false, problem });
      }
      if (problem === "access_revoked" || problem === "closed") on_connection_lost(problem);
    } finally {
      tracker.in_flight.delete(scope_key);
    }
  }

  const request_id = attempt?.intent.request_id;
  useEffect(() => {
    // A restored panel may read an earlier receipt. Only an explicit retry can submit again.
    if (attempt && !attempt.action && (!attempt.receipt || attempt.receipt.delivery === "pending"
      || attempt.receipt.delivery === "claimed" || attempt.receipt.delivery === "uncertain")) {
      void run(attempt, "checking");
    }
  }, [connection_id, scope_key, request_id, pending_feedback]);

  const attempt_is_current = attempt && samePin(attempt.intent.pin, pin);
  const can_write = may_send && (!attempt || !attempt.action && (attempt.receipt || attempt.missing && !attempt_is_current));
  const trimmed = note.trim();
  const valid = trimmed.length > 0 && new TextEncoder().encode(trimmed).length <= MAX_NOTE_BYTES
    && !/[\u0000-\u0008\u000b\u000c\u000e-\u001f\u007f-\u009f]/u.test(trimmed);

  function submit(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    if (!can_write || !valid || tracker?.in_flight.has(scope_key)) return;
    let id: string;
    try {
      id = createUuid();
    } catch {
      setLocalProblem("protocol_error");
      return;
    }
    const intent = { job, pin, request_id: id, note: trimmed, route_to_worker: can_route && route };
    setLocalProblem(null);
    setNote("");
    setRoute(false);
    setOpened(false);
    void run({ intent, action: null, receipt: null, missing: false, problem: null }, "sending");
  }

  if (!may_send && !attempt) return null;
  return <section className="dashboard-review-feedback" aria-label="Review feedback">
    <h5>Review feedback</h5>
    {attempt && <>
      {(!attempt_is_current || attempt.receipt?.historical) && <p className="dashboard-workspace__muted">
        Feedback for epoch {attempt.intent.pin.epoch} · <code>{attempt.intent.pin.head_sha}</code>
      </p>}
      {attempt.action && <p className="dashboard-workspace__muted" role="status">
        {attempt.action === "sending" ? "Sending pinned feedback…" : "Checking feedback status…"}
      </p>}
      {attempt.receipt && <p role="status">{DELIVERY[attempt.receipt.delivery]}</p>}
      {attempt.problem && <p className="dashboard-workspace__notice" role="alert">{PROBLEMS[attempt.problem]}</p>}
      {attempt.missing && <p className="dashboard-workspace__muted" role="status">No receipt was found for this request.</p>}
      <div className="dashboard-review-feedback__actions">
        <button type="button" className="secondary-button" disabled={attempt.action !== null}
          onClick={() => void run(attempt, "checking")}>Check feedback status</button>
        {may_send && attempt_is_current && attempt.missing && !attempt.receipt &&
          <button type="button" className="secondary-button" disabled={attempt.action !== null}
            onClick={() => void run(attempt, "sending")}>Retry same feedback</button>}
      </div>
    </>}
    {can_write && (attempt && !opened
      ? <button type="button" className="secondary-button" onClick={() => setOpened(true)}>Write feedback</button>
      : <form className="dashboard-review-feedback__form" onSubmit={submit}>
        <label>Feedback for this revision
          <textarea value={note} rows={3} onChange={(event) => setNote(event.target.value)} required />
        </label>
        {can_route && <label className="dashboard-review-feedback__route">
          <input type="checkbox" checked={route} onChange={(event) => setRoute(event.target.checked)} />
          Route to the original worker when its runner allows it
        </label>}
        {trimmed && !valid && <p className="dashboard-workspace__muted">{PROBLEMS.invalid_feedback}</p>}
        {local_problem && <p className="dashboard-workspace__notice" role="alert">{PROBLEMS[local_problem]}</p>}
        <button type="submit" className="secondary-button" disabled={!valid}>Send feedback</button>
      </form>)}
  </section>;
}
