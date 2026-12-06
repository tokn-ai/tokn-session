import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { getSessionInputStatus, prepareSessionInputReceipt, lookupSessionInputReceipt, submitSessionInput } from "../lib/tauri";
import type { SessionInputStatus, SessionSummary, SubmitSessionInputResponse } from "../lib/types";
import { SessionComposer } from "./SessionComposer";
import { SessionInputWorkspace } from "../lib/sessionInputWorkspace";
import type { SessionControlController } from "../lib/useSessionControl";

vi.mock("../lib/tauri", () => ({ getSessionInputStatus: vi.fn(), prepareSessionInputReceipt: vi.fn(), lookupSessionInputReceipt: vi.fn(), submitSessionInput: vi.fn() }));

const SESSION: SessionSummary = {
  session_key: "codex:root", session_id: "root", parent_session_id: null,
  is_subagent: false, provider: "codex", title: "First session", preview: null,
  project: null, cwd: null, updated_at_ms: null, timestamp: null,
  agent_path: null, agent_nickname: null, agent_role: null, child_count: 0,
  message_count: null, event_count: null, history_status: null, has_unread: false,
};
const OTHER_SESSION = { ...SESSION, session_key: "codex:other", session_id: "other" };
const OWNED_PI = { ...SESSION, provider: "pi" as const, session_key: "pi:owned", session_id: "owned" };
const AVAILABLE: SessionInputStatus = { available: true, message: "", max_length: 16_384 };
const RESUMABLE: SessionInputStatus = { ...AVAILABLE, resume_required: true, message: "Pi will resume when you send a message." };

function deferred<T>() {
  let resolve!: (result: T) => void;
  let reject!: (error: Error) => void;
  const promise = new Promise<T>((yes, no) => { resolve = yes; reject = no; });
  return { promise, resolve, reject };
}

function textbox() { return screen.getByRole("textbox", { name: "Message this session" }); }
function draft(text: string) { fireEvent.change(textbox(), { target: { value: text } }); }
function send() { fireEvent.click(screen.getByRole("button", { name: "Send" })); }
async function ready() { await waitFor(() => expect(textbox()).toBeEnabled()); }

function control(revision: string, blocked = false): SessionControlController {
  return { owner: "one", provider: "codex", status: { session_key: SESSION.session_key, provider: "codex", transport: "rpc", can_select: true, can_cancel: true,
    available: true, message: "", runtime_id: "runtime", instance_id: "instance" }, checking: false, changing: blocked,
    stopping: false, error: null, notice: null, revision, binding_key: null, enabled: true, blocked,
    choose: vi.fn(), cancel: vi.fn(), refresh: vi.fn() };
}

it("blocks Send during route changes, preserves text, and ignores an old-route availability reply", async () => {
  const older = deferred<SessionInputStatus>();
  const view = render(<SessionComposer session={SESSION} control={control("rpc")} />);
  await ready();
  draft("Keep my message");
  vi.mocked(getSessionInputStatus).mockReturnValueOnce(older.promise);
  view.rerender(<SessionComposer session={SESSION} control={control("rpc")} input_refresh_key={1} />);
  view.rerender(<SessionComposer session={SESSION} control={control("switching", true)} input_refresh_key={1} />);
  expect(textbox()).toBeDisabled();
  vi.mocked(getSessionInputStatus).mockResolvedValueOnce({ ...AVAILABLE, available: false, message: "Desktop session unavailable" });
  view.rerender(<SessionComposer session={SESSION} control={control("desktop")} input_refresh_key={1} />);
  await screen.findByText("Desktop session unavailable");
  await act(async () => older.resolve(AVAILABLE));
  expect(textbox()).toBeDisabled();
  expect(textbox()).toHaveValue("Keep my message");
  expect(screen.getByRole("button", { name: "Send" })).toBeDisabled();
  expect(submitSessionInput).not.toHaveBeenCalled();
});

it("refreshes session control after the first accepted RPC activation", async () => {
  const route = control("rpc");
  render(<SessionComposer session={SESSION} control={route} />);
  await ready();
  draft("Start this RPC session");
  send();
  await waitFor(() => expect(route.refresh).toHaveBeenCalledTimes(1));
  expect(submitSessionInput).toHaveBeenCalledTimes(1);
});

it("folds the reason, retry and connection in one read-only control and keeps Stop visible during a run", async () => {
  vi.mocked(getSessionInputStatus).mockResolvedValue({ ...AVAILABLE, available: false, message: "Input unavailable." });
  const route = control("rpc");
  const view = render(<SessionComposer session={SESSION} control={route} />);
  const disclosure = await screen.findByRole("button", { name: "Read-only session" });
  expect(disclosure).toHaveAttribute("aria-expanded", "false");
  expect(screen.getByText("Input unavailable.")).not.toBeVisible();
  expect(screen.queryByRole("button", { name: "Retry availability" })).toBeNull();
  fireEvent.click(disclosure);
  expect(disclosure).toHaveAttribute("aria-expanded", "true");
  expect(screen.getByText("Input unavailable.")).toBeVisible();
  expect(screen.getByRole("button", { name: "Retry availability" })).toBeVisible();
  expect(screen.getByRole("combobox", { name: "Codex connection" })).toBeVisible();
  fireEvent.click(disclosure);
  view.rerender(<SessionComposer session={{ ...SESSION, is_running: true }} control={route} />);
  expect(screen.getByRole("button", { name: "Stop" })).toBeVisible();
  expect(disclosure).toHaveAttribute("aria-expanded", "false");
});

