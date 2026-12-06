import { useId, useLayoutEffect, useRef, useState } from "react";
import {
  confirmDashboardIntegrationCompletion, getDashboardIntegrationCompletionStatus, previewDashboardIntegrationCompletion,
} from "../lib/tauri";
import type {
  DashboardIntegrationCompletion, DashboardIntegrationError, DashboardIntegrationPin, DashboardIntegrationPreview,
  DashboardIntegrationSelection, DashboardWorkspaceReviewLink,
} from "../lib/types";
import { dashboardErrorCode } from "./DashboardWorktreeInspection";

const PROBLEMS = {
  invalid_profile: "Reconnect with the original teammate profile.",
  access_revoked: "This profile no longer has access to the Dashboard project.",
  unavailable: "The project is unavailable. Reconnect to check the task.",
  cursor_reset: "Refresh the Dashboard connection.",
  protocol_error: "Tokn could not verify the selected task and merge.",
  closed: "Reconnect to check the task.",
  busy: "Another verification is finishing. Try again.",
  review_unavailable: "The selected pull request is unavailable.",
  review_changed: "The linked pull request changed. Open the current task review.",
  forge_unavailable: "Could not verify the merge with the local GitHub CLI account.",
  cancelled: "Verification was interrupted.",
  integration_changed: "The board or selected merge changed. Open the current task review.",
  integration_not_assignee: "The current task assignee can record verified completion.",
  integration_unavailable: "The selected review is no longer available for completion.",
  integration_unconfirmed: "The completion response was interrupted. Check the saved result.",
  integration_wrong_parent: "The merge parent differs from the reviewed base. Open the review history to check its earlier revisions.",
} satisfies Record<DashboardIntegrationError, string>;

const WORKTREE_STATUS = {
  clean: "Clean", dirty: "Dirty", changed: "Changed", missing: "Missing", unavailable: "Unavailable",
} satisfies Record<NonNullable<DashboardIntegrationPreview["worktree"]["status"]>, string>;

type View = { kind: "idle" | "missing" | "complete" }
  | { kind: "busy"; operation: "preview" | "confirm" | "status" }
  | { kind: "preview"; value: DashboardIntegrationPreview }
  | { kind: "problem"; code: DashboardIntegrationError };

function sameLink(first: DashboardWorkspaceReviewLink, second: DashboardWorkspaceReviewLink): boolean {
  return first.repository === second.repository && first.number === second.number
    && first.base_branch === second.base_branch && first.head_branch === second.head_branch;
}

function sameIntegration(first: DashboardIntegrationPin, second: DashboardIntegrationPin): boolean {
  return first.job === second.job && first.epoch === second.epoch && first.base_sha === second.base_sha
    && first.head_sha === second.head_sha && first.merge_commit === second.merge_commit;
}

