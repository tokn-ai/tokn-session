import { cleanup, fireEvent, render, screen, within } from "@testing-library/react";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { confirmDashboardDispatch, getDashboardDispatchStatus, previewDashboardDispatch } from "../lib/tauri";
import type { DashboardDispatchPreview, DashboardDispatchStatus } from "../lib/types";
import { DashboardDispatchProvider, DashboardTaskDispatch } from "./DashboardTaskDispatch";

vi.mock("../lib/tauri", () => ({ confirmDashboardDispatch: vi.fn(), getDashboardDispatchStatus: vi.fn(), previewDashboardDispatch: vi.fn() }));

const preview = vi.mocked(previewDashboardDispatch);
const confirm = vi.mocked(confirmDashboardDispatch);
const readStatus = vi.mocked(getDashboardDispatchStatus);
const checkout_head = "a".repeat(40);
const base_head = "b".repeat(40);
const record: DashboardDispatchPreview = {
  task: "prepare-export", assignee: "reviewer", provider: "opencode", board_revision: 3,
  request_id: "launch-request", preparation_revision: null, repository: "fixture/export",
  checkout_path: "/fixture/worktrees/export", branch: "feature/export", head: checkout_head,
  base_ref: "refs/heads/dev", base_head, dirty: true,
};
const admitted: DashboardDispatchStatus = {
  task: record.task, request_id: record.request_id, job: record.request_id, approval_saved: true,
  project: "admitted", worker: "confirmed",
};

function workspace({ connection_id = "first", member_id = "author", board_revision = 3,
  may_launch = true, prepared_revision, show = true }: {
  connection_id?: string;
  member_id?: string;
  board_revision?: number;
  may_launch?: boolean;
  prepared_revision?: number;
  show?: boolean;
} = {}) {
  return <DashboardDispatchProvider>{show && <DashboardTaskDispatch key={connection_id} project_id="project"
    member_id={member_id} connection_id={connection_id} task={record.task} assignee={record.assignee}
    board_revision={board_revision} may_launch={may_launch} prepared_revision={prepared_revision}
    worker_anchor={(job) => job === record.request_id ? "fixture-worker" : null} />}</DashboardDispatchProvider>;
}

async function previewLocal() {
  fireEvent.click(screen.getByRole("button", { name: "Launch worker" }));
  fireEvent.change(screen.getByRole("combobox", { name: "Provider" }), { target: { value: "opencode" } });
  fireEvent.change(screen.getByRole("textbox", { name: "Worktree path" }), { target: { value: record.checkout_path } });
  fireEvent.change(screen.getByRole("textbox", { name: "Base ref" }), { target: { value: "dev" } });
  fireEvent.click(screen.getByRole("button", { name: "Preview launch" }));
  return screen.findByRole("button", { name: "Confirm launch" });
}

beforeEach(() => {
  vi.resetAllMocks();
  preview.mockResolvedValue(record);
  confirm.mockResolvedValue(admitted);
});
afterEach(cleanup);

it("shows the resolved checkout before an explicit confirmation of that request", async () => {
  render(workspace());
  const action = await previewLocal();
  expect(preview).toHaveBeenCalledExactlyOnceWith({ connection_id: "first", state_dir: undefined, selection: {
    task: record.task, provider: "opencode", board_revision: 3,
    checkout: { kind: "local", path: record.checkout_path, base: "dev", remote: undefined },
  } });
  const dispatch = screen.getByRole("region", { name: "Worker dispatch" });
  for (const fact of [record.assignee, "OpenCode", record.repository!, record.checkout_path, record.branch!, checkout_head, record.base_ref, base_head, "Dirty"]) {
    expect(within(dispatch).getByText(fact)).toBeVisible();
  }
  expect(confirm).not.toHaveBeenCalled();
  fireEvent.click(action);
  expect(await screen.findByText("Worker receipt verified")).toBeVisible();
  expect(screen.getByRole("link", { name: "View dispatched worker" })).toHaveAttribute("href", "#fixture-worker");
  expect(confirm).toHaveBeenCalledExactlyOnceWith({ connection_id: "first", task: record.task,
    request_id: record.request_id, state_dir: undefined });
  expect(readStatus).not.toHaveBeenCalled();
});

it("pins the selected preparation and disables the exact preview when the board moves", async () => {
  preview.mockResolvedValueOnce({ ...record, provider: "grok", preparation_revision: 8 });
  const { rerender } = render(workspace({ prepared_revision: 8 }));
  fireEvent.click(screen.getByRole("button", { name: "Launch worker" }));
  expect(screen.getByRole("combobox", { name: "Checkout" })).toHaveValue("prepared");
  expect(screen.queryByRole("textbox", { name: "Worktree path" })).not.toBeInTheDocument();
  fireEvent.click(screen.getByRole("button", { name: "Preview launch" }));
  const action = await screen.findByRole("button", { name: "Confirm launch" });
  expect(preview).toHaveBeenCalledExactlyOnceWith({ connection_id: "first", state_dir: undefined, selection: {
    task: record.task, provider: "grok", board_revision: 3, checkout: { kind: "prepared", revision: 8 },
  } });
  expect(action).toBeEnabled();
  rerender(workspace({ board_revision: 4, prepared_revision: 9 }));
  expect(action).toBeDisabled();
  expect(screen.getByRole("alert")).toHaveTextContent("task or checkout changed");
  fireEvent.click(action);
  expect(confirm).not.toHaveBeenCalled();
});

