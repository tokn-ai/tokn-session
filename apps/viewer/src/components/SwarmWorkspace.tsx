import { useEffect, useId, useRef, useState, type FormEvent, type ReactNode } from "react";
import { formatTimestamp, providerLabel } from "../lib/state";
import { closeSwarmWorkspace, openSwarmWorkspace, watchSwarmWorkspace } from "../lib/tauri";
import {
  PROVIDERS, type SwarmWorkspaceCiFailure, type SwarmWorkspaceError, type SwarmWorkspaceJob,
  type SwarmWorkspacePreparedWorktree, type SwarmWorkspaceReview, type SwarmWorkspaceSnapshot, type SwarmWorkspaceTask,
} from "../lib/types";
import { PanelIcon } from "./Icons";
import { SwarmReviewPanel } from "./SwarmReviewPanel";
import { SwarmWorktreeInspection, swarmErrorCode } from "./SwarmWorktreeInspection";
import "./SwarmWorkspace.css";

const DEFAULT_PORT = 7668;
const RETRY_DELAY_MS = 750;

const PROBLEMS = {
  invalid_profile: "Choose a valid Swarm teammate profile folder.",
  access_revoked: "This profile no longer has access to the Swarm project.",
  unavailable: "The Swarm project host is unavailable. Check the host and port, then reconnect.",
  cursor_reset: "The Swarm project activity needs to be refreshed. Reconnect to continue.",
  protocol_error: "Tokn could not verify the Swarm connection. Check the project host and profile.",
  closed: "The Swarm connection closed. Reconnect to continue.",
  busy: "Tokn is finishing a Swarm request. Try again.",
} satisfies Record<SwarmWorkspaceError, string>;

type WorkspaceView = { kind: "closed"; problem?: SwarmWorkspaceError }
  | { kind: "connecting" }
  | { kind: "connected"; connection_id: string; snapshot: SwarmWorkspaceSnapshot; stale: boolean; inspection_epoch: number };

type WorktreeInspectionScope = {
  connection_id: string;
  epoch: number;
  on_connection_lost: (problem: "access_revoked" | "closed") => void;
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
} satisfies Record<SwarmWorkspaceCiFailure["conclusion"], string>;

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

