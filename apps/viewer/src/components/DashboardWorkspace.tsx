import { useEffect, useId, useLayoutEffect, useRef, useState, type FormEvent, type ReactNode } from "react";
import { formatTimestamp, providerLabel } from "../lib/state";
import { closeDashboardWorkspace, openDashboardWorkspace, watchDashboardWorkspace } from "../lib/tauri";
import {
  PROVIDERS, type DashboardIntegrationPin, type DashboardWorkspaceAttentionItem, type DashboardWorkspaceCiFailure, type DashboardWorkspaceError,
  type DashboardWorkspaceJob, type DashboardWorkspacePreparedWorktree, type DashboardWorkspaceReview,
  type DashboardWorkspaceReviewStatus, type DashboardWorkspaceSnapshot, type DashboardWorkspaceTask,
} from "../lib/types";
import { PanelIcon } from "./Icons";
import { DashboardCoordinatorSetup } from "./DashboardCoordinatorSetup";
import { DashboardCompletedIntegration } from "./DashboardIntegrationCompletion";
import { DashboardReviewFeedbackProvider } from "./DashboardReviewFeedback";
import { DashboardReviewPanel } from "./DashboardReviewPanel";
import { DashboardCoordinatorProvider, DashboardTaskCoordinator } from "./DashboardTaskCoordinator";
import { DashboardDispatchProvider, DashboardTaskDispatch } from "./DashboardTaskDispatch";
import { DashboardWorktreeInspection, dashboardErrorCode } from "./DashboardWorktreeInspection";
import "./DashboardWorkspace.css";

const DEFAULT_PORT = 7668;
const RETRY_DELAY_MS = 750;

const PROBLEMS = {
  invalid_profile: "Choose a valid Dashboard teammate profile folder.",
  access_revoked: "This profile no longer has access to the Dashboard project.",
  unavailable: "The project host is unavailable. Check the host and port, then reconnect.",
  cursor_reset: "Reconnect to refresh project activity.",
  protocol_error: "Tokn could not verify the Dashboard connection. Check the project host and profile.",
  closed: "The Dashboard connection closed. Reconnect to continue.",
  busy: "Tokn is finishing a Dashboard request. Try again.",
} satisfies Record<DashboardWorkspaceError, string>;

type WorkspaceView = { kind: "closed"; problem?: DashboardWorkspaceError }
  | { kind: "connecting" }
  | { kind: "connected"; connection_id: string; snapshot: DashboardWorkspaceSnapshot; stale: boolean; inspection_epoch: number };

type WorktreeInspectionScope = {
  connection_id: string;
  epoch: number;
  on_connection_lost: (problem: "access_revoked" | "closed") => void;
};
type AttentionTarget = { task: string; job: string | null; integration?: DashboardIntegrationPin };
type WorkspaceSelection = {
  task_id: string | null;
  review_key: string | null;
  attention?: AttentionTarget & { activation: number };
};

const WORKER_STATUS = {
  starting: "Starting", running: "Running", idle: "Idle", stopping: "Stopping",
  stopped: "Stopped", failed: "Failed", unavailable: "Unavailable",
};
const WORKTREE_STATUS = {
  clean: "Clean", dirty: "Dirty", changed: "Changed", missing: "Missing", unavailable: "Unavailable",
};
const CI_STATUS = {
  pending: "Pending", failing: "Failing", passing: "Passing", none: "No checks", unknown: "Unknown",
};
const CI_FAILURE_STATUS = {
  failure: "Failed", error: "Error", cancelled: "Cancelled", action_required: "Action required",
  startup_failure: "Startup failed", stale: "Stale", timed_out: "Timed out",
} satisfies Record<DashboardWorkspaceCiFailure["conclusion"], string>;
const ATTENTION_LABELS = {
  worker_needs_input: { label: "Worker needs input", tone: "needs_input" },
  task_blocker: { label: "Task blocker", tone: "needs_input" },
  worktree_missing: { label: "Worktree missing", tone: "failed" },
  job_failed: { label: "Worker failed", tone: "failed" },
  job_stopped: { label: "Worker stopped", tone: undefined },
  job_unavailable: { label: "Worker unavailable", tone: "failed" },
  job_report_stale: { label: "Worker report stale", tone: "stale" },
  ci_failing: { label: "CI failing", tone: "failing" },
  open_review: { label: "Open pull request", tone: undefined },
  review_unobserved: { label: "Pull request awaiting review update", tone: "pending" },
  integration_pending: { label: "Merged PR needs verification", tone: "pending" },
} satisfies Record<DashboardWorkspaceAttentionItem["kind"], { label: string; tone?: string }>;

