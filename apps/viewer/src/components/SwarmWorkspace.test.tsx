import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { closeSwarmWorkspace, openSwarmWorkspace, watchSwarmWorkspace } from "../lib/tauri";
import type { SwarmWorkspaceSnapshot } from "../lib/types";
import { SwarmWorkspace } from "./SwarmWorkspace";

vi.mock("../lib/tauri", () => ({
  closeSwarmWorkspace: vi.fn(),
  openSwarmWorkspace: vi.fn(),
  watchSwarmWorkspace: vi.fn(),
}));

const base_sha = "a".repeat(40);
const review_head = "b".repeat(40);
const checkout_head = "c".repeat(40);
const open = vi.mocked(openSwarmWorkspace);
const watch = vi.mocked(watchSwarmWorkspace);
const close = vi.mocked(closeSwarmWorkspace);

function snapshot(overrides: Partial<SwarmWorkspaceSnapshot> = {}): SwarmWorkspaceSnapshot {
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
    jobs: [
      { id: "worker", task: "publish-export", owner: "writer", provider: "opencode", target: worker_target,
        observation: { status: "running", worktree: "changed", needs_input: true, has_session: true, head: checkout_head } },
      { id: "parallel", task: "publish-export", owner: "reviewer", provider: "grok", target: { ...worker_target, branch: "worker/parallel" },
        observation: { status: "idle", worktree: "clean", needs_input: false, has_session: true, head: review_head } },
      { id: "audit", task: "audit-export", owner: "writer", provider: "pi", target: { ...worker_target, branch: "worker/audit" },
        observation: null },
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
  close.mockResolvedValue(undefined);
});

afterEach(cleanup);

it("shows one task at a time with all workers and each exact review linked by job", async () => {
  const on_sidebar_open = vi.fn();
  const { unmount } = render(<SwarmWorkspace on_sidebar_open={on_sidebar_open} />);
  fireEvent.click(screen.getByRole("button", { name: "Open sessions" }));
  expect(on_sidebar_open).toHaveBeenCalledOnce();
  expect(open).not.toHaveBeenCalled();
  connect();

  const details = await screen.findByRole("region", { name: "publish-export" });
  expect(open).toHaveBeenCalledWith({ profile_dir: "~/fixtures/reviewer", port: 7668 });
  expect(watch).toHaveBeenCalledWith({ connection_id: "reviewer-connection", after: 5 });
  expect(within(details).getByText("Assigned to river · Open")).toBeInTheDocument();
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
  expect(screen.queryByText("Export examples")).not.toBeInTheDocument();
  expect(screen.queryByText("fixture-team/swarm#7")).not.toBeInTheDocument();
  unmount();
  expect(close).toHaveBeenCalledExactlyOnceWith("reviewer-connection");
});

it("clears named failures when the next observed revision passes", async () => {
  const update = deferred<SwarmWorkspaceSnapshot | null>();
  watch.mockReturnValueOnce(update.promise);
  render(<SwarmWorkspace />);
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

it("shows stale data while the host is unavailable and resumes from the last revision", async () => {
  open.mockResolvedValue({ connection_id: "reviewer-connection", snapshot: snapshot({ tasks: [], jobs: [], reviews: [], artifacts: [] }) });
  watch.mockRejectedValueOnce(new Error("Swarm connection: unavailable"));
  watch.mockResolvedValueOnce(snapshot({ revision: 6 }));
  render(<SwarmWorkspace />);
  connect();

  expect(await screen.findByText(/Showing the last project update/)).toBeInTheDocument();
  expect(screen.getByText("No tasks yet")).toBeInTheDocument();
  expect(await screen.findByRole("region", { name: "publish-export" }, { timeout: 2500 })).toBeInTheDocument();
  expect(screen.queryByText(/Showing the last project update/)).not.toBeInTheDocument();
  expect(watch.mock.calls.map(([request]) => request.after)).toEqual([5, 5, 6]);
});

it("refreshes a reset cursor and clears project details when the teammate loses access", async () => {
  const revoked = deferred<SwarmWorkspaceSnapshot | null>();
  watch.mockRejectedValueOnce("cursor_reset");
  watch.mockResolvedValueOnce(snapshot({ revision: 3 }));
  watch.mockReturnValueOnce(revoked.promise);
  render(<SwarmWorkspace />);
  connect();

  await waitFor(() => expect(watch.mock.calls.map(([request]) => request.after)).toEqual([5, 0, 3]));
  expect(screen.getByText("Export examples")).toBeInTheDocument();
  await act(async () => { revoked.reject("access_revoked: /fixture/private/profile"); });
  expect(screen.getByRole("alert")).toHaveTextContent("This profile no longer has access");
  expect(screen.queryByText(/private\/profile|Export examples|Prepare the export release/)).not.toBeInTheDocument();
  expect(close).toHaveBeenCalledExactlyOnceWith("reviewer-connection");
});

it("releases a late open after cancellation and ignores results after disconnecting", async () => {
  const first = deferred<Awaited<ReturnType<typeof openSwarmWorkspace>>>();
  const update = deferred<SwarmWorkspaceSnapshot | null>();
  open.mockReturnValueOnce(first.promise);
  watch.mockReturnValueOnce(update.promise);
  render(<SwarmWorkspace />);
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
  expect(screen.getByRole("heading", { name: "Open a Swarm project" })).toBeInTheDocument();
});
