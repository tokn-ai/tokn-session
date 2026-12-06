import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import {
  cancelDashboardReviewRead, closeDashboardWorkspace, confirmDashboardIntegrationCompletion, getDashboardIntegrationCompletionStatus,
  getDashboardReviewFeedbackStatus, inspectDashboardReview, inspectDashboardWorktree, openDashboardWorkspace, previewDashboardIntegrationCompletion,
  readDashboardPrivateCoordinator, readDashboardReviewHistory, sendDashboardReviewFeedback, watchDashboardWorkspace,
} from "../lib/tauri";
import type {
  DashboardIntegrationCompletion, DashboardIntegrationPreview, DashboardIntegrationSelection,
  DashboardLocalWorktree, DashboardReviewDocument, DashboardReviewHistory, DashboardWorkspaceSnapshot,
} from "../lib/types";
import { DashboardWorkspace } from "./DashboardWorkspace";

vi.mock("../lib/tauri", () => ({
  cancelDashboardReviewRead: vi.fn(),
  closeDashboardWorkspace: vi.fn(),
  confirmDashboardCoordinatorStart: vi.fn(),
  confirmDashboardIntegrationCompletion: vi.fn(),
  getDashboardCoordinatorStartStatus: vi.fn(),
  getDashboardReviewFeedbackStatus: vi.fn(),
  getDashboardIntegrationCompletionStatus: vi.fn(),
  inspectDashboardReview: vi.fn(),
  inspectDashboardWorktree: vi.fn(),
  openDashboardWorkspace: vi.fn(),
  previewDashboardCoordinatorStart: vi.fn(),
  previewDashboardIntegrationCompletion: vi.fn(),
  readDashboardPrivateCoordinator: vi.fn(),
  readDashboardReviewHistory: vi.fn(),
  sendDashboardReviewFeedback: vi.fn(),
  watchDashboardWorkspace: vi.fn(),
}));

const base_sha = "a".repeat(40);
const review_head = "b".repeat(40);
const checkout_head = "c".repeat(40);
const reported_at = 1_782_819_600;
const open = vi.mocked(openDashboardWorkspace);
const watch = vi.mocked(watchDashboardWorkspace);
const close = vi.mocked(closeDashboardWorkspace);
const inspect = vi.mocked(inspectDashboardWorktree);
const review_history = vi.mocked(readDashboardReviewHistory);
const review_document = vi.mocked(inspectDashboardReview);
const cancel_review = vi.mocked(cancelDashboardReviewRead);

const local_worktree: DashboardLocalWorktree = {
  job: "parallel", task: "publish-export", checkout_path: "/fixture/local/parallel-worktree", status: "safe_to_clean_up",
  checkout_branch: "worker/parallel", checkout_head: review_head,
  cleanup_reason: "The linked checkout is clean and its work is on the base", safe_to_clean_up: true,
};

function snapshot(overrides: Partial<DashboardWorkspaceSnapshot> = {}): DashboardWorkspaceSnapshot {
  const worker_target = {
    repository: "fixture-team/swarm", branch: "worker/export", head: review_head,
    base_ref: "refs/heads/dev", base_head: base_sha, dirty: false,
  };
  return {
    project_id: "project", member_id: "reviewer", revision: 5, board_revision: 4, brief: "Prepare the export release.",
    members: [{ id: "writer", name: "sam", owner: true }, { id: "reviewer", name: "river", owner: false }],
    tasks: [
      { id: "publish-export", assignee: "river", prompt: "Publish and review the export.", completed: false },
      { id: "audit-export", assignee: "sam", prompt: "Check older exports.", completed: true },
    ],
    prepared_worktrees: [],
    jobs: [
      { id: "worker", task: "publish-export", owner: "writer", provider: "opencode", target: worker_target,
        observed_at: reported_at, report_stale: false, preparation_revision: null,
        observation: { status: "running", worktree: "changed", needs_input: true, has_session: true, head: checkout_head } },
      { id: "parallel", task: "publish-export", owner: "reviewer", provider: "grok", target: { ...worker_target, branch: "worker/parallel" },
        observed_at: reported_at, report_stale: false, preparation_revision: null,
        observation: { status: "idle", worktree: "clean", needs_input: false, has_session: true, head: review_head } },
      { id: "audit", task: "audit-export", owner: "writer", provider: "pi", target: { ...worker_target, branch: "worker/audit" },
        observed_at: null, report_stale: false, preparation_revision: null, observation: null },
    ],
    reviews: [{
      job: "worker", link: { repository: "fixture-team/swarm", number: 7, base_branch: "dev", head_branch: "worker/export" },
      epoch: 1, pending_feedback: 1,
      evidence: {
        base_sha, head_sha: review_head, ci: "failing", open: true, draft: false, merged: false,
        failure_diagnostics: {
          checks: [{ source: "check_run", label: "Export checks", conclusion: "timed_out" }],
          omitted_count: 1,
        },
      },
    }],
    attention: [],
    artifacts: [{ id: "artifact", task: "publish-export", title: "Export examples", author: "writer", revision: 3,
      latest_decision: { outcome: "accepted" } }],
    ...overrides,
  };
}

function deferred<T>() {
  let resolve!: (value: T) => void;
  let reject!: (reason: unknown) => void;
  const promise = new Promise<T>((done, fail) => { resolve = done; reject = fail; });
  return { promise, resolve, reject };
}

function connect(profile_dir = "~/fixtures/reviewer") {
  fireEvent.change(screen.getByRole("textbox", { name: "Profile folder" }), { target: { value: profile_dir } });
  fireEvent.click(screen.getByRole("button", { name: "Connect" }));
}

beforeEach(() => {
  vi.resetAllMocks();
  open.mockResolvedValue({ connection_id: "reviewer-connection", snapshot: snapshot() });
  watch.mockImplementation(() => new Promise(() => {}));
  vi.mocked(readDashboardPrivateCoordinator).mockResolvedValue(null);
  close.mockResolvedValue(undefined);
  cancel_review.mockResolvedValue(undefined);
});

afterEach(cleanup);