it("keeps a lost confirmation scoped to the same teammate and checks it on reconnect", async () => {
  confirm.mockRejectedValueOnce("dispatch_unconfirmed");
  readStatus.mockResolvedValueOnce({ ...admitted, job: null, project: "unavailable", worker: "not_checked" })
    .mockResolvedValueOnce(admitted);
  const { rerender } = render(workspace());
  fireEvent.click(await previewLocal());
  expect(await screen.findByText("Waiting for the project host")).toBeVisible();
  rerender(workspace({ show: false }));
  rerender(workspace({ connection_id: "witness", member_id: "witness", may_launch: false }));
  expect(screen.queryByRole("region", { name: "Worker dispatch" })).not.toBeInTheDocument();
  expect(readStatus).toHaveBeenCalledTimes(1);
  rerender(workspace({ connection_id: "restored", may_launch: false }));
  expect(await screen.findByText("Worker receipt verified")).toBeVisible();
  expect(readStatus).toHaveBeenLastCalledWith({ connection_id: "restored", task: record.task, request_id: record.request_id,
    state_dir: undefined });
  expect(confirm).toHaveBeenCalledTimes(1);
});

it("retries only the checked request after a lost confirmation", async () => {
  confirm.mockReset().mockRejectedValueOnce("dispatch_unconfirmed").mockResolvedValueOnce(admitted);
  readStatus.mockResolvedValueOnce({ ...admitted, worker: "not_found" });
  render(workspace());
  fireEvent.click(await previewLocal());
  expect(await screen.findByText("Waiting for a worker receipt")).toBeVisible();
  const previous = confirm.mock.calls[0]![0];
  fireEvent.click(screen.getByRole("button", { name: "Retry same launch" }));
  expect(await screen.findByText("Worker receipt verified")).toBeVisible();
  expect(confirm.mock.calls).toEqual([[previous], [previous]]);
  expect(preview).toHaveBeenCalledTimes(1);
});

it.each<DashboardDispatchStatus>([
  { ...admitted, job: null, project: "not_admitted", worker: "not_checked" },
  { ...admitted, worker: "not_found" },
])("allows a new preview after a stale launch with status $project / $worker", async (status) => {
  confirm.mockReset().mockRejectedValueOnce("dispatch_changed");
  readStatus.mockResolvedValueOnce(status);
  render(workspace());
  fireEvent.click(await previewLocal());
  const repreview = await screen.findByRole("button", { name: "Preview another launch" });
  expect(screen.getByRole("alert")).toHaveTextContent("task or checkout changed");
  expect(screen.queryByRole("button", { name: "Retry same launch" })).not.toBeInTheDocument();
  fireEvent.click(repreview);
  expect(screen.getByRole("button", { name: "Preview launch" })).toBeEnabled();
  expect(confirm).toHaveBeenCalledTimes(1);
});

it("allows a new preview when a reconnect proves no saved confirmation or admission", async () => {
  confirm.mockReset().mockRejectedValueOnce("closed");
  readStatus.mockResolvedValueOnce({ ...admitted, job: null, approval_saved: false, project: "unavailable", worker: "not_checked" })
    .mockResolvedValueOnce({ ...admitted, job: null, approval_saved: false, project: "not_admitted", worker: "not_checked" });
  const { rerender } = render(workspace());
  fireEvent.click(await previewLocal());
  expect(await screen.findByText("Waiting for the project host")).toBeVisible();
  expect(screen.queryByRole("button", { name: "Preview another launch" })).not.toBeInTheDocument();
  rerender(workspace({ connection_id: "reconnected" }));
  expect(await screen.findByRole("button", { name: "Preview another launch" })).toBeEnabled();
  expect(screen.queryByRole("button", { name: "Retry same launch" })).not.toBeInTheDocument();
  expect(confirm).toHaveBeenCalledTimes(1);
});

it("rejects a response for a different task before enabling launch", async () => {
  preview.mockResolvedValueOnce({ ...record, task: "other-task" });
  render(workspace());
  fireEvent.click(screen.getByRole("button", { name: "Launch worker" }));
  fireEvent.change(screen.getByRole("combobox", { name: "Provider" }), { target: { value: "opencode" } });
  fireEvent.change(screen.getByRole("textbox", { name: "Worktree path" }), { target: { value: record.checkout_path } });
  fireEvent.change(screen.getByRole("textbox", { name: "Base ref" }), { target: { value: "dev" } });
  fireEvent.click(screen.getByRole("button", { name: "Preview launch" }));
  expect(await screen.findByRole("alert")).toHaveTextContent("could not verify the dispatch response");
  expect(screen.queryByRole("button", { name: "Confirm launch" })).not.toBeInTheDocument();
  expect(confirm).not.toHaveBeenCalled();
});