function waitToRetry(signal: AbortSignal): Promise<void> {
  if (signal.aborted) return Promise.resolve();
  return new Promise((resolve) => {
    const stop = () => {
      clearTimeout(timer);
      signal.removeEventListener("abort", stop);
      resolve();
    };
    const timer = setTimeout(stop, RETRY_DELAY_MS);
    signal.addEventListener("abort", stop, { once: true });
  });
}

async function followWorkspace(connection_id: string, initial: DashboardWorkspaceSnapshot, signal: AbortSignal,
  on_update: (snapshot: DashboardWorkspaceSnapshot | null) => void, on_stale: () => void,
  on_lost: (problem: DashboardWorkspaceError) => void): Promise<void> {
  let after = initial.revision;
  while (!signal.aborted) {
    let snapshot: DashboardWorkspaceSnapshot | null;
    try {
      snapshot = await watchDashboardWorkspace({ connection_id, after });
    } catch (error) {
      if (signal.aborted) return;
      const problem = dashboardErrorCode(error, PROBLEMS);
      if (problem === "cursor_reset" && after > 0) {
        after = 0;
        on_stale();
        continue;
      }
      if (problem === "unavailable" || problem === "busy") {
        on_stale();
        await waitToRetry(signal);
        continue;
      }
      on_lost(problem);
      return;
    }
    if (signal.aborted) return;
    const invalid = snapshot === null ? after === 0 : snapshot.project_id !== initial.project_id
      || snapshot.member_id !== initial.member_id || snapshot.revision <= after;
    if (invalid) {
      on_lost("protocol_error");
      return;
    }
    if (snapshot) after = snapshot.revision;
    on_update(snapshot);
  }
}

function releaseConnection(connection_id: string) {
  void closeDashboardWorkspace(connection_id).catch(() => undefined);
}

function ReportTime({ seconds }: { seconds: number }) {
  const date = new Date(seconds * 1000);
  if (!Number.isFinite(date.getTime())) return <>Timestamp unavailable</>;
  const timestamp = date.toISOString();
  return <time dateTime={timestamp} title={timestamp}>{formatTimestamp(timestamp)}</time>;
}

function jobProviderLabel(provider: string) {
  const known_provider = PROVIDERS.find((candidate) => candidate === provider);
  return known_provider ? providerLabel(known_provider) : provider;
}

function FailedChecks({ failures }: { failures: NonNullable<DashboardWorkspaceReviewStatus["failure_diagnostics"]> }) {
  return <>
    {failures.checks.length > 0 && <ul className="dashboard-workspace__check-list" aria-label="Failed checks">
      {failures.checks.map((check) => <li key={JSON.stringify([check.source, check.label, check.conclusion])}>
        <span>{check.label}</span>{" "}
        <span className="dashboard-workspace__muted">{CI_FAILURE_STATUS[check.conclusion]}</span>
      </li>)}
    </ul>}
    {failures.omitted_count > 0 && <span className="dashboard-workspace__muted">
      {failures.omitted_count} additional failing {failures.omitted_count === 1 ? "check" : "checks"}
    </span>}
  </>;
}

