import { useCallback, useId, useLayoutEffect, useState } from "react";
import { createUuid } from "../lib/id";
import { cancelDashboardReviewRead, inspectDashboardReview, readDashboardReviewHistory } from "../lib/tauri";
import type {
  DashboardInlineReviewComment, DashboardIntegrationPin, DashboardReviewDocument, DashboardReviewPin, DashboardReviewReadError, DashboardReviewRevision,
  DashboardWorkspaceReview, DashboardWorkspaceReviewStatus, DashboardWorkspaceReviewLink,
} from "../lib/types";
import { DashboardIntegrationCompletionControl } from "./DashboardIntegrationCompletion";
import { DashboardReviewActions } from "./DashboardReviewActions";
import { DashboardReviewFeedback, type ReviewFeedbackScope } from "./DashboardReviewFeedback";
import { dashboardErrorCode } from "./DashboardWorktreeInspection";

const PROBLEMS = {
  invalid_profile: "Reconnect with a valid Dashboard teammate profile.",
  access_revoked: "This profile no longer has access to the Dashboard project.",
  unavailable: "The project host is unavailable. Try again after reconnecting.",
  cursor_reset: "Refresh the project connection and open the review again.",
  protocol_error: "Tokn could not verify the selected review.",
  closed: "Reconnect to open the review.",
  busy: "Another review read is finishing. Try again.",
  review_unavailable: "This pull request or revision is unavailable.",
  review_changed: "The pull request revision changed. Open the review again after the project updates.",
  forge_unavailable: "Could not read the pull request. Check GitHub access and try again.",
  cancelled: "The review read was canceled.",
} satisfies Record<DashboardReviewReadError, string>;

type ConnectionLost = (code: "access_revoked" | "closed") => void;
type ReviewSelection = {
  connection_id: string;
  review: DashboardWorkspaceReview;
  feedback_scope: ReviewFeedbackScope;
  worker_provider: string;
  initial_pin?: DashboardReviewPin;
  on_connection_lost: ConnectionLost;
};
type IntegrationContext = {
  task: string;
  board_revision: number;
  pins: DashboardIntegrationPin[];
  worker_owner: string;
  worker_name: string;
};
type ReadState<T> = { kind: "loading" } | { kind: "ready"; value: T } | { kind: "error"; code: DashboardReviewReadError };

function useReviewRead<T>(connection_id: string, on_connection_lost: ConnectionLost,
  read: (request_id: string) => Promise<T>, attempt: number): ReadState<T> {
  const [state, setState] = useState<ReadState<T>>({ kind: "loading" });
  useLayoutEffect(() => {
    let request_id: string;
    try {
      request_id = createUuid();
    } catch {
      setState({ kind: "error", code: "protocol_error" });
      return;
    }
    let pending = true;
    setState({ kind: "loading" });
    void read(request_id).then((value) => {
      if (!pending) return;
      pending = false;
      setState({ kind: "ready", value });
    }, (error: unknown) => {
      if (!pending) return;
      pending = false;
      const code = dashboardErrorCode(error, PROBLEMS);
      if (code === "access_revoked" || code === "closed") on_connection_lost(code);
      else setState({ kind: "error", code });
    });
    return () => {
      if (!pending) return;
      pending = false;
      void cancelDashboardReviewRead({ connection_id, request_id }).catch(() => undefined);
    };
  }, [connection_id, on_connection_lost, read, attempt]);
  return state;
}

function matchingLink(first: DashboardWorkspaceReviewLink, second: DashboardWorkspaceReviewLink): boolean {
  return first.repository === second.repository && first.number === second.number
    && first.base_branch === second.base_branch && first.head_branch === second.head_branch;
}

function matchesPin(revision: DashboardReviewRevision, pin: DashboardReviewPin): boolean {
  return revision.epoch === pin.epoch && revision.evidence.base_sha === pin.base_sha && revision.evidence.head_sha === pin.head_sha;
}

function ReviewReadProblem({ code, retry }: { code: DashboardReviewReadError; retry: () => void }) {
  return <>
    <p className="dashboard-workspace__notice" role="alert">{PROBLEMS[code]}</p>
    {code !== "review_changed" && <button className="secondary-button dashboard-review__retry" type="button" onClick={retry}>
      Retry review read
    </button>}
  </>;
}