it("shows one task at a time with all workers and each exact review linked by job", async () => {
  const on_sidebar_open = vi.fn();
  const { unmount } = render(<DashboardWorkspace on_sidebar_open={on_sidebar_open} />);
  expect(screen.getByRole("main", { name: "Dashboard" })).toBeInTheDocument();
  fireEvent.click(screen.getByRole("button", { name: "Open sessions" }));
  expect(on_sidebar_open).toHaveBeenCalledOnce();
  expect(open).not.toHaveBeenCalled();
  connect();

  const details = await screen.findByRole("region", { name: "publish-export" });
  expect(screen.getByRole("navigation", { name: "Dashboard tasks" })).toBeInTheDocument();
  expect(open).toHaveBeenCalledWith({ profile_dir: "~/fixtures/reviewer", port: 7668 });
  expect(watch).toHaveBeenCalledWith({ connection_id: "reviewer-connection", after: 5 });
  expect(within(details).getByText("Assigned to river · Open")).toBeInTheDocument();
  expect(within(details).getByRole("button", { name: "Launch worker" })).toBeVisible();
  const [reviewed, parallel] = within(details).getAllByRole("article");
  expect(within(reviewed!).getByText("OpenCode · sam")).toBeInTheDocument();
  expect(within(reviewed!).getByText("Running")).toBeInTheDocument();
  expect(within(reviewed!).getByText("Needs input")).toBeInTheDocument();
  expect(within(reviewed!).getByText(checkout_head)).toBeInTheDocument();
  const review = within(reviewed!).getByRole("region", { name: "Pull request" });
  expect(review).toHaveTextContent("fixture-team/swarm#7");
  expect(review).toHaveTextContent("Failing");
  expect(review).toHaveTextContent("Review covers a different commit");
  expect(review).toHaveTextContent(review_head);
  expect(within(review).getByRole("list", { name: "Failed checks" })).toHaveTextContent("Export checks Timed out");
  expect(review).toHaveTextContent("1 additional failing check");
  expect(within(parallel!).getByText("Grok Build · river")).toBeInTheDocument();
  expect(within(parallel!).queryByRole("region", { name: "Pull request" })).not.toBeInTheDocument();
  expect(within(details).getByText("Export examples")).toBeInTheDocument();
  expect(within(details).getByText("sam · Accepted")).toBeInTheDocument();

  const audit = screen.getByRole("button", { name: /audit-export/ });
  fireEvent.click(audit);
  expect(audit).toHaveAttribute("aria-pressed", "true");
  expect(screen.getByRole("region", { name: "audit-export" })).toHaveTextContent("Assigned to sam · Completed");
  expect(screen.queryByRole("button", { name: "Launch worker" })).not.toBeInTheDocument();
  expect(screen.queryByText("Export examples")).not.toBeInTheDocument();
  expect(screen.queryByText("fixture-team/swarm#7")).not.toBeInTheDocument();
  unmount();
  expect(close).toHaveBeenCalledExactlyOnceWith("reviewer-connection");
});

it("clears named failures when the next observed revision passes", async () => {
  const update = deferred<DashboardWorkspaceSnapshot | null>();
  watch.mockReturnValueOnce(update.promise);
  render(<DashboardWorkspace />);
  connect();
  expect(await screen.findByText("Export checks")).toBeInTheDocument();

  const review = snapshot().reviews[0]!;
  await act(async () => {
    update.resolve(snapshot({
      revision: 6,
      reviews: [{
        ...review,
        epoch: 2,
        evidence: { base_sha, head_sha: checkout_head, ci: "passing", open: true, draft: false, merged: false },
      }],
    }));
  });
  const details = screen.getByRole("region", { name: "Pull request" });
  expect(details).toHaveTextContent("Passing");
  expect(details).toHaveTextContent(checkout_head);
  expect(within(details).queryByRole("list", { name: "Failed checks" })).not.toBeInTheDocument();
});

it("follows preparation into the exact worker and retains the worker after reconnect and handoff", async () => {
  const readiness = deferred<DashboardWorkspaceSnapshot>();
  const dispatch = deferred<DashboardWorkspaceSnapshot>();
  const reconnect = deferred<DashboardWorkspaceSnapshot>();
  const worker_id = "ee1486c9-aa7f-44dd-a8e5-cbe85664a057";
  const worker = snapshot().jobs[0]!;
  const target = { ...worker.target, head: base_sha };
  const verified_at = reported_at - 30;
  const prepared = { task: worker.task, owner: "reviewer", target, revision: 6, verified_at, linked_job: null };
  const job = { ...worker, id: worker_id, owner: prepared.owner, target, preparation_revision: prepared.revision };
  open.mockResolvedValue({ connection_id: "reviewer-connection", snapshot: snapshot({ jobs: [], reviews: [] }) });
  watch.mockReturnValueOnce(readiness.promise).mockReturnValueOnce(dispatch.promise)
    .mockRejectedValueOnce("unavailable").mockReturnValueOnce(reconnect.promise);
  render(<DashboardWorkspace />);
  connect();

  const empty = await screen.findByRole("region", { name: "Prepared worktree" });
  expect(empty).toHaveTextContent("No prepared worktree shared");
  expect(screen.getByText("No workers dispatched")).toBeInTheDocument();
  await act(async () => {
    readiness.resolve(snapshot({ revision: 6, jobs: [], reviews: [], prepared_worktrees: [prepared] }));
  });
  const worktree = screen.getByRole("region", { name: "Prepared worktree" });
  expect(within(worktree).getByText("river")).toBeInTheDocument();
  expect(worktree).toHaveTextContent("Clean when verified");
  expect(worktree).toHaveTextContent("fixture-team/swarm");
  expect(worktree).toHaveTextContent("worker/export");
  expect(worktree).toHaveTextContent("refs/heads/dev");
  expect(within(worktree).getByText(base_sha)).toBeVisible();
  expect(worktree.querySelector("time")).toHaveAttribute("datetime", new Date(verified_at * 1000).toISOString());
  expect(within(worktree).queryByRole("link")).not.toBeInTheDocument();

  await act(async () => {
    dispatch.resolve(snapshot({ revision: 7, jobs: [job], reviews: [], prepared_worktrees: [{ ...prepared, linked_job: worker_id }] }));
  });
  expect(await screen.findByText(/Showing the last project update/)).toBeInTheDocument();
  expect(screen.queryByRole("button", { name: "Inspect local worktree" })).not.toBeInTheDocument();
  const link = within(worktree).getByRole("link", { name: worker_id });
  const job_card = screen.getByRole("article");
  expect(link).toHaveAttribute("href", `#${job_card.id}`);
  expect(job_card).toHaveAttribute("tabindex", "-1");
  expect(job_card).toHaveTextContent("Last reported running");
  expect(job_card).toHaveTextContent(worker_id);

  const tasks = snapshot().tasks.map((task) => task.id === prepared.task ? { ...task, assignee: "sam" } : task);
  await waitFor(() => expect(watch).toHaveBeenNthCalledWith(4, { connection_id: "reviewer-connection", after: 7 }), { timeout: 2500 });
  await act(async () => { reconnect.resolve(snapshot({ revision: 8, board_revision: 5, jobs: [job], reviews: [], tasks })); });
  expect(screen.queryByRole("region", { name: "Prepared worktree" })).not.toBeInTheDocument();
  expect(screen.getByText("Assigned to sam · Open")).toBeInTheDocument();
  expect(screen.getByRole("article")).toHaveTextContent(/Preparation revision\s*6/);
  expect(screen.getByRole("article")).toHaveTextContent(worker_id);
  expect(screen.getByRole("button", { name: "Inspect local worktree" })).toBeEnabled();
  expect(screen.queryByText(/Showing the last project update/)).not.toBeInTheDocument();
});