function ProjectAttention({ snapshot, stale, on_open }: {
  snapshot: DashboardWorkspaceSnapshot;
  stale: boolean;
  on_open: (target: AttentionTarget, review?: DashboardWorkspaceReview) => void;
}) {
  const heading_id = useId();
  const tasks = new Map(snapshot.tasks.map((task) => [task.id, task]));
  const jobs = new Map(snapshot.jobs.map((job) => [job.id, job]));
  const reviews = new Map(snapshot.reviews.map((review) => [review.job, review]));
  const names = new Map(snapshot.members.map((member) => [member.id, member.name]));
  const cards = snapshot.attention.map((item) => {
    const task = tasks.get(item.task);
    const job = item.job === null ? undefined : jobs.get(item.job);
    if (!task || (item.job !== null && job?.task !== item.task)
      || !Object.prototype.hasOwnProperty.call(ATTENTION_LABELS, item.kind)) return null;
    const presentation = ATTENTION_LABELS[item.kind];
    const review = job && reviews.get(job.id);
    const evidence = review?.evidence;
    const pin = item.review;
    const current_review = (item.kind === "ci_failing" || item.kind === "open_review") && pin && review
      && evidence?.open && !evidence.merged && review.epoch === pin.epoch
      && evidence.base_sha === pin.base_sha && evidence.head_sha === pin.head_sha ? review : undefined;
    const integration = item.integration;
    const merged_review = item.kind === "integration_pending" && job && !task.completed
      && task.assignee === names.get(snapshot.member_id) && review && evidence?.merged && !evidence.open
      && evidence.merge_commit && (!integration || (integration.job === job.id
        && integration.head_sha === evidence.head_sha && integration.merge_commit === evidence.merge_commit)) ? review : undefined;
    if (item.kind === "integration_pending" && !merged_review) return null;
    const open_review = stale ? undefined : current_review ?? merged_review;
    const action = !open_review ? (job ? "Open worker" : "Open task")
      : merged_review ? (integration ? "Open merged review" : "Open review history") : "Open review";
    const epoch_label = open_review && merged_review && integration ? ` at epoch ${integration.epoch}` : "";
    const failures = item.kind === "ci_failing" && current_review?.evidence?.failure_diagnostics;
    const linked_review = item.kind === "review_unobserved" ? review : current_review ?? merged_review;
    return <li className="dashboard-workspace__attention-card" key={JSON.stringify([
      item.kind, item.task, item.job, item.blocker,
      integration?.epoch, integration?.base_sha, integration?.head_sha, integration?.merge_commit,
    ])}>
      <div className="dashboard-workspace__attention-title">
        <h3>{item.task}</h3>
        <span className="dashboard-workspace__status" data-tone={stale ? undefined : presentation.tone}>{presentation.label}</span>
      </div>
      {job && <p className="dashboard-workspace__muted">{jobProviderLabel(job.provider)} · {names.get(job.owner) ?? "Unknown teammate"}</p>}
      {linked_review && <p className="dashboard-workspace__attention-pr">
        {linked_review.link.repository}#{linked_review.link.number}
        {current_review && pin && <code title={pin.head_sha}>{pin.head_sha.slice(0, 12)}</code>}
        {merged_review?.evidence?.merge_commit && <code title={merged_review.evidence.merge_commit}>
          {merged_review.evidence.merge_commit.slice(0, 12)}
        </code>}
      </p>}
      {merged_review && integration && <p className="dashboard-workspace__muted">Reviewed epoch {integration.epoch}</p>}
      {merged_review && !integration && <p className="dashboard-workspace__muted">The original review pair is unavailable.</p>}
      {failures && <div className="dashboard-workspace__attention-checks"><FailedChecks failures={failures} /></div>}
      <button className="secondary-button" type="button" aria-label={`${action} for ${item.task}${epoch_label}`}
        onClick={() => on_open({ task: item.task, job: item.job, integration: open_review ? integration : undefined }, open_review)}>
        {action}
      </button>
    </li>;
  }).filter((card) => card !== null);
  return <section className="dashboard-workspace__attention" aria-labelledby={heading_id}>
    <h2 id={heading_id}>Project attention</h2>
    {cards.length ? <ul className="dashboard-workspace__attention-list">{cards}</ul>
      : <p className="dashboard-workspace__muted">No items need attention</p>}
  </section>;
}

