import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import {
  confirmDashboardCoordinatorStart, getDashboardCoordinatorStartStatus, previewDashboardCoordinatorStart, readDashboardPrivateCoordinator,
} from "../lib/tauri";
import type { DashboardCoordinatorStartPreview, DashboardCoordinatorStartStatus } from "../lib/types";
import { DashboardCoordinatorSetup } from "./DashboardCoordinatorSetup";
import { DashboardCoordinatorProvider } from "./DashboardTaskCoordinator";

vi.mock("../lib/tauri", () => ({
  confirmDashboardCoordinatorStart: vi.fn(),
  getDashboardCoordinatorStartStatus: vi.fn(),
  previewDashboardCoordinatorStart: vi.fn(),
  readDashboardPrivateCoordinator: vi.fn(),
}));

const read = vi.mocked(readDashboardPrivateCoordinator);
const preview_start = vi.mocked(previewDashboardCoordinatorStart);
const confirm_start = vi.mocked(confirmDashboardCoordinatorStart);
const status = vi.mocked(getDashboardCoordinatorStartStatus);
const preview: DashboardCoordinatorStartPreview = {
  request_id: "saved-start", provider: "grok", tools_enabled: false, board_revision: 19,
  repository: "demo/export-tools", checkout_path: "/fixture/export-tools", branch: "dev",
  head: "1".repeat(40), base_ref: "refs/heads/dev", base_head: "2".repeat(40), dirty: false,
};
const coordinator = { coordinator_id: preview.request_id, provider: "grok", tools_enabled: false, status: "ready" } as const;
const first_message = "Plan the export changes from this project brief.";

function startStatus(value: DashboardCoordinatorStartStatus["status"], selection = preview): DashboardCoordinatorStartStatus {
  return { request_id: selection.request_id, preview: selection, status: value };
}

function Workspace({ connection_id = "original", board_revision = 19, member_name = "Maya" } = {}) {
  return <DashboardCoordinatorProvider connection_id={connection_id || undefined}>
    <DashboardCoordinatorSetup key={member_name} connection_id={connection_id || undefined} board_revision={board_revision} member_name={member_name} />
  </DashboardCoordinatorProvider>;
}

beforeEach(() => {
  vi.resetAllMocks();
  read.mockResolvedValue(null);
  preview_start.mockResolvedValue(preview);
});
afterEach(cleanup);

async function openPreview({ tools_enabled = false } = {}) {
  fireEvent.click(await screen.findByRole("button", { name: "Set up coordinator" }));
  fireEvent.change(screen.getByRole("textbox", { name: "Worktree path" }), { target: { value: preview.checkout_path } });
  fireEvent.change(screen.getByRole("textbox", { name: "Base ref" }), { target: { value: preview.base_ref } });
  fireEvent.change(screen.getByRole("textbox", { name: "Git remote (optional)" }), { target: { value: "origin" } });
  expect(screen.getByRole("checkbox", { name: "Allow scoped Dashboard tools" })).not.toBeChecked();
  if (tools_enabled) fireEvent.click(screen.getByRole("checkbox", { name: "Allow scoped Dashboard tools" }));
  fireEvent.click(screen.getByRole("button", { name: "Preview setup" }));
  return screen.findByRole("button", { name: "Start private coordinator" });
}

it("shows the exact worktree and chosen tool scope before confirming the first message", async () => {
  const granted = { ...preview, tools_enabled: true };
  preview_start.mockResolvedValue(granted);
  confirm_start.mockImplementation(async () => {
    read.mockResolvedValue({ ...coordinator, tools_enabled: true });
    return startStatus("ready", granted);
  });
  render(<Workspace />);
  const start = await openPreview({ tools_enabled: true });
  expect(preview_start).toHaveBeenCalledExactlyOnceWith("original", {
    provider: "grok", checkout_path: preview.checkout_path, base: preview.base_ref, remote: "origin", tools_enabled: true, board_revision: 19,
  });
  expect(screen.getByText(preview.repository!)).toBeInTheDocument();
  expect(screen.getByText(preview.head)).toBeInTheDocument();
  expect(screen.getByText("Scoped Dashboard tools")).toBeInTheDocument();
  expect(start).toBeDisabled();
  fireEvent.change(screen.getByRole("textbox", { name: "First message" }), { target: { value: first_message } });
  fireEvent.click(start);
  fireEvent.click(start);
  await screen.findByText("Private coordinator ready");
  await screen.findByText("Maya’s Grok Build coordinator · Ready");
  expect(confirm_start).toHaveBeenCalledExactlyOnceWith("original", { request_id: preview.request_id, first_message });
});

it("requires another preview when the board revision moves before confirmation", async () => {
  const rendered = render(<Workspace />);
  await openPreview();
  fireEvent.change(screen.getByRole("textbox", { name: "First message" }), { target: { value: first_message } });
  rendered.rerender(<Workspace board_revision={20} />);
  expect(screen.getByRole("button", { name: "Start private coordinator" })).toBeDisabled();
  expect(screen.getByText("The shared board changed. Preview the setup again before starting.")).toBeInTheDocument();
  expect(confirm_start).not.toHaveBeenCalled();
  fireEvent.click(screen.getByRole("button", { name: "Change setup" }));
  preview_start.mockResolvedValue({ ...preview, request_id: "next-preview", board_revision: 20 });
  fireEvent.click(screen.getByRole("button", { name: "Preview setup" }));
  expect(await screen.findByRole("button", { name: "Start private coordinator" })).toBeEnabled();
});