it("labels stale observation facts as historical until a fresh worker report arrives", async () => {
  const update = deferred<DashboardWorkspaceSnapshot>();
  const current = snapshot();
  const writer = current.jobs[0]!;
  open.mockResolvedValue({ connection_id: "reviewer-connection", snapshot: { ...current, jobs: [{ ...writer, report_stale: true }] } });
  watch.mockReturnValueOnce(update.promise);
  render(<DashboardWorkspace />);
  connect();

  const card = await screen.findByRole("article");
  expect(card).toHaveTextContent("Worker report stale");
  expect(card).toHaveTextContent("Last reported running");
  expect(card).toHaveTextContent("Input was requested");
  expect(card).toHaveTextContent(/Last reported worktree\s*Changed/);
  expect(card).toHaveTextContent("Last reported checkout commit");
  expect(card).toHaveTextContent("Review differs from the last reported checkout");
  expect(card.querySelector("time")).toHaveAttribute("datetime", new Date(reported_at * 1000).toISOString());
  expect(within(card).queryByText("Needs input")).not.toBeInTheDocument();

  await act(async () => {
    update.resolve({ ...current, revision: 6, jobs: [{ ...writer, observed_at: reported_at + 45 }] });
  });
  expect(card).toHaveTextContent("Running");
  expect(card).toHaveTextContent("Needs input");
  expect(card).toHaveTextContent("Review covers a different commit");
  expect(card.querySelector("time")).toHaveAttribute("datetime", new Date((reported_at + 45) * 1000).toISOString());
  expect(within(card).queryByText("Worker report stale")).not.toBeInTheDocument();
});

it("inspects only the current member’s exact worker and lets the owner hide the local result", async () => {
  const result = deferred<DashboardLocalWorktree>();
  inspect.mockReturnValueOnce(result.promise);
  render(<DashboardWorkspace />);
  connect();

  const [teammate_card, owner_card] = await screen.findAllByRole("article");
  expect(within(teammate_card!).queryByRole("button", { name: "Inspect local worktree" })).not.toBeInTheDocument();
  expect(screen.queryByText(local_worktree.checkout_path)).not.toBeInTheDocument();
  expect(inspect).not.toHaveBeenCalled();
  const action = within(owner_card!).getByRole("button", { name: "Inspect local worktree" });
  fireEvent.click(action);
  expect(action).toBeDisabled();
  expect(within(owner_card!).getByRole("status")).toHaveTextContent("Inspecting local worktree");
  expect(inspect).toHaveBeenCalledExactlyOnceWith({ connection_id: "reviewer-connection", job: "parallel" });

  await act(async () => { result.resolve(local_worktree); });
  const report = within(owner_card!).getByRole("region", { name: "Local worktree inspection" });
  expect(report).toHaveTextContent(local_worktree.checkout_path);
  expect(report).toHaveTextContent(review_head);
  expect(report).toHaveTextContent("Safe to clean up when inspected");
  expect(report).toHaveTextContent(local_worktree.cleanup_reason);
  expect(within(report).queryByRole("button")).not.toBeInTheDocument();
  fireEvent.click(within(owner_card!).getByRole("button", { name: "Hide inspection" }));
  expect(screen.queryByText(local_worktree.checkout_path)).not.toBeInTheDocument();
  expect(action).toHaveAttribute("aria-expanded", "false");
});

it("allows a custom local state folder after runner verification fails and rejects mismatched replies", async () => {
  inspect.mockRejectedValueOnce({ code: "not_local_runner", detail: "/fixture/private/runner" })
    .mockRejectedValueOnce("invalid_state_dir: /fixture/private/incorrect")
    .mockResolvedValueOnce({ ...local_worktree, task: "audit-export" })
    .mockResolvedValueOnce({ ...local_worktree, status: "detached", cleanup_reason: "The checkout has a detached HEAD",
      checkout_branch: null, safe_to_clean_up: false });
  render(<DashboardWorkspace />);
  connect();

  fireEvent.click(await screen.findByRole("button", { name: "Inspect local worktree" }));
  expect(await screen.findByRole("alert")).toHaveTextContent("on the runner that dispatched the worker");
  expect(screen.queryByText(/private\/runner/)).not.toBeInTheDocument();
  fireEvent.click(screen.getByRole("button", { name: "Use a custom state folder" }));
  const folder = screen.getByRole("textbox", { name: "Local Dashboard state folder" });
  const submit = screen.getByRole("button", { name: "Inspect with state folder" });
  expect(submit).toBeDisabled();
  const state_dir = "/fixture/local/state with spaces ";
  fireEvent.change(folder, { target: { value: state_dir } });
  fireEvent.click(submit);
  expect(await screen.findByRole("alert")).toHaveTextContent("Enter the absolute path to the Dashboard state folder");
  expect(inspect).toHaveBeenNthCalledWith(2, { connection_id: "reviewer-connection", job: "parallel", state_dir });
  expect(screen.queryByText(/private\/incorrect/)).not.toBeInTheDocument();

  fireEvent.click(submit);
  expect(await screen.findByRole("alert")).toHaveTextContent("could not verify the local worktree inspection");
  expect(screen.queryByText(local_worktree.checkout_path)).not.toBeInTheDocument();
  fireEvent.click(submit);
  const report = await screen.findByRole("region", { name: "Local worktree inspection" });
  expect(report).toHaveTextContent("Detached HEAD");
  expect(report).toHaveTextContent(local_worktree.checkout_path);
  expect(report).not.toHaveTextContent("Safe to clean up");
});

it("clears private inspections and ignores their errors when a reconnect finishes in the same update", async () => {
  const reset = deferred<DashboardWorkspaceSnapshot | null>();
  const stale_inspection = deferred<DashboardLocalWorktree>();
  const current = snapshot();
  const jobs = current.jobs.map((job) => job.task === local_worktree.task ? { ...job, owner: current.member_id } : job);
  open.mockResolvedValue({ connection_id: "reviewer-connection", snapshot: { ...current, jobs } });
  watch.mockReturnValueOnce(reset.promise).mockResolvedValueOnce({ ...current, jobs, revision: 6 });
  inspect.mockResolvedValueOnce(local_worktree).mockReturnValueOnce(stale_inspection.promise);
  render(<DashboardWorkspace />);
  connect();

  const [other_action, parallel_action] = await screen.findAllByRole("button", { name: "Inspect local worktree" });
  fireEvent.click(parallel_action!);
  expect(await screen.findByText(local_worktree.checkout_path)).toBeInTheDocument();
  fireEvent.click(other_action!);
  await act(async () => {
    reset.reject("cursor_reset");
    stale_inspection.reject("access_revoked");
  });
  expect(watch.mock.calls.map(([request]) => request.after)).toEqual([5, 0, 6]);
  expect(screen.queryByText(local_worktree.checkout_path)).not.toBeInTheDocument();
  expect(screen.getAllByRole("button", { name: "Inspect local worktree" })).toHaveLength(2);
  expect(close).not.toHaveBeenCalled();
});

