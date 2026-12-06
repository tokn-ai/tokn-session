import { useId, useLayoutEffect, useRef, useState } from "react";
import { confirmDashboardReviewAction, getDashboardReviewActionStatus, previewDashboardReviewAction } from "../lib/tauri";
import type {
  DashboardReviewAction, DashboardReviewActionError, DashboardReviewActionPreview, DashboardReviewActionReceipt, DashboardReviewActionTarget,
  DashboardReviewPin, DashboardWorkspaceReviewStatus, DashboardWorkspaceReviewLink,
} from "../lib/types";
import { dashboardErrorCode } from "./DashboardWorktreeInspection";

const PROBLEMS = {
  access_revoked: "This profile no longer has access to the Dashboard project.",
  busy: "Another GitHub review action is finishing. Check its status shortly.",
  cancelled: "The review action was interrupted. Check its status before submitting again.",
  closed: "Reconnect to check the GitHub action.",
  cursor_reset: "Reconnect and open the pinned review again.",
  forge_unavailable: "Could not reach GitHub with the local GitHub CLI account.",
  invalid_profile: "Reconnect with the original Dashboard teammate profile.",
  invalid_state_dir: "Tokn could not open the local Dashboard state folder.",
  protocol_error: "Tokn could not verify this GitHub action.",
  review_action_account_changed: "The local GitHub account changed. Use the original account to check the saved action.",
  review_action_unavailable: "The selected GitHub action is unavailable for this review.",
  review_action_unconfirmed: "GitHub has not confirmed the result. Check the original action before trying again.",
  review_changed: "The pull request revision changed. Open the current review to take a new action.",
  review_unavailable: "This pull request or revision is unavailable.",
  unavailable: "Could not reach the project or GitHub. Check the saved action after reconnecting.",
} satisfies Record<DashboardReviewActionError, string>;

const LABELS = {
  approve: { pending: "Approval", preview: "Approve revision", confirm: "Confirm approval" },
  squash_merge: { pending: "Squash merge", preview: "Squash merge", confirm: "Confirm squash merge" },
} satisfies Record<DashboardReviewAction, { pending: string; preview: string; confirm: string }>;

const RESULTS = {
  unknown: "The GitHub result is unconfirmed.",
  not_sent: "GitHub did not accept this action.",
  approved: "Approval confirmed on GitHub.",
  merged: "Squash merge confirmed on GitHub.",
  pending: "Waiting for GitHub to confirm the action.",
  queued: "GitHub queued the squash merge.",
  wrong_parent: "GitHub merged onto a different base commit. Inspect the merge before closing the task.",
} satisfies Record<DashboardReviewActionReceipt["status"], string>;

const CI_LABELS = {
  pending: "Pending", failing: "Failing", passing: "Passing", none: "No checks reported", unknown: "Unknown",
} satisfies Record<DashboardWorkspaceReviewStatus["ci"], string>;

type OriginalAction = { action: DashboardReviewAction; request_id?: string };
type Result = { kind: "preview"; preview: DashboardReviewActionPreview }
  | { kind: "receipt"; receipt: DashboardReviewActionReceipt }
  | ({ kind: "missing" } & OriginalAction);
type View = { kind: "idle" } | Result
  | ({ kind: "busy"; operation: "preview" | "confirm" | "status" } & OriginalAction)
  | ({ kind: "problem"; code: DashboardReviewActionError } & OriginalAction);

function matchesTarget(got: DashboardReviewActionTarget, expected: DashboardReviewActionTarget): boolean {
  return got.job === expected.job && got.action === expected.action
    && got.pin.epoch === expected.pin.epoch && got.pin.base_sha === expected.pin.base_sha && got.pin.head_sha === expected.pin.head_sha
    && got.link.repository === expected.link.repository && got.link.number === expected.link.number
    && got.link.base_branch === expected.link.base_branch && got.link.head_branch === expected.link.head_branch;
}