function PreparedWorktreeDetails({ prepared, owner_name, worker_anchor }: {
  prepared: DashboardWorkspacePreparedWorktree;
  owner_name: string;
  worker_anchor: string | null;
}) {
  const { target } = prepared;
  return <section className="dashboard-workspace__preparation" aria-label="Prepared worktree">
    <h3>Prepared worktree</h3>
    <dl className="dashboard-workspace__facts">
      <div><dt>Prepared by</dt><dd>{owner_name}</dd></div>
      <div><dt>Clean when verified</dt><dd><ReportTime seconds={prepared.verified_at} /></dd></div>
      <div><dt>Repository</dt><dd>{target.repository ?? "Local repository"}</dd></div>
      <div><dt>Branch</dt><dd>{target.branch ?? "Detached HEAD"}</dd></div>
      <div><dt>Base</dt><dd>{target.base_ref}<code>{target.base_head}</code></dd></div>
      <div><dt>Preparation revision</dt><dd>{prepared.revision}</dd></div>
      {prepared.linked_job && <div><dt>Linked worker</dt><dd>
        {worker_anchor
          ? <a className="dashboard-workspace__worker-link" href={`#${worker_anchor}`}><code>{prepared.linked_job}</code></a>
          : <code>{prepared.linked_job}</code>}
      </dd></div>}
    </dl>
  </section>;
}

function ReviewDetails({ review, checkout_head, report_is_historical, controls }: {
  review: DashboardWorkspaceReview;
  checkout_head: string | null;
  report_is_historical: boolean;
  controls?: ReactNode;
}) {
  const { link, evidence } = review;
  const failures = evidence?.failure_diagnostics;
  const state = !evidence ? "Linked" : evidence.merged ? "Merged" : !evidence.open ? "Closed" : evidence.draft ? "Draft" : "Open";
  return <section className="dashboard-workspace__review" aria-label="Pull request">
    <h5>{link.repository}#{link.number}</h5>
    <dl className="dashboard-workspace__facts">
      <div><dt>Pull request</dt><dd>{state}</dd></div>
      <div><dt>CI</dt><dd>
        <span className="dashboard-workspace__status" data-tone={evidence?.ci}>{evidence ? CI_STATUS[evidence.ci] : "Awaiting review"}</span>
        {evidence && checkout_head && checkout_head !== evidence.head_sha && <span className="dashboard-workspace__muted">
          {report_is_historical ? "Review differs from the last reported checkout" : "Review covers a different commit"}
        </span>}
      </dd></div>
      <div><dt>Review base</dt><dd>{link.base_branch}{evidence && <code>{evidence.base_sha}</code>}</dd></div>
      <div><dt>Review head</dt><dd>{link.head_branch}{evidence && <code>{evidence.head_sha}</code>}</dd></div>
      {failures && <div className="dashboard-workspace__ci-failures">
        <dt>Failed checks</dt>
        <dd><FailedChecks failures={failures} /></dd>
      </div>}
      {evidence?.merge_commit && <div><dt>Merge commit</dt><dd><code>{evidence.merge_commit}</code></dd></div>}
      {review.pending_feedback > 0 && <div><dt>Pending feedback</dt><dd>{review.pending_feedback}</dd></div>}
    </dl>
    {controls}
  </section>;
}