export function DashboardReviewPanel({ id, connection_id, review, feedback_scope, worker_provider, initial_pin,
  integration, on_connection_lost }: ReviewSelection & { id: string; integration?: IntegrationContext }) {
  // The card remounts this panel when its displayed pin or connection changes.
  const [selection] = useState(() => ({ connection_id, review, feedback_scope, worker_provider, initial_pin, on_connection_lost }));
  const [attempt, setAttempt] = useState(0);
  const heading_id = useId();
  const readHistory = useCallback(async (request_id: string) => {
    const { connection_id, review, initial_pin } = selection;
    const history = await readDashboardReviewHistory({ connection_id, request_id, job: review.job });
    if (history.job !== review.job || !matchingLink(history.link, review.link)) throw new Error("protocol_error");
    const current = history.revisions.find((revision) => revision.epoch === history.current_epoch);
    const expected = review.evidence && { epoch: review.epoch, base_sha: review.evidence.base_sha, head_sha: review.evidence.head_sha };
    const matches = expected ? current && matchesPin(current, expected) : history.revisions.length === 0;
    if (history.current_epoch !== review.epoch || !matches) throw new Error("review_changed");
    if (initial_pin && !history.revisions.some((item) => matchesPin(item, initial_pin))) {
      throw new Error("review_changed");
    }
    return history;
  }, [selection]);
  const history = useReviewRead(selection.connection_id, selection.on_connection_lost, readHistory, attempt);

  return <section id={id} className="dashboard-review" aria-labelledby={heading_id}>
    <h5 id={heading_id}>Pinned PR review</h5>
    {history.kind === "loading" && <p className="dashboard-workspace__muted" role="status">Loading review revisions…</p>}
    {history.kind === "error" && <ReviewReadProblem code={history.code} retry={() => setAttempt((value) => value + 1)} />}
    {history.kind === "ready" && (history.value.revisions.length === 0
      ? <p className="dashboard-workspace__muted" role="status">No verified review revisions yet</p>
      : <ReviewRevisionPicker selection={selection} revisions={history.value.revisions} current_evidence={review.evidence}
        integration={integration} pending_feedback={review.pending_feedback} />)}
  </section>;
}

function ReviewRevisionPicker({ selection, revisions, current_evidence, integration, pending_feedback }: {
  selection: ReviewSelection;
  revisions: DashboardReviewRevision[];
  current_evidence: DashboardWorkspaceReviewStatus | null;
  integration?: IntegrationContext;
  pending_feedback: number;
}) {
  const current_epoch = selection.review.epoch;
  const [selected_epoch, setSelectedEpoch] = useState(selection.initial_pin?.epoch ?? current_epoch);
  const revision = revisions.find((item) => item.epoch === selected_epoch);
  const evidence = selected_epoch === current_epoch ? current_evidence : revision?.evidence;
  const integrated = current_evidence?.merged && !current_evidence.open && revision
    ? integration?.pins.find((pin) => pin.job === selection.review.job && matchesPin(revision, pin)
      && pin.head_sha === current_evidence.head_sha && pin.merge_commit === current_evidence.merge_commit)
    : undefined;
  return <>
    <label className="dashboard-review__revision">
      Review revision
      <select value={selected_epoch} onChange={(event) => setSelectedEpoch(Number(event.target.value))}>
        {revisions.map((item) => <option key={item.epoch} value={item.epoch}>
          {item.epoch === current_epoch ? "Current" : "Retained"} · Epoch {item.epoch}
        </option>)}
      </select>
    </label>
    {revision && evidence && <PinnedReviewDocument key={selected_epoch} selection={selection} revision={revision}
      review_state={evidence} pending_feedback={pending_feedback} />}
    {integrated && integration && <DashboardIntegrationCompletionControl
      key={JSON.stringify([selection.connection_id, integration.task, integration.board_revision, integrated])}
      connection_id={selection.connection_id} member_id={selection.feedback_scope.member_id}
      selection={{ task: integration.task, board_revision: integration.board_revision, pin: integrated, link: selection.review.link }}
      worker_owner={integration.worker_owner} worker_name={integration.worker_name} on_connection_lost={selection.on_connection_lost} />}
  </>;
}