it.each(["input", "control"])("merges the Desktop refusal and preserves the retry while the %s check finishes first", async (first) => {
  const message = "Codex Desktop's local control endpoint refused the connection.";
  const desktop = control("desktop");
  const route = { ...desktop, status: { ...desktop.status!, transport: "desktop" as const, available: false, message } };
  const recheck = deferred<void>();
  vi.mocked(route.refresh).mockReturnValue(recheck.promise);
  const availability = deferred<SessionInputStatus>();
  vi.mocked(getSessionInputStatus).mockResolvedValueOnce({ ...AVAILABLE, available: false, message }).mockReturnValueOnce(availability.promise);
  const view = render(<SessionComposer session={SESSION} control={route} />);
  fireEvent.click(await screen.findByRole("button", { name: "Read-only session" }));
  expect(screen.getByText(message)).toBeVisible();
  expect(screen.getByRole("combobox", { name: "Codex connection" })).toHaveValue("desktop");
  const retry = screen.getByRole("button", { name: /retry/i });
  expect(retry).toHaveAccessibleName("Retry connection");
  retry.focus();
  fireEvent.click(retry);
  const finishControl = () => act(async () => {
    view.rerender(<SessionComposer session={SESSION} control={{ ...route, status: { ...route.status, available: true, message: "" } }} />);
    recheck.resolve();
  });
  const finishInput = () => act(async () => availability.resolve(AVAILABLE));
  await (first === "control" ? finishControl() : finishInput());
  expect(screen.getByRole("button", { name: /retry/i })).toBe(retry);
  expect(retry).toHaveAttribute("aria-disabled", "true");
  expect(retry).toHaveFocus();
  expect(screen.getByText("Checking message availability…")).toBeVisible();
  expect(screen.queryByText(message)).toBeNull();
  fireEvent.click(retry);
  expect(route.refresh).toHaveBeenCalledExactlyOnceWith(true);
  expect(getSessionInputStatus).toHaveBeenCalledTimes(2);
  expect(route.choose).not.toHaveBeenCalled();
  expect(submitSessionInput).not.toHaveBeenCalled();
  await (first === "control" ? finishInput() : finishControl());
  await ready();
  expect(textbox()).toHaveFocus();
});

it("unlocks the shared retry when the Desktop endpoint remains missing and a companion check rejects", async () => {
  const message = "Codex Desktop's local control endpoint is missing.";
  const desktop = control("desktop");
  const route = { ...desktop, status: { ...desktop.status!, transport: "desktop" as const, available: false, message } };
  vi.mocked(route.refresh).mockRejectedValueOnce(new Error("Connection interrupted"));
  vi.mocked(getSessionInputStatus).mockResolvedValue({ ...AVAILABLE, available: false, message });
  render(<SessionComposer session={SESSION} control={route} />);
  fireEvent.click(await screen.findByRole("button", { name: "Read-only session" }));
  const retry = screen.getByRole("button", { name: "Retry connection" });
  retry.focus();
  fireEvent.click(retry);
  await waitFor(() => expect(retry).not.toHaveAttribute("aria-disabled"));
  expect(retry).toHaveFocus();
  expect(screen.getByText(message)).toBeVisible();
  expect(getSessionInputStatus).toHaveBeenCalledTimes(2);
});

it.each(["different reason", "control error", "control notice", "RPC route"])("keeps separate retry actions for %s", async (scenario) => {
  const desktop = control("desktop");
  const reason = "Input is unavailable.";
  const separate = "Control could not be verified.";
  const route = { ...desktop, status: { ...desktop.status!, available: false,
    transport: scenario === "RPC route" ? "rpc" as const : "desktop" as const,
    message: scenario === "different reason" ? separate : reason },
    error: scenario === "control error" ? separate : null, notice: scenario === "control notice" ? separate : null };
  vi.mocked(getSessionInputStatus).mockResolvedValue({ ...AVAILABLE, available: false, message: reason });
  render(<SessionComposer session={SESSION} control={route} />);
  fireEvent.click(await screen.findByRole("button", { name: "Read-only session" }));
  expect(screen.getByRole("button", { name: "Retry availability" })).toBeEnabled();
  expect(screen.getByRole("button", { name: "Retry control" })).toBeEnabled();
  expect(screen.getAllByText(reason)[0]).toBeVisible();
  if (scenario !== "RPC route") expect(screen.getByText(separate)).toBeVisible();
});