function WorkerJob({ job, review, owner_name, anchor, snapshot_stale, inspection, review_controls }: {
  job: DashboardWorkspaceJob;
  review?: DashboardWorkspaceReview;
  owner_name: string;
  anchor: string;
  snapshot_stale: boolean;
  inspection?: WorktreeInspectionScope;
  review_controls?: ReactNode;
}) {
  const { observation, target } = job;
  const checkout_head = observation?.head ?? null;
  const report_is_historical = job.report_stale || snapshot_stale;
  const worktree = observation ? WORKTREE_STATUS[observation.worktree] : target.dirty ? "Dirty at admission" : "Awaiting observation";
  const status = observation ? WORKER_STATUS[observation.status] : "Awaiting observation";
  const observed_checkout_label = report_is_historical ? "Last reported checkout commit" : "Checkout commit";
  return <article className="dashboard-workspace__job" id={anchor} tabIndex={-1}>
    <header>
      <h4>{jobProviderLabel(job.provider)} · {owner_name}</h4>
      <div className="dashboard-workspace__worker-status">
        {job.report_stale && <span className="dashboard-workspace__status" data-tone="stale">Worker report stale</span>}
        <span className="dashboard-workspace__status" data-tone={report_is_historical ? undefined : observation?.status}>
          {report_is_historical && observation ? `Last reported ${status.toLowerCase()}` : status}
        </span>
        {observation?.needs_input && <span className="dashboard-workspace__status" data-tone={report_is_historical ? undefined : "needs_input"}>
          {report_is_historical ? "Input was requested" : "Needs input"}
        </span>}
      </div>
    </header>
    <dl className="dashboard-workspace__facts">
      <div><dt>Repository</dt><dd>{target.repository ?? "Local repository"}</dd></div>
      <div><dt>{report_is_historical && observation ? "Last reported worktree" : "Worktree"}</dt><dd>{worktree}</dd></div>
      <div><dt>Admitted branch</dt><dd>{target.branch ?? "Detached HEAD"}</dd></div>
      <div><dt>{checkout_head ? observed_checkout_label : "Admitted commit"}</dt><dd><code>{checkout_head ?? target.head}</code></dd></div>
      <div><dt>Admitted base</dt><dd>{target.base_ref}<code>{target.base_head}</code></dd></div>
      {job.observed_at !== null && <div><dt>Last report</dt><dd><ReportTime seconds={job.observed_at} /></dd></div>}
      <div><dt>Worker ID</dt><dd><code>{job.id}</code></dd></div>
      {job.preparation_revision !== null && <div><dt>Preparation revision</dt><dd>{job.preparation_revision}</dd></div>}
    </dl>
    {inspection && <DashboardWorktreeInspection key={`${inspection.connection_id}-${inspection.epoch}-${job.task}-${job.id}`}
      connection_id={inspection.connection_id} job={job.id} task={job.task} on_connection_lost={inspection.on_connection_lost} />}
    {review && <ReviewDetails review={review} checkout_head={checkout_head} report_is_historical={report_is_historical}
      controls={review_controls} />}
  </article>;
}

function reviewReadKey(review: DashboardWorkspaceReview, scope: WorktreeInspectionScope): string {
  const { repository, number, base_branch, head_branch } = review.link;
  return JSON.stringify([scope.connection_id, scope.epoch, review.job, repository, number, base_branch, head_branch,
    review.epoch, review.evidence?.base_sha, review.evidence?.head_sha]);
}

function workerAnchor(detail_id: string, job: string): string {
  return `${detail_id}-worker-${job}`;
}

