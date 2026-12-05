import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { getSwarmCoordinatorTaskStatus, readSwarmPrivateCoordinator, sendSwarmCoordinatorTask } from "../lib/tauri";
import type { SwarmCoordinatorTaskIntent, SwarmCoordinatorTaskReceipt } from "../lib/types";
import { SwarmCoordinatorProvider, SwarmTaskCoordinator } from "./SwarmTaskCoordinator";

vi.mock("../lib/tauri", () => ({
  getSwarmCoordinatorTaskStatus: vi.fn(),
  readSwarmPrivateCoordinator: vi.fn(),
  sendSwarmCoordinatorTask: vi.fn(),
}));

const read = vi.mocked(readSwarmPrivateCoordinator);
const send = vi.mocked(sendSwarmCoordinatorTask);
const status = vi.mocked(getSwarmCoordinatorTaskStatus);
const ready = { coordinator_id: "owner-coordinator", provider: "grok", status: "ready", tools_enabled: true } as const;

function receipt(intent: SwarmCoordinatorTaskIntent): SwarmCoordinatorTaskReceipt {
  return { coordinator_id: intent.coordinator_id, request_id: intent.request_id, status: "accepted" };
}

function Workspace({ connection_id = "original", member_id = "owner", task = "update-export", board_revision = 19 } = {}) {
  return <SwarmCoordinatorProvider connection_id={connection_id || undefined}><SwarmTaskCoordinator key={`${member_id}:${connection_id}:${task}`}
    project_id="fixture-project" member_id={member_id} member_name={member_id === "owner" ? "Maya" : "River"}
    task={task} board_revision={board_revision} connection_id={connection_id || undefined} /></SwarmCoordinatorProvider>;
}

beforeEach(() => {
  vi.resetAllMocks();
  read.mockResolvedValue(ready);
});
afterEach(cleanup);

async function writeOutcome() {
  const input = await screen.findByRole("textbox", { name: "Outcome" });
  fireEvent.change(input, { target: { value: "Trace the export failure and propose a fix." } });
  return screen.getByRole("button", { name: "Send to coordinator" });
}

it("shows the private recipient and sends the exact displayed task once", async () => {
  send.mockImplementation(async (_, intent) => receipt(intent));
  render(<Workspace />);
  const button = await writeOutcome();
  expect(screen.getByText("Maya’s Grok Build coordinator")).toBeInTheDocument();
  expect(screen.getByText("update-export")).toBeInTheDocument();
  expect(screen.getByText("19")).toBeInTheDocument();
  fireEvent.click(button);
  fireEvent.click(button);
  await screen.findByText("Private coordinator accepted the outcome");
  expect(send).toHaveBeenCalledExactlyOnceWith("original", {
    coordinator_id: ready.coordinator_id, task: "update-export", board_revision: 19, request_id: expect.any(String),
    outcome: "Trace the export failure and propose a fix.",
  });
  expect(status).not.toHaveBeenCalled();
  expect(screen.getByRole("textbox", { name: "Outcome" })).toHaveValue("");
});

it("checks the original request after reconnect and board movement even if the target changed", async () => {
  send.mockRejectedValue("coordinator_unconfirmed");
  const panel = render(<Workspace />);
  fireEvent.click(await writeOutcome());
  await screen.findByText("Delivery is unconfirmed. Check the status of the original request.");
  const [, original] = send.mock.calls[0];

  panel.rerender(<Workspace connection_id="" />);
  expect(screen.getByText("Reconnect to send an outcome or check its delivery.")).toBeInTheDocument();
  expect(status).not.toHaveBeenCalled();

  read.mockResolvedValue({ ...ready, coordinator_id: "replacement-coordinator", provider: "opencode" });
  status.mockResolvedValue(receipt(original));
  panel.rerender(<Workspace connection_id="reconnected" task="follow-up" board_revision={22} />);
  await screen.findByText("Private coordinator accepted the outcome");
  expect(screen.getByText("Last request for update-export · Board revision 19")).toBeInTheDocument();
  expect(screen.getByText("Maya’s OpenCode coordinator")).toBeInTheDocument();
  expect(status).toHaveBeenCalledExactlyOnceWith({ connection_id: "reconnected",
    coordinator_id: original.coordinator_id, request_id: original.request_id });
  expect(send).toHaveBeenCalledTimes(1);
});

it("does not read or display an in-flight request after switching teammates", async () => {
  let finish!: (value: SwarmCoordinatorTaskReceipt) => void;
  send.mockImplementation(() => new Promise((resolve) => { finish = resolve; }));
  const panel = render(<Workspace />);
  fireEvent.click(await writeOutcome());
  await screen.findByText("Sending private outcome…");
  const [, original] = send.mock.calls[0];

  read.mockResolvedValue(null);
  panel.rerender(<Workspace connection_id="distinct" member_id="reviewer" />);
  await screen.findByText("Start a private coordinator for this profile to send an outcome.");
  await act(async () => finish(receipt(original)));
  expect(screen.queryByText(/Last request|accepted the outcome|Trace the export/)).not.toBeInTheDocument();
  expect(screen.queryByRole("textbox", { name: "Outcome" })).not.toBeInTheDocument();
  expect(status).not.toHaveBeenCalled();
});

it("preserves the local draft when freshly submitted against an old task revision", async () => {
  send.mockRejectedValueOnce("coordinator_task_changed").mockImplementation(async (_, intent) => receipt(intent));
  const panel = render(<Workspace />);
  fireEvent.click(await writeOutcome());
  await screen.findByText("The shared task or board revision changed. Review the current selection before sending again.");
  expect(screen.getByRole("textbox", { name: "Outcome" })).toHaveValue("Trace the export failure and propose a fix.");
  panel.rerender(<Workspace board_revision={20} />);
  fireEvent.click(screen.getByRole("button", { name: "Send to coordinator" }));
  await screen.findByText("Private coordinator accepted the outcome");
  expect(send.mock.calls.map(([, intent]) => intent.board_revision)).toEqual([19, 20]);
  expect(send.mock.calls[0][1].request_id).not.toBe(send.mock.calls[1][1].request_id);
});

it("keeps an unresolved attempt when the reply carries another request ID", async () => {
  send.mockImplementation(async (_, intent) => ({ ...receipt(intent), request_id: "other" }));
  status.mockResolvedValue(null);
  render(<Workspace />);
  fireEvent.click(await writeOutcome());
  const check = await screen.findByRole("button", { name: "Check delivery status" });
  expect(screen.getByRole("textbox", { name: "Outcome" })).toBeDisabled();
  fireEvent.click(check);
  await screen.findByText("No delivery record was found for this request.");
  await waitFor(() => expect(screen.getByRole("textbox", { name: "Outcome" })).toBeEnabled());
  expect(send).toHaveBeenCalledTimes(1);
});