it("drops in-flight inspections after switching tasks or profiles and closes on revoked access", async () => {
  const from_other_task = deferred<DashboardLocalWorktree>();
  const from_old_profile = deferred<DashboardLocalWorktree>();
  inspect.mockReturnValueOnce(from_other_task.promise).mockReturnValueOnce(from_old_profile.promise)
    .mockRejectedValueOnce(new Error("Swarm worktree: access_revoked: /fixture/private/profile"));
  open.mockResolvedValueOnce({ connection_id: "reviewer-connection", snapshot: snapshot() })
    .mockResolvedValueOnce({ connection_id: "second-connection", snapshot: snapshot() });
  render(<DashboardWorkspace />);
  connect();

  fireEvent.click(await screen.findByRole("button", { name: "Inspect local worktree" }));
  fireEvent.click(screen.getByRole("button", { name: /audit-export/ }));
  expect(screen.queryByRole("button", { name: "Inspect local worktree" })).not.toBeInTheDocument();
  fireEvent.click(screen.getByRole("button", { name: /publish-export/ }));
  await act(async () => { from_other_task.resolve(local_worktree); });
  expect(screen.queryByText(local_worktree.checkout_path)).not.toBeInTheDocument();

  fireEvent.click(screen.getByRole("button", { name: "Inspect local worktree" }));
  fireEvent.click(screen.getByRole("button", { name: "Disconnect" }));
  connect("/fixture/second-profile");
  const next_action = await screen.findByRole("button", { name: "Inspect local worktree" });
  await act(async () => { from_old_profile.resolve(local_worktree); });
  expect(screen.queryByText(local_worktree.checkout_path)).not.toBeInTheDocument();

  fireEvent.click(next_action);
  expect(await screen.findByRole("alert")).toHaveTextContent("This profile no longer has access");
  expect(screen.queryByText(/private\/profile|Prepare the export release/)).not.toBeInTheDocument();
  expect(inspect).toHaveBeenNthCalledWith(3, { connection_id: "second-connection", job: "parallel" });
  expect(close).toHaveBeenCalledWith("second-connection");
});

it("shows stale data while the host is unavailable and resumes from the last revision", async () => {
  const resumed = deferred<DashboardWorkspaceSnapshot>();
  open.mockResolvedValue({ connection_id: "reviewer-connection", snapshot: snapshot({ tasks: [], jobs: [], reviews: [], artifacts: [] }) });
  watch.mockRejectedValueOnce(new Error("Swarm connection: unavailable"));
  watch.mockImplementationOnce(() => resumed.promise);
  render(<DashboardWorkspace />);
  connect();

  expect(await screen.findByText(/Showing the last project update/)).toBeInTheDocument();
  expect(screen.getByText("No tasks yet")).toBeInTheDocument();
  expect(screen.getByText("Reconnect to manage your coordinator.")).toBeInTheDocument();
  await act(async () => { resumed.resolve(snapshot({ revision: 6 })); });
  expect(await screen.findByRole("region", { name: "publish-export" }, { timeout: 2500 })).toBeInTheDocument();
  expect(await screen.findByRole("button", { name: "Set up coordinator" })).toBeInTheDocument();
  expect(screen.queryByText(/Showing the last project update/)).not.toBeInTheDocument();
  expect(watch.mock.calls.map(([request]) => request.after)).toEqual([5, 5, 6]);
});

it("refreshes a reset cursor and clears project details when the teammate loses access", async () => {
  const revoked = deferred<DashboardWorkspaceSnapshot | null>();
  watch.mockRejectedValueOnce("cursor_reset");
  watch.mockResolvedValueOnce(snapshot({ revision: 3 }));
  watch.mockReturnValueOnce(revoked.promise);
  render(<DashboardWorkspace />);
  connect();

  await waitFor(() => expect(watch.mock.calls.map(([request]) => request.after)).toEqual([5, 0, 3]));
  expect(screen.getByText("Export examples")).toBeInTheDocument();
  await act(async () => { revoked.reject("access_revoked: /fixture/private/profile"); });
  expect(screen.getByRole("alert")).toHaveTextContent("This profile no longer has access");
  expect(screen.queryByText(/private\/profile|Export examples|Prepare the export release/)).not.toBeInTheDocument();
  expect(close).toHaveBeenCalledExactlyOnceWith("reviewer-connection");
});

it("releases a late open after cancellation and ignores results after disconnecting", async () => {
  const first = deferred<Awaited<ReturnType<typeof openDashboardWorkspace>>>();
  const update = deferred<DashboardWorkspaceSnapshot | null>();
  open.mockReturnValueOnce(first.promise);
  watch.mockReturnValueOnce(update.promise);
  render(<DashboardWorkspace />);
  connect("~/fixtures/first");
  expect(screen.getByText("Connecting to the project…")).toBeInTheDocument();
  fireEvent.click(screen.getByRole("button", { name: "Cancel" }));
  connect();
  expect(await screen.findByText("Export examples")).toBeInTheDocument();

  await act(async () => { first.resolve({ connection_id: "cancelled-connection", snapshot: snapshot({ brief: "Old profile data" }) }); });
  expect(close).toHaveBeenCalledWith("cancelled-connection");
  expect(screen.queryByText("Old profile data")).not.toBeInTheDocument();
  fireEvent.click(screen.getByRole("button", { name: "Disconnect" }));
  await act(async () => { update.resolve(snapshot({ revision: 6, brief: "Late watch data" })); });
  expect(close).toHaveBeenCalledWith("reviewer-connection");
  expect(screen.queryByText("Late watch data")).not.toBeInTheDocument();
  expect(screen.queryByText("Export examples")).not.toBeInTheDocument();
  expect(screen.getByRole("heading", { name: "Open a Dashboard project" })).toBeInTheDocument();
});

function reviewFixture() {
  const existing = snapshot().reviews[0]!;
  const current = { ...existing, epoch: 2 };
  const history: DashboardReviewHistory = {
    job: current.job, link: current.link, current_epoch: current.epoch,
    revisions: [
      { epoch: current.epoch, evidence: current.evidence! },
      { epoch: 1, evidence: { ...current.evidence!, base_sha: "d".repeat(40), head_sha: "e".repeat(40) } },
    ],
  };
  const selected = snapshot({ reviews: [current] });
  const document = (index: number): DashboardReviewDocument => ({
    job: history.job, link: history.link, current_epoch: history.current_epoch, revision: history.revisions[index]!,
    diff: index === 0 ? "+<script>privateCurrent()</script>" : "+retained change",
    discussion: {
      observed_base_sha: base_sha, observed_head_sha: review_head,
      diff_source: index === 0 ? "pull_request" : "compare",
      comments: index === 0
        ? [{ id: "103", path: "release.txt", author: "reviewer", body: "[review](https://forge.invalid) <img src=x>",
            reply_to: null, anchor: { kind: "current", side: "right", line: 8, start_line: null } }]
        : [
          { id: "104", path: "release.txt", author: null, body: "Historical context", reply_to: "103",
            anchor: { kind: "historical", line: 4, start_line: 2 } },
          { id: "105", path: "export.txt", author: "teammate", body: "Missing anchor", reply_to: null,
            anchor: { kind: "unavailable" } },
        ],
    },
  });
  return { current, selected, history, document };
}

async function openReview() {
  fireEvent.click(await screen.findByRole("button", { name: "Open PR review" }));
  return screen.getByRole("region", { name: "Pinned PR review" });
}