export function DashboardIntegrationCompletionControl({ connection_id, selection, member_id, worker_owner, worker_name, on_connection_lost }: {
  connection_id: string;
  selection: DashboardIntegrationSelection;
  member_id: string;
  worker_owner: string;
  worker_name: string;
  on_connection_lost: (code: "access_revoked" | "closed") => void;
}) {
  const heading_id = useId();
  const [view, setView] = useState<View>({ kind: "idle" });
  const mounted = useRef(false);
  const pending = useRef(false);
  useLayoutEffect(() => {
    mounted.current = true;
    return () => { mounted.current = false; };
  }, []);

  async function run(operation: "preview" | "confirm" | "status", work: () => Promise<View>) {
    if (pending.current || !mounted.current) return;
    pending.current = true;
    setView({ kind: "busy", operation });
    try {
      const result = await work();
      if (mounted.current) setView(result);
    } catch (error) {
      if (!mounted.current) return;
      const code = dashboardErrorCode(error, PROBLEMS);
      setView({ kind: "problem", code });
      if (code === "access_revoked" || code === "closed") on_connection_lost(code);
    } finally {
      pending.current = false;
    }
  }

  function verifyCompletion(completion: DashboardIntegrationCompletion): View {
    if (completion.task !== selection.task || completion.completed_by !== member_id
      || !sameIntegration(completion.integration, selection.pin) || !sameLink(completion.link, selection.link)) {
      throw new Error("protocol_error");
    }
    return { kind: "complete" };
  }

  function preview() {
    void run("preview", async () => {
      const value = await previewDashboardIntegrationCompletion(connection_id, selection);
      const requested = value.request.selection;
      if (!value.request.request_id || requested.task !== selection.task || requested.board_revision !== selection.board_revision
        || !sameIntegration(requested.pin, selection.pin) || !sameLink(requested.link, selection.link)
        || value.worktree.owner !== worker_owner) throw new Error("protocol_error");
      return { kind: "preview", value };
    });
  }

  function check() {
    void run("status", async () => {
      const result = await getDashboardIntegrationCompletionStatus(connection_id, selection);
      return result ? verifyCompletion(result) : { kind: "missing" };
    });
  }

  const pin = selection.pin;
  const worktree = view.kind === "preview" ? view.value.worktree : null;
  return <section aria-labelledby={heading_id} className="dashboard-review-actions">
    <h5 id={heading_id}>Verify task integration</h5>
    {view.kind !== "preview" && <p className="dashboard-workspace__muted">Merge commit <code>{pin.merge_commit}</code></p>}
    {view.kind === "busy" && <p role="status">
      {view.operation === "preview" ? "Verifying the merge and reviewed base…"
        : view.operation === "confirm" ? "Recording task completion…" : "Checking saved completion…"}
    </p>}
    {view.kind === "preview" && worktree && <section className="dashboard-review-actions__confirmation" aria-label="Confirm task integration">
      <h5>Complete {selection.task}</h5>
      <dl className="dashboard-workspace__facts">
        <div><dt>Pull request</dt><dd>{selection.link.repository}#{selection.link.number}</dd></div>
        <div><dt>Board revision</dt><dd>{selection.board_revision}</dd></div>
        <div><dt>Reviewed base</dt><dd>{selection.link.base_branch}<code>{pin.base_sha}</code></dd></div>
        <div><dt>Reviewed head</dt><dd>{selection.link.head_branch}<code>{pin.head_sha}</code></dd></div>
        <div><dt>Verified merge</dt><dd><code>{pin.merge_commit}</code></dd></div>
        <div><dt>Worker</dt><dd>{worker_name}<code>{pin.job}</code></dd></div>
        <div><dt>Worktree repository</dt><dd>{worktree.target.repository ?? "Local repository"}</dd></div>
        <div><dt>Worktree branch</dt><dd>{worktree.target.branch ?? "Detached HEAD"}</dd></div>
        <div><dt>Worktree base at launch</dt><dd>{worktree.target.base_ref}<code>{worktree.target.base_head}</code></dd></div>
        {worktree.preparation_revision !== null && <div><dt>Preparation revision</dt><dd>{worktree.preparation_revision}</dd></div>}
        {worktree.status && <div><dt>Last reported worktree</dt><dd>{WORKTREE_STATUS[worktree.status]}</dd></div>}
        {worktree.observed_head && <div><dt>Last reported checkout</dt><dd><code>{worktree.observed_head}</code></dd></div>}
      </dl>
      <div className="dashboard-review-actions__buttons">
        <button type="button" className="secondary-button" onClick={() => setView({ kind: "idle" })}>Cancel</button>
        <button type="button" className="secondary-button" onClick={() => {
          const request = view.value.request;
          void run("confirm", async () => verifyCompletion(await confirmDashboardIntegrationCompletion(connection_id, request)));
        }}>Confirm completion</button>
      </div>
    </section>}
    {view.kind === "complete" && <p role="status">Verified task completion recorded.</p>}
    {view.kind === "missing" && <p role="status">No saved completion matches this review.</p>}
    {view.kind === "problem" && <p role="alert" className="dashboard-workspace__notice">{PROBLEMS[view.code]}</p>}
    {(view.kind === "idle" || view.kind === "missing" || view.kind === "problem") && <div className="dashboard-review-actions__buttons">
      <button type="button" className="secondary-button" onClick={preview}>Verify merge</button>
      {view.kind !== "idle" && <button type="button" className="secondary-button" onClick={check}>Check completion</button>}
    </div>}
  </section>;
}

export function DashboardCompletedIntegration({ record, worker_anchor }: {
  record: DashboardIntegrationCompletion;
  worker_anchor?: string;
}) {
  const { integration, link } = record;
  return <section className="dashboard-workspace__preparation" aria-label="Verified integration">
    <h3>Verified integration</h3>
    <dl className="dashboard-workspace__facts">
      <div><dt>Completed by</dt><dd>{record.completed_by_name}</dd></div>
      <div><dt>Pull request</dt><dd>{link.repository}#{link.number}</dd></div>
      <div><dt>Reviewed base</dt><dd>{link.base_branch}<code>{integration.base_sha}</code></dd></div>
      <div><dt>Reviewed head</dt><dd>{link.head_branch}<code>{integration.head_sha}</code></dd></div>
      <div><dt>Verified merge</dt><dd><code>{integration.merge_commit}</code></dd></div>
      <div><dt>Worker and checkout</dt><dd>{worker_anchor ?
        <a className="dashboard-workspace__worker-link" href={`#${worker_anchor}`}><code>{integration.job}</code></a>
        : <code>{integration.job}</code>}</dd></div>
    </dl>
  </section>;
}