function TaskDetails({ task, snapshot, detail_id, snapshot_stale, inspection, selection, on_review }: {
  task: DashboardWorkspaceTask;
  snapshot: DashboardWorkspaceSnapshot;
  detail_id: string;
  snapshot_stale: boolean;
  inspection?: WorktreeInspectionScope;
  selection: WorkspaceSelection;
  on_review: (review_key: string | null) => void;
}) {
  const review_panel_id = useId();
  const navigation = selection.attention;
  const jobs = snapshot.jobs.filter((job) => job.task === task.id);
  const prepared = snapshot.prepared_worktrees.find((candidate) => candidate.task === task.id);
  const reviews = new Map(snapshot.reviews.map((review) => [review.job, review]));
  const artifacts = snapshot.artifacts.filter((artifact) => artifact.task === task.id);
  const names = new Map(snapshot.members.map((member) => [member.id, member.name]));
  const is_assignee = names.get(snapshot.member_id) === task.assignee;
  const completion = task.completed && snapshot.integration_completions?.find((item) => item.task === task.id);
  const candidates = new Map<string, DashboardIntegrationPin[]>();
  if (is_assignee && !task.completed) {
    for (const item of snapshot.attention) {
      if (item.kind !== "integration_pending" || item.task !== task.id || !item.integration || item.integration.job !== item.job) continue;
      const pins = candidates.get(item.integration.job) ?? [];
      pins.push(item.integration);
      candidates.set(item.integration.job, pins);
    }
  }
  const linked_worker = jobs.find((job) => job.id === prepared?.linked_job && job.preparation_revision === prepared.revision);
  const scope_key = `${inspection?.connection_id ?? "offline"}-${inspection?.epoch ?? 0}`;
  useLayoutEffect(() => {
    if (navigation?.task !== task.id) return;
    const worker = navigation.job && document.getElementById(workerAnchor(detail_id, navigation.job));
    (worker || document.getElementById(`${detail_id}-title`))?.focus();
  }, [detail_id, navigation, task.id]);
  return <section className="dashboard-workspace__task" id={detail_id} aria-labelledby={`${detail_id}-title`}>
    <div className="dashboard-workspace__task-head">
      <h2 id={`${detail_id}-title`} tabIndex={-1}>{task.id}</h2>
      <p>Assigned to {task.assignee} · {task.completed ? "Completed" : "Open"}</p>
    </div>
    <p className="dashboard-workspace__text">{task.prompt}</p>
    {completion && <DashboardCompletedIntegration record={completion}
      worker_anchor={jobs.some((job) => job.id === completion.integration.job) ? workerAnchor(detail_id, completion.integration.job) : undefined} />}
    <DashboardTaskCoordinator key={`coordinator-${scope_key}`}
      project_id={snapshot.project_id} member_id={snapshot.member_id} member_name={names.get(snapshot.member_id) ?? "You"}
      task={task.id} board_revision={snapshot.board_revision} connection_id={inspection?.connection_id}
      on_connection_lost={inspection?.on_connection_lost} />
    <DashboardTaskDispatch key={`dispatch-${scope_key}`}
      project_id={snapshot.project_id} member_id={snapshot.member_id} task={task.id} assignee={task.assignee}
      connection_id={inspection?.connection_id} board_revision={snapshot.board_revision}
      may_launch={is_assignee && !task.completed}
      prepared_revision={prepared?.owner === snapshot.member_id && !prepared.linked_job ? prepared.revision : undefined}
      worker_anchor={(id) => jobs.some((job) => job.id === id) ? workerAnchor(detail_id, id) : null}
      on_connection_lost={inspection?.on_connection_lost} />
    {prepared
      ? <PreparedWorktreeDetails prepared={prepared} owner_name={names.get(prepared.owner) ?? "Unknown teammate"}
          worker_anchor={linked_worker ? workerAnchor(detail_id, linked_worker.id) : null} />
      : !task.completed && jobs.length === 0 && <section aria-label="Prepared worktree">
          <h3>Prepared worktree</h3>
          <p className="dashboard-workspace__muted">No prepared worktree shared</p>
        </section>}
    <h3>Workers</h3>
    {jobs.length ? <div className="dashboard-workspace__job-list">
      {jobs.map((job) => {
        const review = reviews.get(job.id);
        const pins = candidates.get(job.id);
        const review_key = review && inspection ? reviewReadKey(review, inspection) : null;
        const review_open = review_key !== null && selection.review_key === review_key;
        return <WorkerJob key={job.id} job={job} review={review}
          owner_name={names.get(job.owner) ?? "Unknown teammate"} anchor={workerAnchor(detail_id, job.id)} snapshot_stale={snapshot_stale}
          inspection={job.owner === snapshot.member_id ? inspection : undefined}
          review_controls={review && <>
            <button className="secondary-button dashboard-review__toggle" type="button" disabled={review_key === null}
              aria-expanded={review_open} aria-controls={review_open ? review_panel_id : undefined}
              onClick={() => on_review(review_open ? null : review_key)}>
              {review_open ? "Close PR review" : "Open PR review"}
            </button>
            {review_open && inspection && <DashboardReviewPanel key={`${review_key}-${navigation?.activation ?? 0}`} id={review_panel_id}
              feedback_scope={{ project_id: snapshot.project_id, member_id: snapshot.member_id }} worker_provider={job.provider}
              initial_pin={navigation?.integration?.job === job.id ? navigation.integration : undefined}
              integration={pins ? {
                task: task.id, board_revision: snapshot.board_revision, pins,
                worker_owner: job.owner, worker_name: names.get(job.owner) ?? "Unknown teammate",
              } : undefined}
              connection_id={inspection.connection_id} review={review} on_connection_lost={inspection.on_connection_lost} />}
          </>} />;
      })}
    </div> : <p className="dashboard-workspace__muted">No workers dispatched</p>}
    <h3>Artifacts</h3>
    {artifacts.length ? <ul className="dashboard-workspace__artifacts">
      {artifacts.map((artifact) => <li key={artifact.id}>
        <strong>{artifact.title}</strong>
        <small>{names.get(artifact.author) ?? "Unknown teammate"}
          {artifact.latest_decision && ` · ${artifact.latest_decision.outcome === "accepted" ? "Accepted" : "Superseded"}`}
        </small>
      </li>)}
    </ul> : <p className="dashboard-workspace__muted">No shared artifacts</p>}
  </section>;
}