function integrationFixture() {
  const original = reviewFixture();
  const merge_commit = "f".repeat(40);
  const current = {
    ...original.current, epoch: 3,
    evidence: { ...original.current.evidence!, base_sha: merge_commit, merge_commit, open: false, merged: true, ci: "passing" as const },
  };
  const pin = { job: current.job, epoch: original.current.epoch, base_sha, head_sha: review_head, merge_commit };
  const task = original.selected.tasks[0]!.id;
  const worker = { ...original.selected.jobs[0]!, preparation_revision: 4 };
  const selected: DashboardWorkspaceSnapshot = {
    ...original.selected, jobs: [worker, ...original.selected.jobs.slice(1)], reviews: [current],
    attention: [{ kind: "integration_pending", task, job: pin.job, blocker: null, review: null, integration: pin }],
  };
  const exact_history = {
    ...original.history, current_epoch: current.epoch,
    revisions: [{ epoch: current.epoch, evidence: current.evidence }, ...original.history.revisions],
  };
  const retained: DashboardReviewDocument = {
    ...original.document(1), current_epoch: current.epoch, revision: original.history.revisions[0]!,
    discussion: { ...original.document(1).discussion, observed_base_sha: merge_commit },
  };
  const selection: DashboardIntegrationSelection = { task, pin, link: current.link, board_revision: selected.board_revision };
  const result: DashboardIntegrationCompletion = {
    task, completed_by: "reviewer", completed_by_name: "river", link: current.link, integration: pin,
  };
  const preview: DashboardIntegrationPreview = {
    request: { request_id: "verified-selection", selection },
    worktree: {
      owner: worker.owner, provider: worker.provider, target: worker.target, preparation_revision: 4,
      observed_head: checkout_head, status: "clean",
    },
  };
  open.mockResolvedValue({ connection_id: "reviewer-connection", snapshot: selected });
  review_history.mockResolvedValue(exact_history);
  review_document.mockImplementation(async (request) => request.pin.epoch === current.epoch
    ? { ...retained, revision: exact_history.revisions[0]! } : retained);
  return { selected, selection, result, preview };
}

it("opens the original reviewed pair from a moved base and recovers confirmed completion on both profiles", async () => {
  const { selected, selection, result, preview } = integrationFixture();
  const next = deferred<DashboardWorkspaceSnapshot>();
  watch.mockReturnValueOnce(next.promise);
  vi.mocked(previewDashboardIntegrationCompletion).mockResolvedValueOnce(preview);
  vi.mocked(confirmDashboardIntegrationCompletion).mockRejectedValueOnce("integration_unconfirmed");
  vi.mocked(getDashboardIntegrationCompletionStatus).mockResolvedValueOnce(result);
  render(<DashboardWorkspace />);
  connect();

  fireEvent.click(await screen.findByRole("button", { name: "Open merged review for publish-export at epoch 2" }));
  const panel = await screen.findByRole("region", { name: "Pinned PR review" });
  expect(await within(panel).findByRole("combobox", { name: "Review revision" })).toHaveValue("2");
  expect(await within(panel).findByText("Retained commit comparison")).toBeVisible();
  expect(review_document).toHaveBeenCalledExactlyOnceWith({ connection_id: "reviewer-connection", job: "worker",
    request_id: expect.any(String), pin: { epoch: 2, base_sha, head_sha: review_head } });

  fireEvent.click(within(panel).getByRole("button", { name: "Verify merge" }));
  const confirmation = await within(panel).findByRole("region", { name: "Confirm task integration" });
  expect(vi.mocked(previewDashboardIntegrationCompletion)).toHaveBeenCalledExactlyOnceWith("reviewer-connection", selection);
  expect(confirmation).toHaveTextContent(selection.pin.merge_commit);
  expect(confirmation).toHaveTextContent(base_sha);
  expect(confirmation).toHaveTextContent("worker/export");
  expect(confirmation).toHaveTextContent("Preparation revision4");
  expect(confirmDashboardIntegrationCompletion).not.toHaveBeenCalled();
  const submit = within(confirmation).getByRole("button", { name: "Confirm completion" });
  fireEvent.click(submit);
  fireEvent.click(submit);
  await within(panel).findByText("The completion response was interrupted. Check the saved result.");
  expect(confirmDashboardIntegrationCompletion).toHaveBeenCalledExactlyOnceWith("reviewer-connection", preview.request);
  fireEvent.click(within(panel).getByRole("button", { name: "Check completion" }));
  await within(panel).findByText("Verified task completion recorded.");
  expect(getDashboardIntegrationCompletionStatus).toHaveBeenCalledExactlyOnceWith("reviewer-connection", selection);

  const completed = {
    ...selected, revision: 6, board_revision: 5, attention: [], integration_completions: [result],
    tasks: selected.tasks.map((task) => task.id === result.task ? { ...task, completed: true } : task),
  };
  await act(async () => { next.resolve(completed); });
  const shared = await screen.findByRole("region", { name: "Verified integration" });
  expect(shared).toHaveTextContent("Completed byriver");
  expect(within(shared).getByRole("link", { name: "worker" })).toHaveAttribute("href", expect.stringContaining("worker-worker"));
  expect(screen.queryByRole("button", { name: "Verify merge" })).not.toBeInTheDocument();

  fireEvent.click(screen.getByRole("button", { name: "Disconnect" }));
  open.mockResolvedValueOnce({ connection_id: "writer-connection", snapshot: { ...completed, member_id: "writer" } });
  connect("/fixture/writer");
  expect(await screen.findByRole("region", { name: "Verified integration" })).toHaveTextContent(selection.pin.merge_commit);
  expect(screen.getByRole("button", { name: "Inspect local worktree" })).toBeEnabled();
  expect(confirmDashboardIntegrationCompletion).toHaveBeenCalledTimes(1);
});

it("discards a completion preview when the board advances", async () => {
  const { selected, selection, preview } = integrationFixture();
  const next = deferred<DashboardWorkspaceSnapshot>();
  watch.mockReturnValueOnce(next.promise);
  vi.mocked(previewDashboardIntegrationCompletion).mockResolvedValueOnce(preview);
  render(<DashboardWorkspace />);
  connect();
  fireEvent.click(await screen.findByRole("button", { name: "Open merged review for publish-export at epoch 2" }));
  fireEvent.click(await screen.findByRole("button", { name: "Verify merge" }));
  await screen.findByRole("button", { name: "Confirm completion" });

  const updated_revision = selection.board_revision + 1;
  await act(async () => { next.resolve({ ...selected, revision: 6, board_revision: updated_revision }); });
  expect(screen.queryByRole("button", { name: "Confirm completion" })).not.toBeInTheDocument();
  expect(confirmDashboardIntegrationCompletion).not.toHaveBeenCalled();
  fireEvent.click(screen.getByRole("button", { name: "Verify merge" }));
  expect(previewDashboardIntegrationCompletion).toHaveBeenLastCalledWith("reviewer-connection", { ...selection, board_revision: updated_revision });
});

it("offers review history when the host has no original pair for a merged pull request", async () => {
  const { selected } = integrationFixture();
  const fallback = { ...selected, attention: selected.attention.map((item) => ({ ...item, integration: undefined })) };
  open.mockResolvedValueOnce({ connection_id: "reviewer-connection", snapshot: fallback });
  render(<DashboardWorkspace />);
  connect();
  fireEvent.click(await screen.findByRole("button", { name: "Open review history for publish-export" }));
  expect(await screen.findByRole("combobox", { name: "Review revision" })).toHaveValue("3");
  expect(screen.queryByRole("button", { name: "Verify merge" })).not.toBeInTheDocument();
  expect(previewDashboardIntegrationCompletion).not.toHaveBeenCalled();
});