it("recovers a reserved startup on reopening without automatically sending a message", async () => {
  read.mockResolvedValue({ ...coordinator, status: "unavailable" });
  status.mockResolvedValue(startStatus("reserved"));
  confirm_start.mockResolvedValue(startStatus("pending"));
  render(<Workspace connection_id="reopened" board_revision={20} />);
  const input = await screen.findByRole("textbox", { name: "Original first message" });
  expect(input).toHaveValue("");
  expect(status).toHaveBeenCalledExactlyOnceWith("reopened", preview.request_id);
  expect(preview_start).not.toHaveBeenCalled();
  expect(confirm_start).not.toHaveBeenCalled();
  fireEvent.change(input, { target: { value: first_message } });
  fireEvent.click(screen.getByRole("button", { name: "Retry same start" }));
  await waitFor(() => expect(confirm_start).toHaveBeenCalledExactlyOnceWith("reopened", { request_id: preview.request_id, first_message }));
});

it("refreshes a CLI-created coordinator when its Viewer startup record is absent", async () => {
  read.mockResolvedValueOnce({ ...coordinator, status: "pending" }).mockResolvedValue(coordinator);
  status.mockResolvedValue(null);
  render(<Workspace />);
  await screen.findByText("Maya’s Grok Build coordinator · Ready");
  expect(status).toHaveBeenCalledExactlyOnceWith("original", preview.request_id);
  expect(confirm_start).not.toHaveBeenCalled();
});

it("checks an interrupted confirmation using the original ID before allowing a retry", async () => {
  confirm_start.mockRejectedValue("coordinator_unconfirmed");
  status.mockResolvedValue(startStatus("reserved"));
  render(<Workspace />);
  const start = await openPreview();
  fireEvent.change(screen.getByRole("textbox", { name: "First message" }), { target: { value: first_message } });
  fireEvent.click(start);
  const check = await screen.findByRole("button", { name: "Check startup status" });
  expect(screen.queryByRole("button", { name: "Retry same start" })).not.toBeInTheDocument();
  fireEvent.click(check);
  expect(await screen.findByRole("textbox", { name: "Original first message" })).toHaveValue(first_message);
  expect(status).toHaveBeenCalledExactlyOnceWith("original", preview.request_id);
  expect(confirm_start).toHaveBeenCalledTimes(1);
});

it("stops checking a pending startup when the local daemon build is incompatible", async () => {
  confirm_start.mockResolvedValue(startStatus("pending"));
  status.mockRejectedValue("coordinator_incompatible");
  render(<Workspace />);
  const start = await openPreview();
  fireEvent.change(screen.getByRole("textbox", { name: "First message" }), { target: { value: first_message } });
  vi.useFakeTimers();
  try {
    fireEvent.click(start);
    await act(async () => {});
    expect(screen.getByRole("button", { name: "Check startup status" })).toBeEnabled();

    await act(async () => { await vi.advanceTimersByTimeAsync(1500); });
    expect(screen.getByRole("alert")).toHaveTextContent("Install matching builds of Tokn Viewer and the local Tokn daemon");
    expect(screen.queryByRole("button", { name: "Check startup status" })).not.toBeInTheDocument();
    expect(screen.getByText(preview.head)).toBeInTheDocument();

    await act(async () => { await vi.advanceTimersByTimeAsync(6000); });
    expect(status).toHaveBeenCalledExactlyOnceWith("original", preview.request_id);
    expect(confirm_start).toHaveBeenCalledExactlyOnceWith("original", { request_id: preview.request_id, first_message });
  } finally {
    vi.useRealTimers();
  }
});

it("can preview again after the backend releases a stale setup before admission", async () => {
  confirm_start.mockRejectedValue("coordinator_start_changed");
  status.mockResolvedValue(null);
  render(<Workspace />);
  const start = await openPreview();
  fireEvent.change(screen.getByRole("textbox", { name: "First message" }), { target: { value: first_message } });
  fireEvent.click(start);
  await waitFor(() => expect(screen.getByRole("button", { name: "Change setup" })).toBeEnabled());
  fireEvent.click(screen.getByRole("button", { name: "Change setup" }));
  preview_start.mockResolvedValue({ ...preview, request_id: "new-checkout", head: "3".repeat(40) });
  fireEvent.click(await screen.findByRole("button", { name: "Preview setup" }));
  expect(await screen.findByText("3".repeat(40))).toBeInTheDocument();
  expect(status).toHaveBeenCalledExactlyOnceWith("original", preview.request_id);
  expect(confirm_start).toHaveBeenCalledTimes(1);
});

it("keeps delayed private setup details out of another teammate’s workspace", async () => {
  let finish!: (result: DashboardCoordinatorStartStatus) => void;
  confirm_start.mockImplementation(() => new Promise((resolve) => { finish = resolve; }));
  const rendered = render(<Workspace />);
  const start = await openPreview();
  fireEvent.change(screen.getByRole("textbox", { name: "First message" }), { target: { value: first_message } });
  fireEvent.click(start);
  rendered.rerender(<Workspace member_name="River" connection_id="other" />);
  await act(async () => finish(startStatus("ready")));
  await screen.findByRole("button", { name: "Set up coordinator" });
  expect(screen.queryByText(preview.checkout_path)).not.toBeInTheDocument();
  expect(screen.queryByDisplayValue(first_message)).not.toBeInTheDocument();
  expect(status).not.toHaveBeenCalled();
});