it("keeps a control failure actionable beside a collapsed status and resets disclosure when switching sessions", async () => {
  vi.mocked(getSessionInputStatus).mockResolvedValue({ ...AVAILABLE, available: false, message: "Recorded history." });
  const route = { ...control("rpc"), error: "Live control disconnected" };
  const view = render(<SessionComposer session={SESSION} control={route} />);
  const disclosure = await screen.findByRole("button", { name: "Read-only session" });
  expect(screen.getByText("Live control disconnected")).toBeVisible();
  fireEvent.click(screen.getByRole("button", { name: "Retry control" }));
  expect(route.refresh).toHaveBeenCalledOnce();
  fireEvent.click(disclosure);
  view.rerender(<SessionComposer session={OTHER_SESSION} />);
  expect(await screen.findByRole("button", { name: "Read-only session" })).toHaveAttribute("aria-expanded", "false");
  expect(screen.getByText("Recorded history.")).not.toBeVisible();
});

it("does not advertise a pending availability check while a failed connection blocks input", async () => {
  const route = { ...control("rpc", true), status: null, changing: false, error: "Could not reach the session." };
  render(<SessionComposer session={SESSION} control={route} />);
  expect(screen.getByText("Could not reach the session.")).toBeVisible();
  expect(screen.getByRole("button", { name: "Retry control" })).toBeEnabled();
  expect(screen.queryByText("Checking message availability…")).toBeNull();
  expect(screen.queryByRole("textbox")).toBeNull();
  expect(getSessionInputStatus).not.toHaveBeenCalled();
});

beforeEach(() => {
  vi.resetAllMocks();
  vi.mocked(prepareSessionInputReceipt).mockImplementation(async ({ session_key, request_id }) => ({ session_key, request_id, fingerprint: Array(32).fill(5) }));
  vi.mocked(lookupSessionInputReceipt).mockImplementation(async ({ request_id }) => ({ request_id, status: "unknown", message: "" }));
  vi.mocked(getSessionInputStatus).mockResolvedValue(AVAILABLE);
  vi.mocked(submitSessionInput).mockImplementation(async (request) => ({
    request_id: request.request_id, status: "accepted", message: "Message sent.",
  }));
});
afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
});