it("opens the exact failing review from another task and keeps its open PR after CI passes", async () => {
  const { current, selected, history, document } = reviewFixture();
  const pin = { epoch: current.epoch, base_sha, head_sha: review_head };
  const item = { kind: "ci_failing" as const, task: "publish-export", job: "worker", blocker: null, review: pin };
  const before = { ...selected, tasks: [selected.tasks[1]!, selected.tasks[0]!], attention: [item] };
  const update = deferred<DashboardWorkspaceSnapshot>();
  open.mockResolvedValue({ connection_id: "reviewer-connection", snapshot: before });
  watch.mockReturnValueOnce(update.promise);
  review_history.mockResolvedValue(history);
  review_document.mockImplementation(async (request) => document(request.pin.epoch === current.epoch ? 0 : 1));
  render(<DashboardWorkspace />);
  connect();

  expect(await screen.findByRole("region", { name: "audit-export" })).toBeInTheDocument();
  const attention = screen.getByRole("region", { name: "Project attention" });
  expect(attention).toHaveTextContent("CI failing");
  expect(within(attention).getByRole("list", { name: "Failed checks" })).toHaveTextContent("Export checks Timed out");
  const ready_review = within(attention).getByRole("button", { name: "Open review for publish-export" });
  fireEvent.click(ready_review);

  const details = screen.getByRole("region", { name: "publish-export" });
  const [worker, parallel] = within(details).getAllByRole("article");
  expect(worker).toHaveFocus();
  expect(within(parallel!).queryByRole("region", { name: "Pinned PR review" })).not.toBeInTheDocument();
  const panel = within(worker!).getByRole("region", { name: "Pinned PR review" });
  await within(panel).findByRole("region", { name: "Pinned diff" });
  expect(review_document).toHaveBeenNthCalledWith(1, {
    connection_id: "reviewer-connection", request_id: expect.any(String), job: "worker", pin,
  });
  fireEvent.change(within(panel).getByRole("combobox", { name: "Review revision" }), { target: { value: "1" } });
  await within(panel).findByText("Retained commit comparison");
  fireEvent.click(ready_review);
  await waitFor(() => expect(review_document).toHaveBeenNthCalledWith(3, {
    connection_id: "reviewer-connection", request_id: expect.any(String), job: "worker", pin,
  }));

  await act(async () => { update.resolve({
    ...before, revision: 6,
    attention: [{ ...item, kind: "open_review" }],
    reviews: [{ ...current, evidence: { ...current.evidence!, ci: "passing", failure_diagnostics: undefined } }],
  }); });
  expect(attention).toHaveTextContent("Open pull request");
  expect(within(attention).queryByRole("list", { name: "Failed checks" })).not.toBeInTheDocument();
  expect(attention).not.toHaveTextContent("CI failing");
  expect(within(worker!).getByRole("region", { name: "Pinned PR review" })).toBeInTheDocument();
  expect(review_history).toHaveBeenCalledTimes(2);
});

it("keeps attention navigation available through reconnect without opening a stale or mismatched private review", async () => {
  const { current, selected } = reviewFixture();
  const item = { kind: "ci_failing" as const, task: "publish-export", job: "worker", blocker: null,
    review: { epoch: current.epoch, base_sha, head_sha: review_head } };
  const before = { ...selected, tasks: [selected.tasks[1]!, selected.tasks[0]!], attention: [item] };
  const reconnect = deferred<DashboardWorkspaceSnapshot>();
  const current_snapshot = deferred<DashboardWorkspaceSnapshot>();
  open.mockResolvedValue({ connection_id: "reviewer-connection", snapshot: before });
  watch.mockRejectedValueOnce("unavailable").mockReturnValueOnce(reconnect.promise).mockReturnValueOnce(current_snapshot.promise);
  render(<DashboardWorkspace />);
  connect();

  expect(await screen.findByText(/Showing the last project update/)).toBeInTheDocument();
  const attention = screen.getByRole("region", { name: "Project attention" });
  fireEvent.click(within(attention).getByRole("button", { name: "Open worker for publish-export" }));
  const details = screen.getByRole("region", { name: "publish-export" });
  expect(within(details).getAllByRole("article")[0]).toHaveFocus();
  expect(within(details).getByRole("button", { name: "Open PR review" })).toBeDisabled();
  expect(review_history).not.toHaveBeenCalled();

  await waitFor(() => expect(watch).toHaveBeenCalledTimes(2));
  await act(async () => { reconnect.resolve({ ...before, revision: 6,
    attention: [{ ...item, review: { ...item.review, head_sha: checkout_head } }],
  }); });
  expect(screen.queryByText(/Showing the last project update/)).not.toBeInTheDocument();
  expect(within(attention).queryByRole("list", { name: "Failed checks" })).not.toBeInTheDocument();
  fireEvent.click(within(attention).getByRole("button", { name: "Open worker for publish-export" }));
  expect(review_history).not.toHaveBeenCalled();

  await act(async () => { current_snapshot.resolve({ ...before, revision: 7, attention: [] }); });
  expect(attention).toHaveTextContent("No items need attention");
});