function PinnedReviewDocument({ selection, revision, review_state, pending_feedback }: {
  selection: ReviewSelection;
  revision: DashboardReviewRevision;
  review_state: DashboardWorkspaceReviewStatus;
  pending_feedback: number;
}) {
  const { base_sha, head_sha } = revision.evidence;
  const { epoch } = revision;
  const [attempt, setAttempt] = useState(0);
  const readDocument = useCallback(async (request_id: string) => {
    const { connection_id, review } = selection;
    const pin = { epoch, base_sha, head_sha };
    const document = await inspectDashboardReview({ connection_id, request_id, job: review.job, pin });
    if (document.job !== review.job || !matchingLink(document.link, review.link) || !matchesPin(document.revision, pin)) {
      throw new Error("protocol_error");
    }
    if (document.current_epoch !== review.epoch) throw new Error("review_changed");
    const { diff_source, observed_base_sha, observed_head_sha, comments } = document.discussion;
    const current = epoch === review.epoch;
    if (current && (observed_base_sha !== base_sha || observed_head_sha !== head_sha)) {
      throw new Error("review_changed");
    }
    if (diff_source === "compare" ? comments.some((comment) => comment.anchor.kind === "current")
      : diff_source !== "pull_request" || !current) {
      throw new Error("protocol_error");
    }
    return document;
  }, [selection, epoch, base_sha, head_sha]);
  const document = useReviewRead(selection.connection_id, selection.on_connection_lost, readDocument, attempt);
  const { open, merged, draft, ci } = review_state;
  const current_open = document.kind === "ready" && epoch === selection.review.epoch && open && !merged;

  return <>
    <dl className="dashboard-workspace__facts">
      <div><dt>Base commit</dt><dd><code>{base_sha}</code></dd></div>
      <div><dt>Head commit</dt><dd><code>{head_sha}</code></dd></div>
    </dl>
    {!open && <p className="dashboard-workspace__muted">{merged ? "Pull request merged" : "Pull request closed"}</p>}
    {document.kind === "loading" && <p className="dashboard-workspace__muted" role="status">Loading pinned diff and comments…</p>}
    {document.kind === "error" && <ReviewReadProblem code={document.code} retry={() => setAttempt((value) => value + 1)} />}
    {document.kind === "ready" && <ReviewContent document={document.value} />}
    <DashboardReviewActions connection_id={selection.connection_id} job={selection.review.job} link={selection.review.link}
      pin={{ epoch, base_sha, head_sha }} ci={ci} may_approve={current_open} may_merge={current_open && !draft}
      on_connection_lost={selection.on_connection_lost} />
    <DashboardReviewFeedback scope={selection.feedback_scope} connection_id={selection.connection_id} job={selection.review.job}
      pin={{ epoch, base_sha, head_sha }} may_send={current_open}
      can_route={selection.worker_provider === "grok"} pending_feedback={pending_feedback}
      on_connection_lost={selection.on_connection_lost} />
  </>;
}

function anchorLabel({ anchor }: DashboardInlineReviewComment): string {
  if (anchor.kind === "unavailable") return "No line anchor available";
  if (anchor.kind === "historical") {
    return anchor.start_line != null
      ? `Historical · Lines ${anchor.start_line}–${anchor.line}` : `Historical · Line ${anchor.line}`;
  }
  const end = `${anchor.side === "left" ? "Left" : "Right"} line ${anchor.line}`;
  return anchor.start_side != null && anchor.start_line != null
    ? `Current · ${anchor.start_side === "left" ? "Left" : "Right"} line ${anchor.start_line} to ${end}`
    : `Current · ${end}`;
}

function ReviewContent({ document }: { document: DashboardReviewDocument }) {
  const { diff_source, observed_base_sha, observed_head_sha, comments } = document.discussion;
  return <>
    <section className="dashboard-review__content" aria-label="Pinned diff">
      <h5>Pinned diff</h5>
      {diff_source === "compare" && <p className="dashboard-workspace__muted">
        {document.revision.epoch === document.current_epoch ? "Commit comparison" : "Retained commit comparison"}
      </p>}
      {document.diff ? <pre className="dashboard-review__diff" tabIndex={0}><code>{document.diff}</code></pre>
        : <p className="dashboard-workspace__muted">No changes in this diff</p>}
    </section>
    <section className="dashboard-review__content" aria-label="Inline comments">
      <h5>Inline comments</h5>
      {diff_source === "compare" && <dl className="dashboard-workspace__facts">
        <div><dt>Discussion observed at base</dt><dd><code>{observed_base_sha}</code></dd></div>
        <div><dt>Discussion observed at head</dt><dd><code>{observed_head_sha}</code></dd></div>
      </dl>}
      {comments.length ? <ol className="dashboard-review__comments">
        {comments.map((comment) => <li key={comment.id}>
          <div className="dashboard-review__comment-heading"><strong>{comment.author ?? "Unknown author"}</strong>
            {comment.reply_to && <span>Reply to comment {comment.reply_to}</span>}
          </div>
          <code>{comment.path}</code>
          <p className="dashboard-workspace__muted">{anchorLabel(comment)}</p>
          <p className="dashboard-workspace__text">{comment.body}</p>
        </li>)}
      </ol> : <p className="dashboard-workspace__muted">No inline comments on this revision</p>}
    </section>
  </>;
}
