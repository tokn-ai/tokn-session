import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import {
  cancelDashboardCoordinatorConversationObservation, getDashboardCoordinatorTaskStatus, observeDashboardCoordinatorConversation,
  readDashboardCoordinatorInteractions,
  readDashboardPrivateCoordinator, respondDashboardCoordinatorInteraction, sendDashboardCoordinatorTask,
} from "../lib/tauri";
import type {
  DashboardCoordinatorConversation, DashboardCoordinatorConversationUpdate, DashboardCoordinatorConversationWatchRequest,
  DashboardCoordinatorTaskIntent, DashboardCoordinatorTaskReceipt, SessionInteractionsResponse,
} from "../lib/types";
import { DashboardCoordinatorProvider, DashboardTaskCoordinator } from "./DashboardTaskCoordinator";

vi.mock("../lib/tauri", () => ({
  cancelDashboardCoordinatorConversationObservation: vi.fn(),
  getDashboardCoordinatorTaskStatus: vi.fn(),
  observeDashboardCoordinatorConversation: vi.fn(),
  readDashboardCoordinatorInteractions: vi.fn(),
  readDashboardPrivateCoordinator: vi.fn(),
  respondDashboardCoordinatorInteraction: vi.fn(),
  sendDashboardCoordinatorTask: vi.fn(),
}));

vi.mock("../lib/transport", () => ({
  viewerStorageScope: () => "local",
  captureTransport: () => ({
    invoke: () => { throw new Error("Private conversations must use the Dashboard connection"); },
    on_close: () => () => {},
    listen: async () => () => {},
  }),
}));

const read = vi.mocked(readDashboardPrivateCoordinator);
const send = vi.mocked(sendDashboardCoordinatorTask);
const status = vi.mocked(getDashboardCoordinatorTaskStatus);
const observe = vi.mocked(observeDashboardCoordinatorConversation);
const cancel = vi.mocked(cancelDashboardCoordinatorConversationObservation);
const pending = vi.mocked(readDashboardCoordinatorInteractions);
const respond = vi.mocked(respondDashboardCoordinatorInteraction);
const ready = { coordinator_id: "owner-coordinator", provider: "grok", status: "ready", tools_enabled: true } as const;
const conversation: DashboardCoordinatorConversation = {
  coordinator_id: ready.coordinator_id,
  request_id: "managed-admission",
  session: { session_id: "private-native-session", provider: "grok", title: null, is_running: true },
  timeline: {
    events: [{
      event_key: "event-1", type: "message", timestamp: null, role: "user", title: "Input",
      summary: "Private export request", summary_truncated: false,
    }],
    has_earlier: false,
    total_events: 1,
  },
};
const permission: SessionInteractionsResponse = {
  session_key: ready.coordinator_id, runtime_id: "private-runtime", instance_id: "instance", interactions: [{
    interaction_id: "read-repo", kind: "permission", title: "Read repository", details: null,
    response_pending: false, questions: [], permission_decisions: ["allow_once", "deny"],
  }],
};

interface Watch {
  request: DashboardCoordinatorConversationWatchRequest;
  publish: (update: DashboardCoordinatorConversationUpdate) => void;
  close: () => void;
  reject: (error: string) => void;
}

const watches: Watch[] = [];

async function openConversation(): Promise<Watch> {
  const index = watches.length;
  fireEvent.click(await screen.findByRole("button", { name: "Open private conversation" }));
  return waitFor(() => {
    const watch = watches[index];
    expect(watch).toBeDefined();
    return watch;
  });
}

function publishSnapshot(watch: Watch, value: DashboardCoordinatorConversation | null = conversation, refresh_interactions = true) {
  act(() => watch.publish({ type: "snapshot", conversation: value, refresh_interactions }));
}

function receipt(intent: DashboardCoordinatorTaskIntent): DashboardCoordinatorTaskReceipt {
  return { coordinator_id: intent.coordinator_id, request_id: intent.request_id, status: "accepted" };
}

function Workspace({ connection_id = "original", member_id = "owner", task = "update-export", board_revision = 19 } = {}) {
  return <DashboardCoordinatorProvider connection_id={connection_id || undefined}><DashboardTaskCoordinator key={`${member_id}:${connection_id}:${task}`}
    project_id="fixture-project" member_id={member_id} member_name={member_id === "owner" ? "Maya" : "River"}
    task={task} board_revision={board_revision} connection_id={connection_id || undefined} /></DashboardCoordinatorProvider>;
}