it("opens exact current and retained review revisions with escaped text and retains a pin through CI updates", async () => {
  const { current, selected, history, document } = reviewFixture();
  const history_response = deferred<DashboardReviewHistory>();
  const update = deferred<DashboardWorkspaceSnapshot>();
  const closed = deferred<DashboardWorkspaceSnapshot>();
  open.mockResolvedValue({ connection_id: "reviewer-connection", snapshot: selected });
  review_history.mockReturnValueOnce(history_response.promise);
  review_document.mockResolvedValueOnce(document(0)).mockResolvedValueOnce(document(1));
  watch.mockReturnValueOnce(update.promise).mockReturnValueOnce(closed.promise);
  render(<DashboardWorkspace />);
  connect();

  const panel = await openReview();
  expect(within(panel).getByRole("status")).toHaveTextContent("Loading review revisions");
  expect(review_history).toHaveBeenCalledExactlyOnceWith({
    connection_id: "reviewer-connection", job: "worker", request_id: expect.any(String),
  });
  expect(review_document).not.toHaveBeenCalled();
  await act(async () => { history_response.resolve(history); });
  expect(review_document).toHaveBeenNthCalledWith(1, {
    connection_id: "reviewer-connection", job: "worker", request_id: expect.any(String),
    pin: { epoch: 2, base_sha, head_sha: review_head },
  });
  expect(review_document.mock.calls[0]![0].request_id).not.toBe(review_history.mock.calls[0]![0].request_id);
  const patch = within(panel).getByRole("region", { name: "Pinned diff" });
  const comments = within(panel).getByRole("region", { name: "Inline comments" });
  expect(within(panel).getByRole("button", { name: "Approve revision" })).toBeEnabled();
  expect(within(panel).getByRole("button", { name: "Squash merge" })).toBeEnabled();
  expect(patch).toHaveTextContent("+<script>privateCurrent()</script>");
  expect(patch.querySelector("script")).toBeNull();
  expect(comments).toHaveTextContent("Current · Right line 8");
  expect(comments).toHaveTextContent("[review](https://forge.invalid) <img src=x>");
  expect(comments.querySelector("img")).toBeNull();
  expect(within(comments).queryByRole("link")).not.toBeInTheDocument();

  await act(async () => {
    update.resolve({ ...selected, revision: 6, reviews: [{ ...current, evidence: { ...current.evidence!, ci: "passing" } }] });
  });
  expect(screen.getByText("Passing")).toBeVisible();
  expect(patch).toBeInTheDocument();
  expect(review_history).toHaveBeenCalledTimes(1);
  expect(review_document).toHaveBeenCalledTimes(1);
  expect(cancel_review).not.toHaveBeenCalled();

  await act(async () => {
    closed.resolve({ ...selected, revision: 7,
      reviews: [{ ...current, evidence: { ...current.evidence!, ci: "passing", open: false } }] });
  });
  expect(within(panel).getByText("Pull request closed")).toBeVisible();
  expect(within(panel).queryByRole("button", { name: "Squash merge" })).not.toBeInTheDocument();
  expect(patch).toBeInTheDocument();
  expect(review_document).toHaveBeenCalledTimes(1);

  fireEvent.change(within(panel).getByRole("combobox", { name: "Review revision" }), { target: { value: "1" } });
  expect(patch).not.toBeInTheDocument();
  expect(await within(panel).findByText("Retained commit comparison")).toBeVisible();
  expect(within(panel).queryByRole("button", { name: "Approve revision" })).not.toBeInTheDocument();
  expect(within(panel).getByText("Saved GitHub actions")).toBeVisible();
  const historical = history.revisions[1]!.evidence;
  expect(review_document).toHaveBeenNthCalledWith(2, {
    connection_id: "reviewer-connection", job: "worker", request_id: expect.any(String),
    pin: { epoch: 1, base_sha: historical.base_sha, head_sha: historical.head_sha },
  });
  expect(within(panel).getByText(historical.base_sha)).toBeVisible();
  expect(within(panel).getByText(historical.head_sha)).toBeVisible();
  expect(within(panel).getByText("Historical · Lines 2–4")).toBeVisible();
  expect(within(panel).getByText("No line anchor available")).toBeVisible();
  expect(within(panel).getByText("Reply to comment 103")).toBeVisible();
});

it("accepts an exact current commit comparison and rejects current line anchors on compare results", async () => {
  const { selected, history, document } = reviewFixture();
  const current = document(0);
  const comparison = { ...current, diff: "+immutable current comparison", discussion: document(1).discussion };
  const invalid: DashboardReviewDocument = { ...comparison, diff: "+unverified patch",
    discussion: { ...comparison.discussion, comments: current.discussion.comments } };
  open.mockResolvedValue({ connection_id: "reviewer-connection", snapshot: selected });
  review_history.mockResolvedValue(history);
  review_document.mockResolvedValueOnce(comparison).mockResolvedValueOnce(invalid);
  render(<DashboardWorkspace />);
  connect();

  const panel = await openReview();
  const diff = await within(panel).findByRole("region", { name: "Pinned diff" });
  expect(within(diff).getByText("Commit comparison")).toBeVisible();
  expect(diff).toHaveTextContent("+immutable current comparison");
  expect(within(panel).getByText("Historical · Lines 2–4")).toBeVisible();
  expect(within(panel).getByText("No line anchor available")).toBeVisible();
  expect(within(panel).queryByText("Current · Right line 8")).not.toBeInTheDocument();
  expect(review_document).toHaveBeenCalledExactlyOnceWith({
    connection_id: "reviewer-connection", job: "worker", request_id: expect.any(String),
    pin: { epoch: 2, base_sha, head_sha: review_head },
  });

  fireEvent.click(screen.getByRole("button", { name: "Close PR review" }));
  const reopened = await openReview();
  expect(await within(reopened).findByRole("alert")).toHaveTextContent("could not verify the selected review");
  expect(within(reopened).queryByRole("region", { name: "Inline comments" })).not.toBeInTheDocument();
  expect(within(reopened).queryByText("+unverified patch")).not.toBeInTheDocument();
});

it("cancels the exact pending document on selection and ignores its late error", async () => {
  const { selected, history, document } = reviewFixture();
  const pending = deferred<DashboardReviewDocument>();
  open.mockResolvedValue({ connection_id: "reviewer-connection", snapshot: selected });
  review_history.mockResolvedValue(history);
  review_document.mockReturnValueOnce(pending.promise).mockResolvedValueOnce(document(1));
  render(<DashboardWorkspace />);
  connect();

  const panel = await openReview();
  const picker = await within(panel).findByRole("combobox", { name: "Review revision" });
  expect(within(panel).getByRole("status")).toHaveTextContent("Loading pinned diff and comments");
  fireEvent.change(picker, { target: { value: "1" } });
  expect(cancel_review).toHaveBeenCalledExactlyOnceWith({
    connection_id: "reviewer-connection", request_id: review_document.mock.calls[0]![0].request_id,
  });
  expect(await within(panel).findByText("Historical context")).toBeVisible();
  await act(async () => { pending.reject({ code: "access_revoked", detail: "/fixture/private/history" }); });
  expect(screen.queryByRole("alert")).not.toBeInTheDocument();
  expect(screen.queryByText(/private\/history/)).not.toBeInTheDocument();
  expect(close).not.toHaveBeenCalled();
});

it("clears a review when the visible pair advances and cancels an old read when a cursor reset reconnects", async () => {
  const { current, selected, history, document } = reviewFixture();
  const move = deferred<DashboardWorkspaceSnapshot>();
  const reset = deferred<DashboardWorkspaceSnapshot | null>();
  const pending = deferred<DashboardReviewHistory>();
  const next_review = { ...current, epoch: 3, evidence: { ...current.evidence!, head_sha: checkout_head } };
  const next = { ...selected, reviews: [next_review], revision: 6 };
  open.mockResolvedValue({ connection_id: "reviewer-connection", snapshot: selected });
  watch.mockReturnValueOnce(move.promise).mockReturnValueOnce(reset.promise)
    .mockResolvedValueOnce({ ...next, revision: 7 });
  review_history.mockResolvedValueOnce(history).mockReturnValueOnce(pending.promise);
  review_document.mockResolvedValueOnce(document(0));
  render(<DashboardWorkspace />);
  connect();
  const old_panel = await openReview();
  await within(old_panel).findByRole("region", { name: "Pinned diff" });

  await act(async () => { move.resolve(next); });
  expect(old_panel).not.toBeInTheDocument();
  await openReview();
  await act(async () => { reset.reject("cursor_reset"); });
  expect(cancel_review).toHaveBeenCalledWith({
    connection_id: "reviewer-connection", request_id: review_history.mock.calls[1]![0].request_id,
  });
  await act(async () => { pending.reject("access_revoked"); });
  expect(screen.queryByRole("region", { name: "Pinned PR review" })).not.toBeInTheDocument();
  expect(screen.getByRole("button", { name: "Open PR review" })).toBeEnabled();
  expect(review_document).toHaveBeenCalledOnce();
  expect(close).not.toHaveBeenCalled();
});