describe("SessionComposer", () => {
  it("submits a Qoder prompt without advertising strict start, guidance or queue controls", async () => {
    vi.mocked(getSessionInputStatus).mockResolvedValue({ ...AVAILABLE,
      message: "Send submits a prompt; Qoder controls how it is scheduled." });
    render(<SessionComposer session={{ ...SESSION, provider: "qoder" }} />);
    await ready();
    expect(screen.queryByRole("button", { name: "Guide" })).not.toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "Queue" })).not.toBeInTheDocument();
    expect(screen.getByText(/Qoder controls how it is scheduled/)).toBeVisible();
    draft("Continue this work");
    send();
    await waitFor(() => expect(submitSessionInput).toHaveBeenCalledTimes(1));
    expect(vi.mocked(submitSessionInput).mock.calls[0][0].delivery).toBeUndefined();
  });

  it("identifies ZCode while resuming its first RPC message", async () => {
    vi.mocked(getSessionInputStatus).mockResolvedValue({ ...RESUMABLE, message: "ZCode will resume on Send." });
    const pending = deferred<SubmitSessionInputResponse>();
    vi.mocked(submitSessionInput).mockReturnValue(pending.promise);
    render(<SessionComposer session={{ ...SESSION, provider: "zcode" }} />);
    await ready();
    draft("Resume this task");
    send();
    expect(screen.getByRole("button", { name: "Resuming ZCode…" })).toBeDisabled();
    expect(screen.getByText("Resuming ZCode and sending your message…")).toBeVisible();
    await waitFor(() => expect(submitSessionInput).toHaveBeenCalledOnce());
    const request = vi.mocked(submitSessionInput).mock.calls[0][0];
    await act(async () => pending.resolve({ request_id: request.request_id, status: "accepted", message: "Message sent." }));
  });

  it("edits saved owned Pi history and resumes through one Send request", async () => {
    vi.mocked(getSessionInputStatus).mockResolvedValue(RESUMABLE);
    const pending = deferred<SubmitSessionInputResponse>();
    vi.mocked(submitSessionInput).mockReturnValue(pending.promise);
    const onAccepted = vi.fn();
    render(<SessionComposer session={OWNED_PI} on_accepted={onAccepted} />);
    await ready();
    expect(textbox()).not.toHaveAttribute("placeholder", "Read-only session");
    expect(submitSessionInput).not.toHaveBeenCalled();
    draft("Continue after restart\nKeep the context");
    const form = screen.getByRole("form");
    act(() => { fireEvent.submit(form); fireEvent.submit(form); });
    await waitFor(() => expect(submitSessionInput).toHaveBeenCalledExactlyOnceWith({
      session_key: OWNED_PI.session_key, request_id: expect.any(String), text: "Continue after restart\nKeep the context",
    }, expect.any(Function)));
    expect(screen.getByRole("button", { name: "Resuming Pi…" })).toBeDisabled();
    expect(screen.getByText("Resuming Pi and sending your message…")).toBeInTheDocument();
    expect(textbox()).toHaveValue("Continue after restart\nKeep the context");
    expect(textbox()).toBeDisabled();
    const request = vi.mocked(submitSessionInput).mock.calls[0][0];
    await act(async () => pending.resolve({ request_id: request.request_id, status: "accepted", message: "Pi accepted the message." }));
    expect(onAccepted).toHaveBeenCalledExactlyOnceWith(OWNED_PI.session_key);
    expect(textbox()).toHaveValue("");
    expect(textbox()).toBeEnabled();
    draft("A follow-up message");
    vi.mocked(submitSessionInput).mockReturnValue(new Promise(() => {}));
    send();
    expect(screen.getByRole("button", { name: "Sending…" })).toBeDisabled();
    expect(screen.queryByText("Resuming Pi and sending your message…")).not.toBeInTheDocument();
  });

  it("keeps a failed automatic resume editable without replaying its draft", async () => {
    vi.mocked(getSessionInputStatus).mockResolvedValue(RESUMABLE);
    vi.mocked(submitSessionInput).mockImplementation(async (request) => ({
      request_id: request.request_id, status: "not_sent", message: "Pi did not become ready. Try again.",
    }));
    render(<SessionComposer session={OWNED_PI} />);
    await ready();
    draft("Keep this message");
    send();
    await screen.findByText("Pi did not become ready. Try again.");
    await ready();
    expect(textbox()).toHaveValue("Keep this message");
    expect(textbox()).toBeEnabled();
    expect(screen.getByRole("button", { name: "Send" })).toBeEnabled();
    expect(submitSessionInput).toHaveBeenCalledOnce();
    expect(screen.queryByRole("button", { name: "Check delivery" })).not.toBeInTheDocument();
  });

  it("gates a preserved draft when automatic resume loses its process lease", async () => {
    vi.mocked(getSessionInputStatus).mockResolvedValueOnce(RESUMABLE)
      .mockResolvedValue({ ...AVAILABLE, available: false, message: "Another viewer owns this Pi session." });
    vi.mocked(submitSessionInput).mockImplementation(async (request) => ({
      request_id: request.request_id, status: "not_sent", message: "Pi could not resume.",
    }));
    render(<SessionComposer session={OWNED_PI} />);
    await ready();
    draft("Keep the original message");
    send();
    await waitFor(() => expect(screen.getByRole("button", { name: "Retry availability" })).toBeEnabled());
    expect(textbox()).toHaveValue("Keep the original message");
    expect(textbox()).toBeDisabled();
    expect(screen.getByRole("button", { name: "Send" })).toBeDisabled();
    expect(submitSessionInput).toHaveBeenCalledOnce();
    expect(getSessionInputStatus).toHaveBeenCalledTimes(2);
  });

  it("preserves a possibly delivered resume message until explicit editing", async () => {
    vi.mocked(getSessionInputStatus).mockResolvedValue(RESUMABLE);
    vi.mocked(submitSessionInput).mockRejectedValue(new Error("Connection lost during resume"));
    render(<SessionComposer session={OWNED_PI} />);
    await ready();
    draft("Check before resending");
    send();
    await screen.findByText("Delivery not confirmed. Check delivery before sending again. Reason: Connection lost during resume");
    expect(textbox()).toHaveValue("Check before resending");
    expect(textbox()).toBeDisabled();
    expect(submitSessionInput).toHaveBeenCalledOnce();
    expect(screen.getByRole("button", { name: "Check delivery" })).toBeEnabled();
  });

  it.each([
    "This Pi history is not viewer-owned.",
    "Project session input is unavailable on this remote connection.",
    "External reader connections are read-only.",
    "Another viewer owns this Pi session.",
  ])("keeps unavailable Pi input gated: %s", async (message) => {
    // Availability is authoritative even if an incompatible host includes
    // the additive resume hint alongside an unavailable result.
    vi.mocked(getSessionInputStatus).mockResolvedValue({ ...RESUMABLE, available: false, message });
    render(<SessionComposer session={OWNED_PI} />);
    await screen.findByText(message);
    expect(screen.getByRole("button", { name: "Read-only session" })).toHaveAttribute("aria-expanded", "false");
    expect(screen.queryByRole("textbox")).not.toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "Send" })).not.toBeInTheDocument();
    fireEvent.submit(screen.getByRole("form"));
    expect(submitSessionInput).not.toHaveBeenCalled();
  });

  it("refreshes availability after an explicit Pi resume without losing a draft", async () => {
    const pi = { ...SESSION, provider: "pi" as const, session_key: "pi:owned" };
    const { rerender } = render(<SessionComposer session={pi} input_refresh_key={0} />);
    await ready();
    draft("Continue the task");
    vi.mocked(getSessionInputStatus).mockResolvedValueOnce({ ...AVAILABLE, available: false, message: "Pi stopped" });
    rerender(<SessionComposer session={pi} input_refresh_key={1} />);
    await screen.findByText("Pi stopped");
    expect(textbox()).toBeDisabled();
    rerender(<SessionComposer session={pi} input_refresh_key={2} />);
    await ready();
    expect(textbox()).toHaveValue("Continue the task");
    expect(submitSessionInput).not.toHaveBeenCalled();
  });
  it("shows no input and makes no availability request without a selected session", () => {
    render(<SessionComposer session={null} />);
    expect(screen.queryByRole("textbox")).not.toBeInTheDocument();
    expect(getSessionInputStatus).not.toHaveBeenCalled();
  });

  it("waits for availability and explains an unsupported session with an explicit retry", async () => {
    const availability = deferred<SessionInputStatus>();
    vi.mocked(getSessionInputStatus).mockReturnValueOnce(availability.promise);
    render(<SessionComposer session={SESSION} />);
    expect(textbox()).toBeDisabled();
    expect(screen.getByText("Checking message availability…")).toBeInTheDocument();
    await act(async () => availability.resolve({ ...AVAILABLE, available: false, message: "Open this session in Codex App first." }));
    expect(screen.queryByRole("textbox")).not.toBeInTheDocument();
    expect(screen.getByText("Open this session in Codex App first.")).not.toBeVisible();
    fireEvent.click(screen.getByRole("button", { name: "Read-only session" }));
    expect(screen.getByText("Open this session in Codex App first.")).toBeVisible();
    const retry = screen.getByRole("button", { name: "Retry availability" });
    retry.focus();
    fireEvent.click(retry);
    await ready();
    expect(textbox()).toHaveFocus();
    expect(getSessionInputStatus).toHaveBeenLastCalledWith({ session_key: SESSION.session_key });
    expect(submitSessionInput).not.toHaveBeenCalled();
  });

  it("handles an older or disconnected server without enabling sends", async () => {
    vi.mocked(getSessionInputStatus).mockRejectedValueOnce(new Error("Unknown command"))
      .mockResolvedValue({ ...AVAILABLE, available: false, message: "Only saved history is available." });
    render(<SessionComposer session={SESSION} />);
    expect(await screen.findByText("Couldn’t check message availability")).toBeVisible();
    expect(screen.getByText("Message input is unavailable on this connection. Retry to check availability. Reason: Unknown command")).toBeVisible();
    expect(screen.queryByRole("textbox")).not.toBeInTheDocument();
    const retry = screen.getByRole("button", { name: "Retry availability" });
    retry.focus();
    fireEvent.click(retry);
    expect(await screen.findByRole("button", { name: "Read-only session" })).toHaveAttribute("aria-expanded", "true");
    expect(screen.getByText("Only saved history is available.")).toBeVisible();
    expect(retry).toHaveFocus();
  });

  it("rejects blank drafts and submits multiline text exactly, clearing it only after acceptance", async () => {
    const pending = deferred<SubmitSessionInputResponse>();
    vi.mocked(submitSessionInput).mockReturnValue(pending.promise);
    render(<SessionComposer session={SESSION} />);
    await ready();
    draft(" \n  ");
    expect(screen.getByRole("button", { name: "Send" })).toBeDisabled();
    draft("  First line\n第二行  ");
    send();
    await waitFor(() => expect(submitSessionInput).toHaveBeenCalledExactlyOnceWith({
      session_key: SESSION.session_key, request_id: expect.any(String), text: "  First line\n第二行  ",
    }, expect.any(Function)));
    expect(textbox()).toHaveValue("  First line\n第二行  ");
    expect(textbox()).toBeDisabled();
    expect(screen.getByRole("button", { name: "Sending…" })).toBeDisabled();
    await act(async () => pending.resolve({ request_id: vi.mocked(submitSessionInput).mock.calls[0][0].request_id, status: "accepted", message: "Message sent." }));
    expect(textbox()).toHaveValue("");
    expect(screen.getByText("Message sent.")).toBeInTheDocument();
  });

  it("counts Unicode characters, preserves an over-limit draft, and disables submission", async () => {
    vi.mocked(getSessionInputStatus).mockResolvedValue({ ...AVAILABLE, max_length: 3 });
    render(<SessionComposer session={SESSION} />);
    await ready();
    draft("你好🙂");
    expect(screen.getByRole("button", { name: "Send" })).toBeEnabled();
    draft("你好🙂!");
    expect(textbox()).toHaveValue("你好🙂!");
    expect(textbox()).toHaveAttribute("aria-invalid", "true");
    expect(screen.getByText("4 / 3 characters")).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Send" })).toBeDisabled();
    fireEvent.keyDown(textbox(), { key: "Enter", ctrlKey: true });
    expect(submitSessionInput).not.toHaveBeenCalled();
  });

  it.each(["ctrlKey", "metaKey"])("sends with %s + Enter but leaves Enter and composing keystrokes alone", async (modifier) => {
    render(<SessionComposer session={SESSION} />);
    await ready();
    draft("Message");
    fireEvent.keyDown(textbox(), { key: "Enter" });
    fireEvent.keyDown(textbox(), { key: "Enter", [modifier]: true, isComposing: true });
    fireEvent.keyDown(textbox(), { key: "Enter", [modifier]: true, keyCode: 229 });
    expect(submitSessionInput).not.toHaveBeenCalled();
    await act(async () => fireEvent.keyDown(textbox(), { key: "Enter", [modifier]: true }));
    await waitFor(() => expect(submitSessionInput).toHaveBeenCalledOnce());
  });

  it("prevents duplicate form submissions before rendering the sending state", async () => {
    vi.mocked(submitSessionInput).mockReturnValue(new Promise(() => {}));
    render(<SessionComposer session={SESSION} />);
    await ready();
    draft("Only once");
    const form = screen.getByRole("form");
    act(() => { fireEvent.submit(form); fireEvent.submit(form); });
    expect(prepareSessionInputReceipt).toHaveBeenCalledOnce();
    await waitFor(() => expect(submitSessionInput).toHaveBeenCalledOnce());
  });

  it("retains session drafts and scopes a completed send to its original target", async () => {
    const pending = deferred<SubmitSessionInputResponse>();
    vi.mocked(submitSessionInput).mockReturnValue(pending.promise);
    const view = render(<SessionComposer session={SESSION} />);
    await ready();
    draft("First session draft");
    view.rerender(<SessionComposer session={OTHER_SESSION} />);
    await ready();
    draft("Other session draft");
    view.rerender(<SessionComposer session={SESSION} />);
    await ready();
    expect(textbox()).toHaveValue("First session draft");
    send();
    view.rerender(<SessionComposer session={OTHER_SESSION} />);
    await ready();
    const request = vi.mocked(submitSessionInput).mock.calls[0][0];
    expect(request.session_key).toBe(SESSION.session_key);
    await act(async () => pending.resolve({ request_id: request.request_id, status: "accepted", message: "Message sent." }));
    expect(textbox()).toHaveValue("Other session draft");
    expect(screen.queryByText("Message sent.")).not.toBeInTheDocument();
    view.rerender(<SessionComposer session={SESSION} />);
    await ready();
    expect(textbox()).toHaveValue("");
    expect(screen.getByText("Message sent.")).toBeInTheDocument();
  });

  it.each(["unknown", "pending", "network", "mismatched"])("checks an unconfirmed %s result and keeps the draft locked without replay", async (status) => {
    vi.mocked(submitSessionInput).mockImplementation(async (request) => {
      if (status === "network") throw new Error("Connection lost");
      return { request_id: status === "mismatched" ? "different-request" : request.request_id,
        status: status === "mismatched" ? "accepted" : status as "unknown" | "pending", message: "" };
    });
    render(<SessionComposer session={SESSION} />);
    await ready();
    draft("Possibly sent");
    send();
    const notice = await screen.findByText(/^Delivery not confirmed\. Check delivery before sending again\./);
    if (status === "network") expect(notice).toHaveTextContent("Reason: Connection lost");
    if (status === "mismatched") expect(notice).toHaveTextContent("Reason: The server response did not match this message.");
    expect(textbox()).toHaveValue("Possibly sent");
    expect(textbox()).toBeDisabled();
    fireEvent.submit(screen.getByRole("form"));
    expect(submitSessionInput).toHaveBeenCalledOnce();
    const [{ session_key, request_id }] = vi.mocked(submitSessionInput).mock.calls[0];
    const check = await screen.findByRole("button", { name: "Check delivery" });
    expect(lookupSessionInputReceipt).toHaveBeenCalledExactlyOnceWith({
      session_key, request_id, fingerprint: Array(32).fill(5),
    }, expect.any(Function));
    await act(async () => fireEvent.click(check));
    expect(lookupSessionInputReceipt).toHaveBeenCalledTimes(2);
    expect(textbox()).toBeDisabled();
    expect(submitSessionInput).toHaveBeenCalledOnce();
  });

  it("clears the original draft when a lost response is recovered as accepted", async () => {
    vi.mocked(submitSessionInput).mockRejectedValue(new Error("Connection lost"));
    vi.mocked(lookupSessionInputReceipt).mockImplementation(async ({ request_id }) => ({
      request_id, status: "accepted", message: "Message sent.",
    }));
    const onAccepted = vi.fn();
    render(<SessionComposer session={SESSION} on_accepted={onAccepted} />);
    await ready();
    draft("Only once");
    send();
    expect(await screen.findByText("Message sent.")).toBeInTheDocument();
    expect(textbox()).toHaveValue("");
    expect(submitSessionInput).toHaveBeenCalledOnce();
    expect(lookupSessionInputReceipt).toHaveBeenCalledOnce();
    expect(onAccepted).toHaveBeenCalledExactlyOnceWith(SESSION.session_key);
  });

  it("keeps the draft editable if receipt preparation fails before sending", async () => {
    vi.mocked(prepareSessionInputReceipt).mockRejectedValue(new Error("Daemon unavailable"));
    render(<SessionComposer session={SESSION} />);
    await ready();
    draft("Safe draft");
    send();
    await screen.findByText(/Message was not sent\. Could not prepare delivery/);
    expect(textbox()).toHaveValue("Safe draft");
    expect(textbox()).toBeEnabled();
    expect(submitSessionInput).not.toHaveBeenCalled();
    expect(lookupSessionInputReceipt).not.toHaveBeenCalled();
  });

  it("explains that an older Viewer server needs updating without sending the draft", async () => {
    vi.mocked(prepareSessionInputReceipt).mockRejectedValue(new Error("Unknown viewer command"));
    render(<SessionComposer session={SESSION} />);
    await ready();
    draft("Preserve this message");
    send();
    await screen.findByText(/Update Tokn on the selected machine/);
    expect(textbox()).toHaveValue("Preserve this message");
    expect(textbox()).toBeEnabled();
    expect(submitSessionInput).not.toHaveBeenCalled();
  });

  it("allows explicitly editing an unresolved draft and ignores its late receipt after dismissal", async () => {
    const lookup = deferred<SubmitSessionInputResponse>();
    vi.mocked(submitSessionInput).mockRejectedValueOnce(new Error("Connection lost"));
    vi.mocked(lookupSessionInputReceipt).mockReturnValueOnce(lookup.promise);
    render(<SessionComposer session={SESSION} />);
    await ready();
    draft("Possibly sent");
    send();
    const edit = await screen.findByRole("button", { name: "Edit draft" });
    expect(textbox()).toBeDisabled();
    fireEvent.click(edit);
    expect(textbox()).toHaveValue("Possibly sent");
    expect(textbox()).toBeEnabled();
    expect(screen.getByText(/The previous message may still be delivered/)).toBeInTheDocument();
    expect(submitSessionInput).toHaveBeenCalledOnce();

    const first = vi.mocked(submitSessionInput).mock.calls[0][0];
    draft("Explicitly revised message");
    await act(async () => lookup.resolve({ request_id: first.request_id, status: "accepted", message: "" }));
    expect(textbox()).toHaveValue("Explicitly revised message");
    send();
    await waitFor(() => expect(submitSessionInput).toHaveBeenCalledTimes(2));
    const second = vi.mocked(submitSessionInput).mock.calls[1][0];
    expect(second.text).toBe("Explicitly revised message");
    expect(second.request_id).not.toBe(first.request_id);
  });

  it.each(["unknown", "pending"] as const)("preserves backend diagnostics for %s delivery", async (status) => {
    vi.mocked(submitSessionInput).mockImplementation(async (request) => ({
      request_id: request.request_id, status, message: "Codex did not acknowledge the message before the connection closed.",
    }));
    render(<SessionComposer session={SESSION} />);
    await ready();
    draft("Keep this draft");
    send();
    await screen.findByText("Delivery not confirmed. Check delivery before sending again. Reason: Codex did not acknowledge the message before the connection closed.");
    expect(textbox()).toHaveValue("Keep this draft");
    expect(textbox()).toBeDisabled();
    expect(submitSessionInput).toHaveBeenCalledOnce();
  });

  it("preserves string errors from desktop command failures without retrying", async () => {
    vi.mocked(submitSessionInput).mockRejectedValue("Session input task failed: connection reset");
    render(<SessionComposer session={SESSION} />);
    await ready();
    draft("Still possibly sent");
    send();
    await screen.findByText("Delivery not confirmed. Check delivery before sending again. Reason: Session input task failed: connection reset");
    expect(textbox()).toBeDisabled();
    expect(submitSessionInput).toHaveBeenCalledOnce();
  });

  it("reports a request-ID preparation failure as definitely unsent and keeps the draft editable", async () => {
    vi.spyOn(crypto, "randomUUID").mockImplementation(() => { throw new Error("Random number generation is unavailable"); });
    render(<SessionComposer session={SESSION} />);
    await ready();
    draft("Not submitted");
    send();
    await screen.findByText("Message was not sent. Could not prepare the message. Reason: Random number generation is unavailable");
    expect(textbox()).toHaveValue("Not submitted");
    expect(textbox()).toBeEnabled();
    expect(screen.getByRole("button", { name: "Send" })).toBeEnabled();
    expect(screen.queryByRole("button", { name: "Check delivery" })).not.toBeInTheDocument();
    expect(submitSessionInput).not.toHaveBeenCalled();
  });

  it("keeps a definitely unsent message editable with the failure reason", async () => {
    vi.mocked(submitSessionInput).mockImplementation(async (request) => ({
      request_id: request.request_id, status: "not_sent", message: "Session is no longer open.",
    }));
    render(<SessionComposer session={SESSION} />);
    await ready();
    draft("Still a draft");
    send();
    await screen.findByText("Session is no longer open.");
    expect(textbox()).toHaveValue("Still a draft");
    expect(textbox()).toBeEnabled();
    expect(screen.queryByRole("button", { name: "Check delivery" })).not.toBeInTheDocument();
  });

  it("ignores an older availability response after returning to a session", async () => {
    const older = deferred<SessionInputStatus>();
    vi.mocked(getSessionInputStatus).mockReturnValueOnce(older.promise);
    const view = render(<SessionComposer session={SESSION} />);
    view.rerender(<SessionComposer session={OTHER_SESSION} />);
    await ready();
    view.rerender(<SessionComposer session={SESSION} />);
    await ready();
    await act(async () => older.resolve({ ...AVAILABLE, available: false, message: "Stale result" }));
    expect(textbox()).toBeEnabled();
    expect(screen.queryByText("Stale result")).not.toBeInTheDocument();
  });

  it("drops drafts when the viewer unmounts to switch machines", async () => {
    const view = render(<SessionComposer session={SESSION} />);
    await ready();
    draft("Local machine draft");
    view.unmount();
    render(<SessionComposer session={SESSION} />);
    await ready();
    expect(textbox()).toHaveValue("");
  });

  it("keeps pending and uncertain delivery locked across workspace navigation", async () => {
    const pending = deferred<SubmitSessionInputResponse>();
    vi.mocked(submitSessionInput).mockReturnValue(pending.promise);
    const workspace = (open: boolean) => <SessionInputWorkspace>
      {open ? <SessionComposer session={SESSION} /> : <main>Session inbox</main>}
    </SessionInputWorkspace>;
    const view = render(workspace(true));
    await ready(); draft("Continue this task"); send();
    view.rerender(workspace(false));
    view.rerender(workspace(true));
    expect(textbox()).toBeDisabled();
    expect(textbox()).toHaveValue("Continue this task");
    fireEvent.submit(screen.getByRole("form"));
    await act(async () => pending.reject(new Error("Connection lost")));
    await screen.findByRole("button", { name: "Check delivery" });
    view.rerender(workspace(false));
    view.rerender(workspace(true));
    expect(textbox()).toBeDisabled();
    fireEvent.submit(screen.getByRole("form"));
    expect(submitSessionInput).toHaveBeenCalledOnce();
    vi.mocked(lookupSessionInputReceipt).mockImplementation(async ({ request_id }) => ({
      request_id, status: "not_sent", message: "",
    }));
    await act(async () => fireEvent.click(screen.getByRole("button", { name: "Check delivery" })));
    await ready();
    expect(textbox()).toHaveValue("Continue this task");
  });

  it("uses the latest acceptance callback with the original target after switching sessions", async () => {
    const pending = deferred<SubmitSessionInputResponse>();
    vi.mocked(submitSessionInput).mockReturnValue(pending.promise);
    const oldCallback = vi.fn();
    const latestCallback = vi.fn();
    const view = render(<SessionComposer session={SESSION} on_accepted={oldCallback} />);
    await ready();
    draft("First session message");
    send();
    view.rerender(<SessionComposer session={OTHER_SESSION} on_accepted={latestCallback} />);
    await ready();
    const request = vi.mocked(submitSessionInput).mock.calls[0][0];
    await act(async () => pending.resolve({ request_id: request.request_id, status: "accepted", message: "Message sent." }));
    expect(oldCallback).not.toHaveBeenCalled();
    expect(latestCallback).toHaveBeenCalledExactlyOnceWith(SESSION.session_key);
    expect(textbox()).toHaveValue("");
    expect(submitSessionInput).toHaveBeenCalledOnce();
  });

  it("does not refresh an unmounted viewer when acceptance arrives later", async () => {
    const pending = deferred<SubmitSessionInputResponse>();
    vi.mocked(submitSessionInput).mockReturnValue(pending.promise);
    const onAccepted = vi.fn();
    const view = render(<SessionComposer session={SESSION} on_accepted={onAccepted} />);
    await ready();
    draft("Message");
    send();
    await waitFor(() => expect(submitSessionInput).toHaveBeenCalledOnce());
    view.unmount();
    const request = vi.mocked(submitSessionInput).mock.calls[0][0];
    await act(async () => pending.resolve({ request_id: request.request_id, status: "accepted", message: "Message sent." }));
    expect(onAccepted).not.toHaveBeenCalled();
  });

  it("keeps accepted delivery certain if the refresh callback fails", async () => {
    const onAccepted = vi.fn().mockRejectedValue(new Error("Refresh failed"));
    render(<SessionComposer session={SESSION} on_accepted={onAccepted} />);
    await ready();
    draft("Accepted message");
    send();
    await screen.findByText("Message sent. The conversation could not refresh.");
    expect(textbox()).toHaveValue("");
    expect(textbox()).toBeEnabled();
    expect(screen.queryByRole("button", { name: "Check delivery" })).not.toBeInTheDocument();
    expect(submitSessionInput).toHaveBeenCalledOnce();
  });
});