beforeEach(() => {
  vi.resetAllMocks();
  watches.length = 0;
  read.mockResolvedValue(ready);
  pending.mockImplementation(async ({ coordinator_id }) => ({
    session_key: coordinator_id, runtime_id: null, instance_id: null, interactions: [],
  }));
  observe.mockImplementation((request, publish) => new Promise<void>((close, reject) => {
    watches.push({ request, publish, close, reject });
  }));
  cancel.mockImplementation(async ({ connection_id, watch_id }) => {
    watches.find(({ request }) => request.connection_id === connection_id && request.watch_id === watch_id)?.close();
  });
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

it("opens the exact conversation without session-list navigation and answers its own pending permission", async () => {
  const scope = { connection_id: "original", coordinator_id: ready.coordinator_id };
  pending.mockResolvedValue(permission);
  respond.mockImplementation(async (_, request) => {
    pending.mockResolvedValue({ session_key: ready.coordinator_id, runtime_id: "private-runtime", instance_id: "instance", interactions: [] });
    return { request_id: request.request_id, status: "accepted", message: "Accepted" };
  });

  render(<Workspace />);
  const watch = await openConversation();
  publishSnapshot(watch, null, false);
  expect(pending).not.toHaveBeenCalled();
  publishSnapshot(watch);
  await screen.findByText("Private export request");
  expect(observe).toHaveBeenCalledExactlyOnceWith({ ...scope, watch_id: watch.request.watch_id }, expect.any(Function));
  expect(pending).toHaveBeenCalledWith(scope);
  const allow = await screen.findByRole("button", { name: "Allow once" });
  await waitFor(() => expect(allow).toBeEnabled());
  fireEvent.click(allow);
  expect(respond).toHaveBeenCalledExactlyOnceWith(scope, {
    session_key: ready.coordinator_id, request_id: expect.any(String), runtime_id: "private-runtime",
    instance_id: "instance", interaction_id: "read-repo", response: { type: "permission", decision: "allow_once" },
  });
  await waitFor(() => expect(screen.queryByText("Read repository")).not.toBeInTheDocument());
  fireEvent.click(screen.getByRole("button", { name: "Close conversation" }));
  expect(screen.queryByText("Private export request")).not.toBeInTheDocument();
  expect(cancel).toHaveBeenCalledExactlyOnceWith({ connection_id: scope.connection_id, watch_id: watch.request.watch_id });
});

it("cancels the original observer before its first snapshot and ignores late private messages", async () => {
  const panel = render(<Workspace />);
  const original = await openConversation();
  await screen.findByText("Opening your private conversation…");

  read.mockResolvedValue({ ...ready, coordinator_id: "other-coordinator" });
  panel.rerender(<Workspace connection_id="other-connection" member_id="reviewer" />);
  expect(cancel).toHaveBeenCalledExactlyOnceWith({ connection_id: "original", watch_id: original.request.watch_id });
  const other = await openConversation();
  publishSnapshot(other, { ...conversation, coordinator_id: "other-coordinator", timeline: { ...conversation.timeline, events: [] } });
  await screen.findByText("No conversation activity yet.");
  publishSnapshot(original);
  expect(screen.queryByText("Private export request")).not.toBeInTheDocument();
  expect(readDashboardCoordinatorInteractions).not.toHaveBeenCalledWith({
    connection_id: "original", coordinator_id: ready.coordinator_id,
  });

  read.mockResolvedValue(ready);
  panel.rerender(<Workspace connection_id="reconnected" />);
  const reconnected = await openConversation();
  publishSnapshot(reconnected);
  await screen.findByText("Private export request");
  expect(reconnected.request).toMatchObject({ connection_id: "reconnected", coordinator_id: ready.coordinator_id });
  expect(reconnected.request.watch_id).not.toBe(original.request.watch_id);
});

it("keeps the last timeline while stale and requires fresh interaction data before showing controls", async () => {
  pending.mockResolvedValue(permission);
  render(<Workspace />);
  const watch = await openConversation();
  publishSnapshot(watch);
  expect(await screen.findByRole("button", { name: "Allow once" })).toBeEnabled();
  expect(pending).toHaveBeenCalledTimes(1);
  let finish!: (value: SessionInteractionsResponse) => void;
  pending.mockImplementationOnce(() => new Promise((resolve) => { finish = resolve; }));
  publishSnapshot(watch);
  expect(pending).toHaveBeenCalledTimes(2);
  act(() => watch.publish({ type: "stale" }));
  expect(screen.getByText("Private export request")).toBeInTheDocument();
  expect(screen.getByText("Waiting for the local coordinator to reconnect…")).toBeInTheDocument();
  expect(screen.queryByRole("button", { name: "Allow once" })).not.toBeInTheDocument();

  publishSnapshot(watch, null, false);
  expect(screen.getByText("Private export request")).toBeInTheDocument();
  publishSnapshot(watch, conversation, false);
  await act(async () => finish(permission));
  expect(screen.queryByRole("button", { name: "Allow once" })).not.toBeInTheDocument();
  expect(pending).toHaveBeenCalledTimes(2);
  publishSnapshot(watch);
  expect(await screen.findByRole("button", { name: "Allow once" })).toBeEnabled();
  expect(pending).toHaveBeenCalledTimes(3);
  expect(respond).not.toHaveBeenCalled();
});

it("waits for a previous observer to cancel when the new registration arrives early", async () => {
  observe.mockRejectedValueOnce("busy");
  render(<Workspace />);
  const watch = await openConversation();
  expect(observe).toHaveBeenCalledTimes(2);
  expect(observe.mock.calls[0][0]).toEqual(watch.request);
  publishSnapshot(watch, conversation, false);
  expect(await screen.findByText("Private export request")).toBeInTheDocument();
  expect(screen.queryByRole("alert")).not.toBeInTheDocument();
});

it("coalesces interaction refresh pulses while a scoped read is running", async () => {
  let finish!: (result: SessionInteractionsResponse) => void;
  pending.mockImplementationOnce(() => new Promise((resolve) => { finish = resolve; })).mockResolvedValue(permission);
  render(<Workspace />);
  const watch = await openConversation();
  publishSnapshot(watch);
  publishSnapshot(watch);
  publishSnapshot(watch);
  expect(pending).toHaveBeenCalledTimes(1);
  await act(async () => finish(permission));
  expect(await screen.findByRole("button", { name: "Allow once" })).toBeEnabled();
  expect(pending).toHaveBeenCalledTimes(2);
});

it("never replays an uncertain answer when the same native request returns after a stale update", async () => {
  pending.mockResolvedValue(permission);
  let lose_response!: (reason: Error) => void;
  respond.mockImplementationOnce(() => new Promise((_, reject) => { lose_response = reject; }));
  render(<Workspace />);
  const watch = await openConversation();
  publishSnapshot(watch);
  fireEvent.click(await screen.findByRole("button", { name: "Allow once" }));
  expect(respond).toHaveBeenCalledTimes(1);
  act(() => watch.publish({ type: "stale" }));
  await act(async () => lose_response(new Error("Response lost")));
  publishSnapshot(watch);
  await screen.findByText(/Response delivery is not confirmed/);
  expect(screen.getByRole("button", { name: "Allow once" })).toBeDisabled();

  const reads = pending.mock.calls.length;
  vi.useFakeTimers();
  try {
    fireEvent(window, new Event("focus"));
    await act(async () => { await vi.advanceTimersByTimeAsync(10_000); });
    expect(pending).toHaveBeenCalledTimes(reads);
    expect(respond).toHaveBeenCalledTimes(1);
  } finally {
    vi.useRealTimers();
  }
});

it("rejects an observer snapshot for a replacement admission", async () => {
  render(<Workspace />);
  const watch = await openConversation();
  publishSnapshot(watch, conversation, false);
  publishSnapshot(watch, { ...conversation, request_id: "different-admission" });
  expect(screen.getByRole("alert")).toHaveTextContent("Your private coordinator changed");
  expect(screen.queryByText("Private export request")).not.toBeInTheDocument();
  expect(pending).not.toHaveBeenCalled();
  expect(cancel).toHaveBeenCalledTimes(1);
});

it.each([
  ["coordinator_incompatible", "Install matching builds of Tokn Viewer and the local Tokn daemon"],
  ["access_revoked", "This profile no longer has access"],
  ["closed", "Reconnect to open your private conversation"],
  ["invalid_profile", "This Dashboard profile changed"],
])("clears private content on the terminal observer failure %s", async (code, message) => {
  render(<Workspace />);
  const watch = await openConversation();
  publishSnapshot(watch, conversation, false);
  expect(screen.getByText("Private export request")).toBeInTheDocument();
  await act(async () => watch.reject(code));
  expect(screen.getByRole("alert")).toHaveTextContent(message);
  expect(screen.queryByText("Private export request")).not.toBeInTheDocument();
  publishSnapshot(watch);
  expect(pending).not.toHaveBeenCalled();
  expect(cancel).toHaveBeenCalledTimes(1);
  expect(observe).toHaveBeenCalledTimes(1);
});

it("cancels the observer when checking interactions reports an incompatible build", async () => {
  pending.mockRejectedValue("coordinator_incompatible");
  render(<Workspace />);
  const watch = await openConversation();
  publishSnapshot(watch);
  expect(await screen.findByRole("alert")).toHaveTextContent("Install matching builds of Tokn Viewer and the local Tokn daemon");
  publishSnapshot(watch);
  expect(pending).toHaveBeenCalledTimes(1);
  expect(cancel).toHaveBeenCalledTimes(1);
});

it("keeps the original task request when delivery encounters an incompatible build", async () => {
  send.mockRejectedValue("coordinator_incompatible");
  const panel = render(<Workspace />);
  fireEvent.click(await writeOutcome());

  const diagnostic = "Install matching builds of Tokn Viewer and the local Tokn daemon";
  expect(await screen.findByRole("alert")).toHaveTextContent(diagnostic);
  expect(screen.getByRole("textbox", { name: "Outcome" })).toHaveValue("Trace the export failure and propose a fix.");
  expect(screen.getByRole("button", { name: "Send to coordinator" })).toBeDisabled();
  expect(screen.queryByText("The outcome was not sent")).not.toBeInTheDocument();

  panel.rerender(<Workspace connection_id="reconnected" />);
  await screen.findByText("Maya’s Grok Build coordinator");
  expect(screen.getByRole("alert")).toHaveTextContent(diagnostic);
  expect(screen.queryByRole("button", { name: "Check delivery status" })).not.toBeInTheDocument();
  expect(send).toHaveBeenCalledTimes(1);
  expect(status).not.toHaveBeenCalled();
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
  let finish!: (value: DashboardCoordinatorTaskReceipt) => void;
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