it("restricts review content to the active worker, task, and connection", async () => {
  const { current, selected, history, document } = reviewFixture();
  const other = {
    ...current, job: "parallel", link: { ...current.link, number: 8, head_branch: "worker/parallel" },
  };
  const alternate = deferred<DashboardReviewHistory>();
  const prior_profile = deferred<DashboardReviewHistory>();
  const obsolete = deferred<DashboardReviewDocument>();
  open.mockResolvedValueOnce({ connection_id: "reviewer-connection", snapshot: { ...selected, reviews: [current, other] } })
    .mockResolvedValueOnce({ connection_id: "next-connection", snapshot: selected });
  review_history.mockResolvedValueOnce(history).mockReturnValueOnce(alternate.promise)
    .mockReturnValueOnce(prior_profile.promise).mockResolvedValueOnce(history);
  review_document.mockReturnValueOnce(obsolete.promise).mockResolvedValueOnce(document(0));
  render(<DashboardWorkspace />);
  connect();

  const [first, second] = await screen.findAllByRole("button", { name: "Open PR review" });
  fireEvent.click(first!);
  await screen.findByText("Loading pinned diff and comments…");
  fireEvent.click(second!);
  expect(screen.getAllByRole("region", { name: "Pinned PR review" })).toHaveLength(1);
  expect(cancel_review).toHaveBeenNthCalledWith(1, {
    connection_id: "reviewer-connection", request_id: review_document.mock.calls[0]![0].request_id,
  });
  expect(review_history.mock.calls[1]![0].job).toBe(other.job);
  fireEvent.click(screen.getByRole("button", { name: /audit-export/ }));
  expect(cancel_review).toHaveBeenNthCalledWith(2, {
    connection_id: "reviewer-connection", request_id: review_history.mock.calls[1]![0].request_id,
  });
  expect(screen.queryByRole("region", { name: "Pinned PR review" })).not.toBeInTheDocument();
  fireEvent.click(screen.getByRole("button", { name: /publish-export/ }));
  fireEvent.click(screen.getAllByRole("button", { name: "Open PR review" })[0]!);
  fireEvent.click(screen.getByRole("button", { name: "Disconnect" }));
  expect(cancel_review).toHaveBeenNthCalledWith(3, {
    connection_id: "reviewer-connection", request_id: review_history.mock.calls[2]![0].request_id,
  });
  connect("/fixture/next-profile");
  await act(async () => {
    alternate.resolve({ ...history, job: other.job, link: other.link });
    prior_profile.resolve(history);
    obsolete.resolve(document(0));
  });
  expect(screen.queryByText(/privateCurrent/)).not.toBeInTheDocument();
  const panel = await openReview();
  expect(await within(panel).findByRole("region", { name: "Pinned diff" })).toBeVisible();
  expect(review_document.mock.calls[1]![0].connection_id).toBe("next-connection");
  fireEvent.click(screen.getByRole("button", { name: "Close PR review" }));
  expect(panel).not.toBeInTheDocument();
});

it("shows empty, closed, forge error, and live-pair-change review states without exposing private data", async () => {
  const { current, selected, history, document } = reviewFixture();
  const updated = deferred<DashboardWorkspaceSnapshot>();
  const before_evidence = { ...current, epoch: 0, evidence: null };
  const closed_review = { ...current, evidence: { ...current.evidence!, open: false } };
  const closed_revision = { epoch: closed_review.epoch, evidence: closed_review.evidence };
  const empty_document = { ...document(0), revision: closed_revision, diff: "",
    discussion: { ...document(0).discussion, comments: [] } };
  open.mockResolvedValue({ connection_id: "reviewer-connection", snapshot: { ...selected, reviews: [before_evidence] } });
  watch.mockReturnValueOnce(updated.promise);
  review_history.mockResolvedValueOnce({ ...history, current_epoch: 0, revisions: [] })
    .mockResolvedValue({ ...history, revisions: [closed_revision] });
  review_document.mockRejectedValueOnce("forge_unavailable: /fixture/private/forge").mockResolvedValueOnce(empty_document)
    .mockResolvedValueOnce({ ...empty_document, diff: "private late diff",
      discussion: { ...empty_document.discussion, observed_head_sha: checkout_head, diff_source: "compare" } });
  render(<DashboardWorkspace />);
  connect();

  const empty_panel = await openReview();
  expect(await within(empty_panel).findByText("No verified review revisions yet")).toBeVisible();
  expect(review_document).not.toHaveBeenCalled();
  await act(async () => { updated.resolve({ ...selected, revision: 6, reviews: [closed_review] }); });
  const panel = await openReview();
  expect(await within(panel).findByRole("alert")).toHaveTextContent("Check GitHub access and try again");
  expect(screen.queryByText(/private\/forge/)).not.toBeInTheDocument();
  expect(within(panel).getByText("Pull request closed")).toBeVisible();
  fireEvent.click(within(panel).getByRole("button", { name: "Retry review read" }));
  expect(await within(panel).findByText("No changes in this diff")).toBeVisible();
  expect(within(panel).getByText("No inline comments on this revision")).toBeVisible();

  fireEvent.click(screen.getByRole("button", { name: "Close PR review" }));
  const reopened = await openReview();
  expect(await within(reopened).findByRole("alert")).toHaveTextContent("The pull request revision changed");
  expect(screen.queryByText("private late diff")).not.toBeInTheDocument();
});

it("recovers the original feedback receipt after reconnect when the GitHub diff is unavailable", async () => {
  const { selected, history, document } = reviewFixture();
  const send = vi.mocked(sendDashboardReviewFeedback);
  const status = vi.mocked(getDashboardReviewFeedbackStatus);
  open.mockResolvedValueOnce({ connection_id: "reviewer-connection", snapshot: selected })
    .mockResolvedValueOnce({ connection_id: "restored-connection", snapshot: selected });
  review_history.mockResolvedValue(history);
  review_document.mockResolvedValueOnce(document(0)).mockRejectedValueOnce("forge_unavailable");
  send.mockRejectedValueOnce("unavailable");
  render(<DashboardWorkspace />);
  connect();

  const first = await openReview();
  fireEvent.change(await within(first).findByRole("textbox", { name: "Feedback for this revision" }),
    { target: { value: "Fix the observed check" } });
  fireEvent.click(within(first).getByRole("button", { name: "Send feedback" }));
  expect(await within(first).findByRole("alert")).toHaveTextContent("Feedback could not be confirmed");
  const intent = send.mock.calls[0]![0];

  fireEvent.click(screen.getByRole("button", { name: "Disconnect" }));
  status.mockResolvedValueOnce({ ...intent.pin, id: intent.request_id, job: intent.job,
    route_to_worker: false, historical: false, delivery: "delivered" });
  connect();
  const restored = await openReview();
  expect(await within(restored).findByRole("alert")).toHaveTextContent("Check GitHub access and try again");
  expect(await within(restored).findByText("Delivered to the original worker")).toBeInTheDocument();
  expect(within(restored).queryByRole("button", { name: "Send feedback" })).not.toBeInTheDocument();
  expect(status).toHaveBeenCalledExactlyOnceWith({ connection_id: "restored-connection", job: intent.job,
    request_id: intent.request_id, pin: intent.pin });
  expect(send).toHaveBeenCalledTimes(1);
});