export function DashboardWorkspace({ on_sidebar_open }: { on_sidebar_open?: () => void }) {
  const [profile_dir, setProfileDir] = useState("");
  const [port, setPort] = useState(String(DEFAULT_PORT));
  const [view, setView] = useState<WorkspaceView>({ kind: "closed" });
  const [selection, setSelection] = useState<WorkspaceSelection>({ task_id: null, review_key: null });
  const active = useRef<AbortController | null>(null);
  const inspection_epoch = useRef(0);
  const heading = useRef<HTMLHeadingElement>(null);
  const heading_id = useId();
  const detail_id = useId();
  const port_value = Number(port);
  const valid = profile_dir.trim() !== "" && Number.isInteger(port_value) && port_value > 0 && port_value <= 65_535;

  useEffect(() => () => {
    inspection_epoch.current += 1;
    active.current?.abort();
    active.current = null;
  }, []);

  function leave(problem?: DashboardWorkspaceError) {
    inspection_epoch.current += 1;
    active.current?.abort();
    active.current = null;
    setView({ kind: "closed", problem });
    setSelection({ task_id: null, review_key: null });
    heading.current?.focus({ preventScroll: true });
  }

  async function connect(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    if (!valid || active.current) return;
    const operation = new AbortController();
    const { signal } = operation;
    const opening_epoch = ++inspection_epoch.current;
    active.current = operation;
    setView({ kind: "connecting" });
    try {
      const { connection_id, snapshot } = await openDashboardWorkspace({ profile_dir: profile_dir.trim(), port: port_value });
      if (signal.aborted) {
        releaseConnection(connection_id);
        return;
      }
      signal.addEventListener("abort", () => releaseConnection(connection_id), { once: true });
      heading.current?.focus({ preventScroll: true });
      setView({ kind: "connected", connection_id, snapshot, stale: false, inspection_epoch: opening_epoch });
      setSelection({ task_id: snapshot.tasks[0]?.id ?? null, review_key: null });
      await followWorkspace(connection_id, snapshot, signal, (next) => {
        const epoch = inspection_epoch.current;
        setView((current) => current.kind === "connected" && (next || current.stale)
          ? { ...current, snapshot: next ?? current.snapshot, stale: false, inspection_epoch: epoch } : current);
        if (next) setSelection((current) => next.tasks.some((task) => task.id === current.task_id)
          ? current : { task_id: next.tasks[0]?.id ?? null, review_key: null });
      }, () => {
        const epoch = ++inspection_epoch.current;
        setView((current) => current.kind === "connected" && !current.stale
          ? { ...current, stale: true, inspection_epoch: epoch } : current);
      }, leave);
    } catch (error) {
      if (!signal.aborted) leave(dashboardErrorCode(error, PROBLEMS));
    }
  }

  const snapshot = view.kind === "connected" ? view.snapshot : null;
  const member = snapshot?.members.find((teammate) => teammate.id === snapshot.member_id);
  const task = snapshot?.tasks.find((item) => item.id === selection.task_id) ?? snapshot?.tasks[0];
  const inspection: WorktreeInspectionScope | undefined = view.kind === "connected" && !view.stale ? {
    connection_id: view.connection_id,
    epoch: view.inspection_epoch,
    on_connection_lost(problem) {
      // An old inspection can settle before its card's unmount cleanup runs.
      if (inspection_epoch.current === view.inspection_epoch) leave(problem);
    },
  } : undefined;
  return <DashboardReviewFeedbackProvider><DashboardDispatchProvider><DashboardCoordinatorProvider
    connection_id={inspection?.connection_id} on_connection_lost={inspection?.on_connection_lost}>
    <main className="conversation dashboard-workspace" aria-labelledby={heading_id}>
    <header className="dashboard-workspace__bar" data-tauri-drag-region>
      {on_sidebar_open && <button type="button" aria-label="Open sessions" className="mobile-sidebar-button icon-button" onClick={on_sidebar_open}><PanelIcon /></button>}
      <h1 id={heading_id} ref={heading} tabIndex={-1}>Dashboard</h1>
      {member && <span className="dashboard-workspace__identity">Connected as {member.name}</span>}
      {view.kind !== "closed" && <button className="secondary-button dashboard-workspace__leave" type="button" onClick={() => leave()}>
        {view.kind === "connecting" ? "Cancel" : "Disconnect"}
      </button>}
    </header>
    <div className="dashboard-workspace__scroll">
      {view.kind === "connected" ? <div className="dashboard-workspace__content">
        {view.stale && <p className="dashboard-workspace__notice" role="status">Reconnecting · Showing the last project update</p>}
        <DashboardCoordinatorSetup key={`${view.snapshot.project_id}:${view.snapshot.member_id}`}
          connection_id={inspection?.connection_id} board_revision={view.snapshot.board_revision}
          member_name={member?.name ?? "You"} on_connection_lost={inspection?.on_connection_lost} />
        {view.snapshot.brief && <section className="dashboard-workspace__brief" aria-label="Project brief">
          <h2>Project brief</h2><p className="dashboard-workspace__text">{view.snapshot.brief}</p>
        </section>}
        <ProjectAttention snapshot={view.snapshot} stale={view.stale} on_open={(target, review) => setSelection((current) => ({
          task_id: target.task,
          attention: { ...target, activation: (current.attention?.activation ?? 0) + 1 },
          review_key: review && inspection ? reviewReadKey(review, inspection) : null,
        }))} />
        {task ? <div className="dashboard-workspace__layout">
          <nav aria-label="Dashboard tasks" className="dashboard-workspace__tasks">
            <h2>Tasks</h2>
            <ul>{view.snapshot.tasks.map((item) => <li key={item.id}>
              <button type="button" aria-pressed={task.id === item.id} aria-controls={detail_id}
                onClick={() => setSelection((current) => current.task_id === item.id ? current : { task_id: item.id, review_key: null })}>
                <strong>{item.id}</strong><small>{item.assignee}{item.completed ? " · Completed" : ""}</small>
              </button>
            </li>)}</ul>
          </nav>
          <TaskDetails key={task.id} task={task} snapshot={view.snapshot} detail_id={detail_id} snapshot_stale={view.stale}
            inspection={inspection} selection={selection} on_review={(review_key) => setSelection((current) => ({ ...current, review_key }))} />
        </div> : <p className="dashboard-workspace__muted" role="status">No tasks yet</p>}
      </div> : <div className="dashboard-workspace__content">
        <form className="dashboard-workspace__form" onSubmit={(event) => { void connect(event); }} aria-busy={view.kind === "connecting"}>
          <h2>Open a Dashboard project</h2>
          <label>Profile folder
            <input type="text" autoComplete="off" spellCheck={false} placeholder="~/path/to/profile" value={profile_dir}
              onChange={(event) => setProfileDir(event.target.value)} required disabled={view.kind === "connecting"} />
          </label>
          <p className="dashboard-workspace__muted">Use the folder supplied as <code>--profile</code> when you joined or set up the project.</p>
          <label>Local port
            <input type="number" inputMode="numeric" min={1} max={65_535} step={1} value={port}
              onChange={(event) => setPort(event.target.value)} required disabled={view.kind === "connecting"} />
          </label>
          {view.kind === "closed" && view.problem && <p className="dashboard-workspace__notice" role="alert">{PROBLEMS[view.problem]}</p>}
          {view.kind === "connecting" && <p className="dashboard-workspace__muted" role="status">Connecting to the project…</p>}
          <button className="secondary-button dashboard-workspace__connect" type="submit" disabled={!valid || view.kind === "connecting"}>Connect</button>
        </form>
      </div>}
    </div>
  </main></DashboardCoordinatorProvider></DashboardDispatchProvider></DashboardReviewFeedbackProvider>;
}
