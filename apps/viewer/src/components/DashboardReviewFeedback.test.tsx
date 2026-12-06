import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { getDashboardReviewFeedbackStatus, sendDashboardReviewFeedback } from "../lib/tauri";
import type { DashboardReviewFeedbackReceipt, DashboardSendReviewFeedbackRequest } from "../lib/types";
import { DashboardReviewFeedback, DashboardReviewFeedbackProvider } from "./DashboardReviewFeedback";

vi.mock("../lib/tauri", () => ({ getDashboardReviewFeedbackStatus: vi.fn(), sendDashboardReviewFeedback: vi.fn() }));

const send = vi.mocked(sendDashboardReviewFeedback);
const status = vi.mocked(getDashboardReviewFeedbackStatus);
const first_pin = { epoch: 1, base_sha: "a".repeat(40), head_sha: "b".repeat(40) };
const next_pin = { ...first_pin, epoch: 2, head_sha: "c".repeat(40) };
const scope = { project_id: "project", member_id: "reviewer" };

function receipt(intent: DashboardSendReviewFeedbackRequest, updates: Partial<DashboardReviewFeedbackReceipt> = {}): DashboardReviewFeedbackReceipt {
  return { ...intent.pin, job: intent.job, id: intent.request_id, route_to_worker: intent.route_to_worker,
    historical: false, delivery: "pending", ...updates };
}

function workspace({ connection_id = "first", pin = first_pin, member_id = scope.member_id, pending_feedback = 0,
  visible = true, may_send = true } = {}) {
  return <DashboardReviewFeedbackProvider>
    {visible && <DashboardReviewFeedback key={connection_id} connection_id={connection_id} scope={{ ...scope, member_id }}
      job="reviewed-worker" pin={pin} may_send={may_send} can_route pending_feedback={pending_feedback}
      on_connection_lost={vi.fn()} />}
  </DashboardReviewFeedbackProvider>;
}

function submit({ route = false } = {}) {
  fireEvent.change(screen.getByRole("textbox", { name: "Feedback for this revision" }), { target: { value: "Fix the export check" } });
  if (route) fireEvent.click(screen.getByRole("checkbox", { name: /Route to the original worker/ }));
  fireEvent.click(screen.getByRole("button", { name: "Send feedback" }));
}

beforeEach(() => vi.resetAllMocks());
afterEach(cleanup);

it("sends one opted-in note for the displayed commits and follows its delivery", async () => {
  send.mockImplementation(async (intent) => receipt(intent));
  const { rerender } = render(workspace());
  submit({ route: true });
  expect(await screen.findByText("Feedback queued")).toBeInTheDocument();
  expect(send).toHaveBeenCalledExactlyOnceWith({ connection_id: "first", job: "reviewed-worker", pin: first_pin,
    request_id: expect.any(String), note: "Fix the export check", route_to_worker: true });

  const intent = send.mock.calls[0]![0];
  status.mockResolvedValueOnce(receipt(intent, { delivery: "delivered" }));
  rerender(workspace({ pending_feedback: 1 }));
  expect(await screen.findByText("Delivered to the original worker")).toBeInTheDocument();
  expect(status).toHaveBeenCalledExactlyOnceWith({ connection_id: "first", job: intent.job, request_id: intent.request_id, pin: first_pin });
  expect(send).toHaveBeenCalledTimes(1);
});

it("recovers the same author and pin after a lost acknowledgement and a new head", async () => {
  send.mockRejectedValueOnce("unavailable");
  const { rerender } = render(workspace());
  submit();
  expect(await screen.findByRole("alert")).toHaveTextContent("Feedback could not be confirmed");
  expect(screen.queryByRole("button", { name: "Retry same feedback" })).not.toBeInTheDocument();
  const intent = send.mock.calls[0]![0];
  rerender(workspace({ visible: false }));
  rerender(workspace({ connection_id: "other", member_id: "witness", pin: next_pin }));
  expect(screen.queryByRole("alert")).not.toBeInTheDocument();
  expect(status).not.toHaveBeenCalled();

  status.mockResolvedValueOnce(receipt(intent, { historical: true, delivery: "delivered" }));
  rerender(workspace({ connection_id: "restored", pin: next_pin }));
  expect(await screen.findByText("Delivered to the original worker")).toBeInTheDocument();
  expect(screen.getByText(/Feedback for epoch 1/)).toHaveTextContent(first_pin.head_sha);
  expect(status).toHaveBeenCalledExactlyOnceWith({ connection_id: "restored", job: intent.job, request_id: intent.request_id, pin: first_pin });
  expect(send).toHaveBeenCalledTimes(1);
});

it("requires an exact status read before enabling a retry with the original intent", async () => {
  send.mockRejectedValueOnce("unavailable").mockImplementationOnce(async (intent) => receipt(intent));
  status.mockResolvedValueOnce(null);
  render(workspace());
  submit();
  await screen.findByRole("alert");
  fireEvent.click(screen.getByRole("button", { name: "Check feedback status" }));
  const retry = await screen.findByRole("button", { name: "Retry same feedback" });
  expect(send).toHaveBeenCalledTimes(1);
  fireEvent.click(retry);
  expect(await screen.findByText("Feedback queued")).toBeInTheDocument();
  expect(send.mock.calls).toEqual([[send.mock.calls[0]![0]], [send.mock.calls[0]![0]]]);
});

it("shows the retained revision without a composer or a fresh send", async () => {
  const { rerender } = render(workspace({ may_send: false }));
  expect(screen.queryByRole("button", { name: "Send feedback" })).not.toBeInTheDocument();
  send.mockImplementation(async (intent) => receipt(intent, { head_sha: next_pin.head_sha, delivery: "delivered" }));
  rerender(workspace());
  submit();
  expect(await screen.findByRole("alert")).toHaveTextContent("could not verify this feedback request");
  expect(screen.queryByText("Delivered to the original worker")).not.toBeInTheDocument();
  rerender(workspace({ may_send: false }));
  expect(screen.queryByRole("button", { name: "Send feedback" })).not.toBeInTheDocument();
  expect(send).toHaveBeenCalledTimes(1);
});

it("restores a note for editing after native input validation rejects it", async () => {
  send.mockRejectedValueOnce("invalid_feedback");
  render(workspace());
  submit();
  expect(await screen.findByRole("alert")).toHaveTextContent("using plain text");
  expect(screen.getByRole("textbox", { name: "Feedback for this revision" })).toHaveValue("Fix the export check");
  expect(screen.queryByRole("button", { name: "Retry same feedback" })).not.toBeInTheDocument();
  expect(status).not.toHaveBeenCalled();
});