function verifyReceipt(receipt: DashboardReviewActionReceipt, target: DashboardReviewActionTarget, request_id?: string): Result {
  if (!matchesTarget(receipt, target) || !receipt.request_id || (request_id && receipt.request_id !== request_id)
    || !Object.prototype.hasOwnProperty.call(RESULTS, receipt.status)) throw new Error("protocol_error");
  if (receipt.status === "approved" && (target.action !== "approve" || !receipt.review_id)
    || receipt.status === "merged" && (target.action !== "squash_merge" || !receipt.merge_commit
      || receipt.merge_parent !== target.pin.base_sha)
    || receipt.status === "wrong_parent" && target.action !== "squash_merge") throw new Error("protocol_error");
  return { kind: "receipt", receipt };
}

function originalAction(view: View): OriginalAction | null {
  if (view.kind === "idle" || view.kind === "preview") return null;
  if (view.kind === "receipt") return { action: view.receipt.action, request_id: view.receipt.request_id };
  return view;
}

export function DashboardReviewActions({ connection_id, job, pin, link, ci, may_approve, may_merge, on_connection_lost }: {
  connection_id: string;
  job: string;
  pin: DashboardReviewPin;
  link: DashboardWorkspaceReviewLink;
  ci: DashboardWorkspaceReviewStatus["ci"];
  may_approve: boolean;
  may_merge: boolean;
  on_connection_lost: (code: "access_revoked" | "closed") => void;
}) {
  const heading_id = useId();
  const [view, setView] = useState<View>({ kind: "idle" });
  const [lookup, setLookup] = useState<DashboardReviewAction>("approve");
  const active = useRef(false);
  const busy = useRef(false);
  useLayoutEffect(() => {
    active.current = true;
    return () => { active.current = false; };
  }, []);

  function target(action: DashboardReviewAction): DashboardReviewActionTarget {
    return { job, pin, link, action };
  }

  function mayConfirm(action: DashboardReviewAction): boolean {
    return action === "approve" ? may_approve : may_merge;
  }

  async function run(operation: "preview" | "confirm" | "status", original: OriginalAction,
    resolve: () => Promise<Result | null>) {
    if (!active.current || busy.current) return;
    busy.current = true;
    setView({ ...original, kind: "busy", operation });
    try {
      const result = await resolve();
      if (result && active.current) setView(result);
    } catch (error) {
      if (!active.current) return;
      const code = dashboardErrorCode(error, PROBLEMS);
      setView({ ...original, kind: "problem", code });
      if (code === "access_revoked" || code === "closed") on_connection_lost(code);
    } finally {
      busy.current = false;
    }
  }

  function begin(action: DashboardReviewAction) {
    if (!mayConfirm(action)) return;
    const exact = target(action);
    void run("preview", { action }, async () => {
      // The original profile can discover an admitted action after closing the panel.
      const saved = await getDashboardReviewActionStatus(connection_id, exact);
      if (!active.current) return null;
      if (saved) {
        const result = verifyReceipt(saved, exact);
        if (saved.status !== "not_sent") return result;
      }
      const preview = await previewDashboardReviewAction(connection_id, exact);
      if (!matchesTarget(preview, exact) || !preview.request_id || !preview.github_account.trim()) throw new Error("protocol_error");
      return { kind: "preview", preview };
    });
  }

  function check(original: OriginalAction) {
    const { action, request_id } = original;
    const exact = target(action);
    void run("status", original, async () => {
      const receipt = await getDashboardReviewActionStatus(connection_id, { ...exact, request_id });
      return receipt ? verifyReceipt(receipt, exact, request_id) : { kind: "missing", action, request_id };
    });
  }

  function confirm(preview: DashboardReviewActionPreview) {
    if (!mayConfirm(preview.action) || !matchesTarget(preview, target(preview.action))) return;
    const request = { ...target(preview.action), request_id: preview.request_id };
    void run("confirm", { action: request.action, request_id: request.request_id }, async () => {
      const receipt = await confirmDashboardReviewAction(connection_id, request);
      return verifyReceipt(receipt, request, request.request_id);
    });
  }

  const in_progress = view.kind === "busy";
  const original = originalAction(view);
  return <section aria-labelledby={heading_id} className="dashboard-review-actions">
    <h5 id={heading_id}>GitHub review actions</h5>
    {(may_approve || may_merge) && <div className="dashboard-review-actions__buttons">
      {may_approve && <button type="button" className="secondary-button" disabled={in_progress}
        onClick={() => begin("approve")}>{LABELS.approve.preview}</button>}
      {may_merge && <button type="button" className="secondary-button" disabled={in_progress}
        onClick={() => begin("squash_merge")}>{LABELS.squash_merge.preview}</button>}
    </div>}
    {view.kind === "busy" && <p className="dashboard-workspace__muted" role="status">
      {view.operation === "preview" ? "Checking the selected review…"
        : view.operation === "confirm" ? "Waiting for GitHub…" : "Checking the saved GitHub action…"}
    </p>}
    {view.kind === "preview" && <section className="dashboard-review-actions__confirmation" aria-label="Confirm GitHub action">
      <h5>{LABELS[view.preview.action].pending} for {link.repository} #{link.number}</h5>
      <dl className="dashboard-workspace__facts">
        <div><dt>GitHub account</dt><dd>{view.preview.github_account}</dd></div>
        <div><dt>Base · {link.base_branch}</dt><dd><code>{pin.base_sha}</code></dd></div>
        <div><dt>Head · {link.head_branch}</dt><dd><code>{pin.head_sha}</code></dd></div>
        <div><dt>Last reported CI</dt><dd>{CI_LABELS[ci]}</dd></div>
      </dl>
      {view.preview.action === "squash_merge" && <p className="dashboard-workspace__muted">
        GitHub applies repository rules and required checks when you confirm.
      </p>}
      {!mayConfirm(view.preview.action) && <p role="status">The selected pull request is no longer ready for this action.</p>}
      <div className="dashboard-review-actions__buttons">
        <button type="button" className="secondary-button" onClick={() => setView({ kind: "idle" })}>Cancel</button>
        <button type="button" className="secondary-button" disabled={!mayConfirm(view.preview.action)}
          onClick={() => confirm(view.preview)}>{LABELS[view.preview.action].confirm}</button>
      </div>
    </section>}
    {view.kind === "receipt" && <section className="dashboard-review-actions__confirmation" aria-label="GitHub action result">
      <p role="status">{RESULTS[view.receipt.status]}</p>
      {view.receipt.merge_commit && <dl className="dashboard-workspace__facts">
        <div><dt>Merge commit</dt><dd><code>{view.receipt.merge_commit}</code></dd></div>
        {view.receipt.merge_parent && <div><dt>Merge parent</dt><dd><code>{view.receipt.merge_parent}</code></dd></div>}
      </dl>}
      {view.receipt.shared_review_published && <p className="dashboard-workspace__muted">Shared review updated.</p>}
    </section>}
    {view.kind === "missing" && <p role="status">No saved {LABELS[view.action].pending.toLowerCase()} was found for this revision.</p>}
    {view.kind === "problem" && <p className="dashboard-workspace__notice" role="alert">{PROBLEMS[view.code]}</p>}
    {original?.request_id && !in_progress && <button className="secondary-button" type="button"
      onClick={() => check(original)}>Check action status</button>}
    <details>
      <summary>Saved GitHub actions</summary>
      <div className="dashboard-review-actions__buttons">
        <label>Action
          <select value={lookup} disabled={in_progress} onChange={(event) => {
            setLookup(event.target.value === "squash_merge" ? "squash_merge" : "approve");
          }}>
            <option value="approve">Approval</option>
            <option value="squash_merge">Squash merge</option>
          </select>
        </label>
        <button className="secondary-button" type="button" disabled={in_progress}
          onClick={() => check({ action: lookup })}>Check saved result</button>
      </div>
    </details>
  </section>;
}