async function followWorkspace(connection_id: string, initial: SwarmWorkspaceSnapshot, signal: AbortSignal,
  on_update: (snapshot: SwarmWorkspaceSnapshot | null) => void, on_stale: () => void,
  on_lost: (problem: SwarmWorkspaceError) => void): Promise<void> {
  let after = initial.revision;
  while (!signal.aborted) {
    let snapshot: SwarmWorkspaceSnapshot | null;
    try {
      snapshot = await watchSwarmWorkspace({ connection_id, after });
    } catch (error) {
      if (signal.aborted) return;
      const problem = swarmErrorCode(error, PROBLEMS);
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
  void closeSwarmWorkspace(connection_id).catch(() => undefined);
}

function ReportTime({ seconds }: { seconds: number }) {
  const date = new Date(seconds * 1000);
  if (!Number.isFinite(date.getTime())) return <>Timestamp unavailable</>;
  const timestamp = date.toISOString();
  return <time dateTime={timestamp} title={timestamp}>{formatTimestamp(timestamp)}</time>;
}

function PreparedWorktreeDetails({ prepared, owner_name, worker_anchor }: {
  prepared: SwarmWorkspacePreparedWorktree;
  owner_name: string;
  worker_anchor: string | null;
}) {
  const { target } = prepared;
  return <section className="swarm-workspace__preparation" aria-label="Prepared worktree">
    <h3>Prepared worktree</h3>
    <dl className="swarm-workspace__facts">
      <div><dt>Prepared by</dt><dd>{owner_name}</dd></div>
      <div><dt>Clean when verified</dt><dd><ReportTime seconds={prepared.verified_at} /></dd></div>
      <div><dt>Repository</dt><dd>{target.repository ?? "Local repository"}</dd></div>
      <div><dt>Branch</dt><dd>{target.branch ?? "Detached HEAD"}</dd></div>
      <div><dt>Base</dt><dd>{target.base_ref}<code>{target.base_head}</code></dd></div>
      <div><dt>Preparation revision</dt><dd>{prepared.revision}</dd></div>
      {prepared.linked_job && <div><dt>Linked worker</dt><dd>
        {worker_anchor
          ? <a className="swarm-workspace__worker-link" href={`#${worker_anchor}`}><code>{prepared.linked_job}</code></a>
          : <code>{prepared.linked_job}</code>}
      </dd></div>}
    </dl>
  </section>;
}

function ReviewDetails({ review, checkout_head, report_is_historical, controls }: {
  review: SwarmWorkspaceReview;
  checkout_head: string | null;
  report_is_historical: boolean;
  controls?: ReactNode;
}) {
  const { link, evidence } = review;
  const failures = evidence?.failure_diagnostics;
  const state = !evidence ? "Linked" : evidence.merged ? "Merged" : !evidence.open ? "Closed" : evidence.draft ? "Draft" : "Open";
  return <section className="swarm-workspace__review" aria-label="Pull request">
    <h5>{link.repository}#{link.number}</h5>
    <dl className="swarm-workspace__facts">
      <div><dt>Pull request</dt><dd>{state}</dd></div>
      <div><dt>CI</dt><dd>
        <span className="swarm-workspace__status" data-tone={evidence?.ci}>{evidence ? CI_STATUS[evidence.ci] : "Awaiting review"}</span>
        {evidence && checkout_head && checkout_head !== evidence.head_sha && <span className="swarm-workspace__muted">
          {report_is_historical ? "Review differs from the last reported checkout" : "Review covers a different commit"}
        </span>}
      </dd></div>
      <div><dt>Review base</dt><dd>{link.base_branch}{evidence && <code>{evidence.base_sha}</code>}</dd></div>
      <div><dt>Review head</dt><dd>{link.head_branch}{evidence && <code>{evidence.head_sha}</code>}</dd></div>
      {failures && <div className="swarm-workspace__ci-failures">
        <dt>Failed checks</dt>
        <dd>
          {failures.checks.length > 0 && <ul aria-label="Failed checks">
            {failures.checks.map((check) => <li key={JSON.stringify([check.source, check.label, check.conclusion])}>
              <span>{check.label}</span>{" "}
              <span className="swarm-workspace__muted">{CI_FAILURE_STATUS[check.conclusion]}</span>
            </li>)}
          </ul>}
          {failures.omitted_count > 0 && <span className="swarm-workspace__muted">
            {failures.omitted_count} additional failing {failures.omitted_count === 1 ? "check" : "checks"}
          </span>}
        </dd>
      </div>}
      {evidence?.merge_commit && <div><dt>Merge commit</dt><dd><code>{evidence.merge_commit}</code></dd></div>}
      {review.pending_feedback > 0 && <div><dt>Pending feedback</dt><dd>{review.pending_feedback}</dd></div>}
    </dl>
    {controls}
  </section>;
}

function WorkerJob({ job, review, owner_name, anchor, snapshot_stale, inspection, review_controls }: {
  job: SwarmWorkspaceJob;
  review?: SwarmWorkspaceReview;
  owner_name: string;
  anchor: string;
  snapshot_stale: boolean;
  inspection?: WorktreeInspectionScope;
  review_controls?: ReactNode;
}) {
  const { observation, target } = job;
  const checkout_head = observation?.head ?? null;
  const report_is_historical = job.report_stale || snapshot_stale;
  const known_provider = PROVIDERS.find((candidate) => candidate === job.provider);
  const provider = known_provider ? providerLabel(known_provider) : job.provider;
  const worktree = observation ? WORKTREE_STATUS[observation.worktree] : target.dirty ? "Dirty at admission" : "Awaiting observation";
  const status = observation ? WORKER_STATUS[observation.status] : "Awaiting observation";
  const observed_checkout_label = report_is_historical ? "Last reported checkout commit" : "Checkout commit";
  return <article className="swarm-workspace__job" id={anchor} tabIndex={-1}>
    <header>
      <h4>{provider} · {owner_name}</h4>
      <div className="swarm-workspace__worker-status">
        {job.report_stale && <span className="swarm-workspace__status" data-tone="stale">Worker report stale</span>}
        <span className="swarm-workspace__status" data-tone={report_is_historical ? undefined : observation?.status}>
          {report_is_historical && observation ? `Last reported ${status.toLowerCase()}` : status}
        </span>
        {observation?.needs_input && <span className="swarm-workspace__status" data-tone={report_is_historical ? undefined : "needs_input"}>
          {report_is_historical ? "Input was requested" : "Needs input"}
        </span>}
      </div>
    </header>
    <dl className="swarm-workspace__facts">
      <div><dt>Repository</dt><dd>{target.repository ?? "Local repository"}</dd></div>
      <div><dt>{report_is_historical && observation ? "Last reported worktree" : "Worktree"}</dt><dd>{worktree}</dd></div>
      <div><dt>Admitted branch</dt><dd>{target.branch ?? "Detached HEAD"}</dd></div>
      <div><dt>{checkout_head ? observed_checkout_label : "Admitted commit"}</dt><dd><code>{checkout_head ?? target.head}</code></dd></div>
      <div><dt>Admitted base</dt><dd>{target.base_ref}<code>{target.base_head}</code></dd></div>
      {job.observed_at !== null && <div><dt>Last report</dt><dd><ReportTime seconds={job.observed_at} /></dd></div>}
      <div><dt>Worker ID</dt><dd><code>{job.id}</code></dd></div>
      {job.preparation_revision !== null && <div><dt>Preparation revision</dt><dd>{job.preparation_revision}</dd></div>}
    </dl>
    {inspection && <SwarmWorktreeInspection key={`${inspection.connection_id}-${inspection.epoch}-${job.task}-${job.id}`}
      connection_id={inspection.connection_id} job={job.id} task={job.task} on_connection_lost={inspection.on_connection_lost} />}
    {review && <ReviewDetails review={review} checkout_head={checkout_head} report_is_historical={report_is_historical}
      controls={review_controls} />}
  </article>;
}

function reviewReadKey(review: SwarmWorkspaceReview, scope: WorktreeInspectionScope): string {
  const { repository, number, base_branch, head_branch } = review.link;
  return JSON.stringify([scope.connection_id, scope.epoch, review.job, repository, number, base_branch, head_branch,
    review.epoch, review.evidence?.base_sha, review.evidence?.head_sha]);
}

function TaskDetails({ task, snapshot, detail_id, snapshot_stale, inspection }: {
  task: SwarmWorkspaceTask;
  snapshot: SwarmWorkspaceSnapshot;
  detail_id: string;
  snapshot_stale: boolean;
  inspection?: WorktreeInspectionScope;
}) {
  const [selected_review, setSelectedReview] = useState<string | null>(null);
  const review_panel_id = useId();
  const jobs = snapshot.jobs.filter((job) => job.task === task.id);
  const prepared = snapshot.prepared_worktrees.find((candidate) => candidate.task === task.id);
  const reviews = new Map(snapshot.reviews.map((review) => [review.job, review]));
  const artifacts = snapshot.artifacts.filter((artifact) => artifact.task === task.id);
  const names = new Map(snapshot.members.map((member) => [member.id, member.name]));
  const workerAnchor = (job_id: string) => `${detail_id}-worker-${job_id}`;
  const linked_worker = jobs.find((job) => job.id === prepared?.linked_job && job.preparation_revision === prepared.revision);
  return <section className="swarm-workspace__task" id={detail_id} aria-labelledby={`${detail_id}-title`}>
    <div className="swarm-workspace__task-head">
      <h2 id={`${detail_id}-title`}>{task.id}</h2>
      <p>Assigned to {task.assignee} · {task.completed ? "Completed" : "Open"}</p>
    </div>
    <p className="swarm-workspace__text">{task.prompt}</p>
    {prepared
      ? <PreparedWorktreeDetails prepared={prepared} owner_name={names.get(prepared.owner) ?? "Unknown teammate"}
          worker_anchor={linked_worker ? workerAnchor(linked_worker.id) : null} />
      : !task.completed && jobs.length === 0 && <section aria-label="Prepared worktree">
          <h3>Prepared worktree</h3>
          <p className="swarm-workspace__muted">No prepared worktree shared</p>
        </section>}
    <h3>Workers</h3>
    {jobs.length ? <div className="swarm-workspace__job-list">
      {jobs.map((job) => {
        const review = reviews.get(job.id);
        const review_key = review && inspection ? reviewReadKey(review, inspection) : null;
        const review_open = review_key !== null && selected_review === review_key;
        return <WorkerJob key={job.id} job={job} review={review}
          owner_name={names.get(job.owner) ?? "Unknown teammate"} anchor={workerAnchor(job.id)} snapshot_stale={snapshot_stale}
          inspection={job.owner === snapshot.member_id ? inspection : undefined}
          review_controls={review && <>
            <button className="secondary-button swarm-review__toggle" type="button" disabled={review_key === null}
              aria-expanded={review_open} aria-controls={review_open ? review_panel_id : undefined}
              onClick={() => setSelectedReview(review_open ? null : review_key)}>
              {review_open ? "Close PR review" : "Open PR review"}
            </button>
            {review_open && inspection && <SwarmReviewPanel key={review_key} id={review_panel_id}
              connection_id={inspection.connection_id} review={review} on_connection_lost={inspection.on_connection_lost} />}
          </>} />;
      })}
    </div> : <p className="swarm-workspace__muted">No workers dispatched</p>}
    <h3>Artifacts</h3>
    {artifacts.length ? <ul className="swarm-workspace__artifacts">
      {artifacts.map((artifact) => <li key={artifact.id}>
        <strong>{artifact.title}</strong>
        <small>{names.get(artifact.author) ?? "Unknown teammate"}
          {artifact.latest_decision && ` · ${artifact.latest_decision.outcome === "accepted" ? "Accepted" : "Superseded"}`}
        </small>
      </li>)}
    </ul> : <p className="swarm-workspace__muted">No shared artifacts</p>}
  </section>;
}

export function SwarmWorkspace({ on_sidebar_open }: { on_sidebar_open?: () => void }) {
  const [profile_dir, setProfileDir] = useState("");
  const [port, setPort] = useState(String(DEFAULT_PORT));
  const [view, setView] = useState<WorkspaceView>({ kind: "closed" });
  const [selected_task_id, setSelectedTaskId] = useState<string | null>(null);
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

  function leave(problem?: SwarmWorkspaceError) {
    inspection_epoch.current += 1;
    active.current?.abort();
    active.current = null;
    setView({ kind: "closed", problem });
    setSelectedTaskId(null);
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
      const { connection_id, snapshot } = await openSwarmWorkspace({ profile_dir: profile_dir.trim(), port: port_value });
      if (signal.aborted) {
        releaseConnection(connection_id);
        return;
      }
      signal.addEventListener("abort", () => releaseConnection(connection_id), { once: true });
      heading.current?.focus({ preventScroll: true });
      setView({ kind: "connected", connection_id, snapshot, stale: false, inspection_epoch: opening_epoch });
      setSelectedTaskId(snapshot.tasks[0]?.id ?? null);
      await followWorkspace(connection_id, snapshot, signal, (next) => {
        const epoch = inspection_epoch.current;
        setView((current) => current.kind === "connected" && (next || current.stale)
          ? { ...current, snapshot: next ?? current.snapshot, stale: false, inspection_epoch: epoch } : current);
        if (next) setSelectedTaskId((current) => next.tasks.some((task) => task.id === current)
          ? current : next.tasks[0]?.id ?? null);
      }, () => {
        const epoch = ++inspection_epoch.current;
        setView((current) => current.kind === "connected" && !current.stale
          ? { ...current, stale: true, inspection_epoch: epoch } : current);
      }, leave);
    } catch (error) {
      if (!signal.aborted) leave(swarmErrorCode(error, PROBLEMS));
    }
  }

  const snapshot = view.kind === "connected" ? view.snapshot : null;
  const member = snapshot?.members.find((teammate) => teammate.id === snapshot.member_id);
  const task = snapshot?.tasks.find((item) => item.id === selected_task_id) ?? snapshot?.tasks[0];
  const inspection: WorktreeInspectionScope | undefined = view.kind === "connected" && !view.stale ? {
    connection_id: view.connection_id,
    epoch: view.inspection_epoch,
    on_connection_lost(problem) {
      // An old inspection can settle before its card's unmount cleanup runs.
      if (inspection_epoch.current === view.inspection_epoch) leave(problem);
    },
  } : undefined;
  return <main className="conversation swarm-workspace" aria-labelledby={heading_id}>
    <header className="swarm-workspace__bar" data-tauri-drag-region>
      {on_sidebar_open && <button type="button" aria-label="Open sessions" className="mobile-sidebar-button icon-button" onClick={on_sidebar_open}><PanelIcon /></button>}
      <h1 id={heading_id} ref={heading} tabIndex={-1}>Swarm</h1>
      {member && <span className="swarm-workspace__identity">Connected as {member.name}</span>}
      {view.kind !== "closed" && <button className="secondary-button swarm-workspace__leave" type="button" onClick={() => leave()}>
        {view.kind === "connecting" ? "Cancel" : "Disconnect"}
      </button>}
    </header>
    <div className="swarm-workspace__scroll">
      {view.kind === "connected" ? <div className="swarm-workspace__content">
        {view.stale && <p className="swarm-workspace__notice" role="status">Reconnecting · Showing the last project update</p>}
        {view.snapshot.brief && <section className="swarm-workspace__brief" aria-label="Project brief">
          <h2>Project brief</h2><p className="swarm-workspace__text">{view.snapshot.brief}</p>
        </section>}
        {task ? <div className="swarm-workspace__layout">
          <nav aria-label="Swarm tasks" className="swarm-workspace__tasks">
            <h2>Tasks</h2>
            <ul>{view.snapshot.tasks.map((item) => <li key={item.id}>
              <button type="button" aria-pressed={task.id === item.id} aria-controls={detail_id} onClick={() => setSelectedTaskId(item.id)}>
                <strong>{item.id}</strong><small>{item.assignee}{item.completed ? " · Completed" : ""}</small>
              </button>
            </li>)}</ul>
          </nav>
          <TaskDetails key={task.id} task={task} snapshot={view.snapshot} detail_id={detail_id} snapshot_stale={view.stale}
            inspection={inspection} />
        </div> : <p className="swarm-workspace__muted" role="status">No tasks yet</p>}
      </div> : <div className="swarm-workspace__content">
        <form className="swarm-workspace__form" onSubmit={(event) => { void connect(event); }} aria-busy={view.kind === "connecting"}>
          <h2>Open a Swarm project</h2>
          <label>Profile folder
            <input type="text" autoComplete="off" spellCheck={false} placeholder="~/path/to/profile" value={profile_dir}
              onChange={(event) => setProfileDir(event.target.value)} required disabled={view.kind === "connecting"} />
          </label>
          <p className="swarm-workspace__muted">Use the folder supplied as <code>--profile</code> when you joined or set up the project.</p>
          <label>Local port
            <input type="number" inputMode="numeric" min={1} max={65_535} step={1} value={port}
              onChange={(event) => setPort(event.target.value)} required disabled={view.kind === "connecting"} />
          </label>
          {view.kind === "closed" && view.problem && <p className="swarm-workspace__notice" role="alert">{PROBLEMS[view.problem]}</p>}
          {view.kind === "connecting" && <p className="swarm-workspace__muted" role="status">Connecting to the project…</p>}
          <button className="secondary-button swarm-workspace__connect" type="submit" disabled={!valid || view.kind === "connecting"}>Connect</button>
        </form>
      </div>}
    </div>
  </main>;
}