it("starts as one line, expands on focus, and preserves a draft when focus leaves", async () => {
  render(<SessionComposer session={SESSION} />);
  await ready();
  expect(textbox()).toHaveAttribute("rows", "1");
  fireEvent.focus(textbox());
  expect(textbox()).toHaveAttribute("rows", "3");
  expect(screen.getByRole("button", { name: "Send" }).closest(".session-composer__box")).toContainElement(textbox());
  fireEvent.blur(textbox());
  expect(textbox()).toHaveAttribute("rows", "1");
  draft("Keep my draft\nand its newline");
  fireEvent.blur(textbox());
  expect(textbox()).toHaveAttribute("rows", "3");
  expect(textbox()).toHaveValue("Keep my draft\nand its newline");
  expect(submitSessionInput).not.toHaveBeenCalled();
});

it("opens a fresh session compactly and restores the previous session's expanded draft", async () => {
  const view = render(<SessionComposer session={SESSION} />);
  await ready();
  fireEvent.focus(textbox());
  draft("Saved draft");
  view.rerender(<SessionComposer session={OTHER_SESSION} />);
  await ready();
  expect(textbox()).toHaveAttribute("rows", "1");
  view.rerender(<SessionComposer session={SESSION} />);
  await ready();
  expect(textbox()).toHaveAttribute("rows", "3");
  expect(textbox()).toHaveValue("Saved draft");
});
