import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { getSessionInputStatus, prepareSessionInputReceipt, lookupSessionInputReceipt, submitSessionInput } from "../lib/tauri";
import type { SessionInputReceiptHandle, SessionInputStatus, SessionSummary } from "../lib/types";
import { SessionComposer } from "./SessionComposer";
import { SessionInputWorkspace } from "../lib/sessionInputWorkspace";

const machine = vi.hoisted(() => ({ scope: "local", invoke: vi.fn(), changes: new Set<() => void>(), closed: new Set<() => void>() }));
vi.mock("../lib/transport", () => ({ viewerStorageScope: () => machine.scope,
  captureTransport: () => ({ invoke: machine.invoke, release: vi.fn(), listen: async (_name: string, handler: () => void) => {
    machine.changes.add(handler); return () => machine.changes.delete(handler);
  }, on_close: (handler: () => void) => { machine.closed.add(handler); return () => machine.closed.delete(handler); } }),
}));
vi.mock("../lib/tauri", () => ({ getSessionInputStatus: vi.fn(), prepareSessionInputReceipt: vi.fn(), lookupSessionInputReceipt: vi.fn(), submitSessionInput: vi.fn() }));
const session = { session_key: "zcode:session", provider: "zcode", is_running: true } as SessionSummary;
const available: SessionInputStatus = { available: true, message: "Connected", max_length: 16_384, delivery_modes: ["guide", "queue"] };
function deferred<T>() {
  let resolve!: (value: T) => void;
  const promise = new Promise<T>((done) => { resolve = done; });
  return { promise, resolve };
}
const field = () => screen.getByRole("textbox", { name: "Message this session" });
const draft = (text: string) => fireEvent.change(field(), { target: { value: text } });
async function ready() { await waitFor(() => expect(field()).toBeEnabled()); }
function changed() { act(() => { for (const handler of machine.changes) handler(); }); }
beforeEach(() => {
  vi.clearAllMocks(); machine.scope = "local"; machine.invoke = vi.fn(); machine.changes.clear(); machine.closed.clear();
  vi.mocked(prepareSessionInputReceipt).mockImplementation(async ({ session_key, request_id }) => ({ session_key, request_id, fingerprint: Array(32).fill(5) }));
  vi.mocked(lookupSessionInputReceipt).mockImplementation(async ({ request_id }) => ({ request_id, status: "unknown", message: "" }));
  vi.mocked(getSessionInputStatus).mockResolvedValue(available);
  vi.mocked(submitSessionInput).mockImplementation(async (request) => ({ request_id: request.request_id, status: "accepted", message: "Message admitted" }));
});
afterEach(cleanup);

it("keeps legacy Send unchanged when the host does not advertise delivery modes", async () => {
  vi.mocked(getSessionInputStatus).mockResolvedValue({ available: true, message: "Ready", max_length: 16_384 });
  render(<SessionComposer session={session} />); await ready();
  expect(screen.queryByRole("button", { name: "Guide" })).not.toBeInTheDocument();
  expect(screen.queryByRole("button", { name: "Queue" })).not.toBeInTheDocument();
  draft("Start this task");
  fireEvent.click(screen.getByRole("button", { name: "Send" }));
  await waitFor(() => expect(submitSessionInput).toHaveBeenCalledTimes(1));
  expect(submitSessionInput).toHaveBeenCalledExactlyOnceWith({ session_key: session.session_key, request_id: expect.any(String), text: "Start this task" }, machine.invoke);
  expect(machine.changes.size).toBe(0);
});

it.each(["guide", "queue"] as const)("sends an explicit %s once and leaves Enter bound to normal Send", async (delivery) => {
  vi.mocked(getSessionInputStatus).mockResolvedValue({ ...available, delivery_modes: ["start", "guide", "queue"] });
  render(<SessionComposer session={session} />); await ready();
  await waitFor(() => expect(machine.changes.size).toBe(1));
  draft("Keep going");
  expect(screen.getByText(/Guide may become a follow-up/)).toBeVisible();
  const action = screen.getByRole("button", { name: delivery === "guide" ? "Guide" : "Queue" });
  act(() => { fireEvent.click(action); fireEvent.click(action); });
  await waitFor(() => expect(field()).toHaveValue(""));
  expect(submitSessionInput).toHaveBeenCalledExactlyOnceWith({ session_key: session.session_key, request_id: expect.any(String), text: "Keep going", delivery }, machine.invoke);
  await ready();
  draft("A new turn");
  fireEvent.keyDown(field(), { key: "Enter", ctrlKey: true });
  await waitFor(() => expect(submitSessionInput).toHaveBeenCalledTimes(2));
  expect(vi.mocked(submitSessionInput).mock.calls[1][0]).toEqual({ session_key: session.session_key, request_id: expect.any(String), text: "A new turn" });
});

it("uses primary Send for advisory guidance with Queue as the explicit secondary action", async () => {
  render(<SessionComposer session={session} />); await ready();
  draft("Guide the current work");
  expect(screen.queryByRole("button", { name: "Guide" })).not.toBeInTheDocument();
  expect(screen.getByRole("button", { name: "Queue" })).toBeEnabled();
  const send = screen.getByRole("button", { name: "Send" });
  expect(send).toBeEnabled();
  expect(send).toHaveAttribute("title", "Start if idle, guide active work when possible, or queue a follow-up.");
  expect(screen.getByText(/Send may guide active work or become a follow-up/)).toBeVisible();
  fireEvent.click(send);
  await waitFor(() => expect(submitSessionInput).toHaveBeenCalledTimes(1));
  expect(vi.mocked(submitSessionInput).mock.calls[0][0].delivery).toBeUndefined();
});

it("refreshes newly available modes after the first accepted Send without activating them during editing", async () => {
  let bound = false;
  vi.mocked(getSessionInputStatus).mockImplementation(async () => bound ? available : { ...available, delivery_modes: [] });
  vi.mocked(submitSessionInput).mockImplementation(async (request) => {
    bound = true;
    return { request_id: request.request_id, status: "accepted", message: "Message admitted" };
  });
  render(<SessionComposer session={session} />); await ready();
  draft("First message");
  expect(screen.queryByRole("button", { name: "Guide" })).not.toBeInTheDocument();
  expect(submitSessionInput).not.toHaveBeenCalled();
  fireEvent.click(screen.getByRole("button", { name: "Send" }));
  await screen.findByRole("button", { name: "Queue" });
  expect(vi.mocked(submitSessionInput).mock.calls[0][0].delivery).toBeUndefined();
});

it("withdraws unsupported actions on a runtime change while preserving the draft", async () => {
  const view = render(<SessionComposer session={session} />); await ready();
  await waitFor(() => expect(machine.changes.size).toBe(1));
  draft("Preserve this guidance");
  vi.mocked(getSessionInputStatus).mockResolvedValue({ ...available, delivery_modes: [] });
  changed();
  await waitFor(() => expect(screen.queryByRole("button", { name: "Queue" })).not.toBeInTheDocument());
  expect(screen.queryByRole("button", { name: "Queue" })).not.toBeInTheDocument();
  expect(field()).toHaveValue("Preserve this guidance");
  expect(submitSessionInput).not.toHaveBeenCalled();
  view.unmount();
  expect(machine.changes.size).toBe(0);
});

it("revalidates explicit delivery after asynchronous preparation without changing its intent", async () => {
  const staging = deferred<SessionInputReceiptHandle>();
  vi.mocked(prepareSessionInputReceipt).mockReturnValue(staging.promise);
  render(<SessionComposer session={session} />); await ready();
  await waitFor(() => expect(machine.changes.size).toBe(1));
  draft("Queue this work");
  fireEvent.click(screen.getByRole("button", { name: "Queue" }));
  vi.mocked(getSessionInputStatus).mockResolvedValue({ ...available, delivery_modes: [] });
  changed();
  await waitFor(() => expect(screen.queryByRole("button", { name: "Queue" })).not.toBeInTheDocument());
  const { session_key, request_id } = vi.mocked(prepareSessionInputReceipt).mock.calls[0][0];
  await act(async () => staging.resolve({ session_key, request_id, fingerprint: Array(32).fill(5) }));
  expect(submitSessionInput).not.toHaveBeenCalled();
  expect(field()).toHaveValue("Queue this work");
  expect(screen.getByText(/This delivery mode is no longer available/)).toBeVisible();
});

it("keeps an uncertain Queue locked through runtime updates without repeating it", async () => {
  vi.mocked(submitSessionInput).mockImplementation(async (request) => ({ request_id: request.request_id, status: "unknown", message: "Queue admission was not confirmed" }));
  render(<SessionComposer session={session} />); await ready();
  await waitFor(() => expect(machine.changes.size).toBe(1));
  draft("One follow-up");
  fireEvent.click(screen.getByRole("button", { name: "Queue" }));
  await screen.findByText(/Delivery not confirmed/);
  changed();
  expect(field()).toHaveValue("One follow-up");
  expect(screen.getByRole("button", { name: "Queue" })).toBeDisabled();
  expect(screen.getByRole("button", { name: "Send" })).toBeDisabled();
  expect(submitSessionInput).toHaveBeenCalledTimes(1);
});

it("checks the original Queue receipt after reconnecting the same authenticated workspace", async () => {
  const first_connection = machine.invoke;
  vi.mocked(submitSessionInput).mockRejectedValue(new Error("Connection lost"));
  const workspace = () => <SessionInputWorkspace>
    <SessionComposer key={machine.scope} session={session} />
  </SessionInputWorkspace>;
  const view = render(workspace()); await ready();
  draft("One Queue input");
  fireEvent.click(screen.getByRole("button", { name: "Queue" }));
  await screen.findByRole("button", { name: "Check delivery" });
  const [request] = vi.mocked(submitSessionInput).mock.calls[0];
  const handle = { session_key: request.session_key, request_id: request.request_id, fingerprint: Array(32).fill(5) };
  expect(prepareSessionInputReceipt).toHaveBeenCalledExactlyOnceWith(request, first_connection);
  expect(lookupSessionInputReceipt).toHaveBeenCalledExactlyOnceWith(handle, first_connection);

  machine.scope = "another-machine";
  machine.invoke = vi.fn();
  view.rerender(workspace()); await ready();
  expect(field()).toHaveValue("");
  expect(screen.queryByRole("button", { name: "Check delivery" })).not.toBeInTheDocument();
  expect(lookupSessionInputReceipt).toHaveBeenCalledOnce();

  machine.scope = "local";
  machine.invoke = vi.fn();
  view.rerender(workspace());
  expect(field()).toBeDisabled();
  expect(field()).toHaveValue("One Queue input");
  vi.mocked(lookupSessionInputReceipt).mockImplementationOnce(async () => ({
    request_id: "another-request", status: "accepted", message: "",
  }));
  await act(async () => fireEvent.click(screen.getByRole("button", { name: "Check delivery" })));
  expect(field()).toHaveValue("One Queue input");
  expect(field()).toBeDisabled();
  vi.mocked(lookupSessionInputReceipt).mockImplementationOnce(async ({ request_id }) => ({
    request_id, status: "not_sent", message: "",
  }));
  await act(async () => fireEvent.click(screen.getByRole("button", { name: "Check delivery" })));
  await ready();
  expect(lookupSessionInputReceipt).toHaveBeenLastCalledWith(handle, machine.invoke);
  expect(field()).toHaveValue("One Queue input");
  expect(submitSessionInput).toHaveBeenCalledOnce();

  vi.mocked(submitSessionInput).mockImplementationOnce(async ({ request_id }) => ({ request_id, status: "accepted", message: "" }));
  fireEvent.click(screen.getByRole("button", { name: "Queue" }));
  await waitFor(() => expect(field()).toHaveValue(""));
  expect(submitSessionInput).toHaveBeenCalledTimes(2);
  expect(vi.mocked(submitSessionInput).mock.calls[1][0]).toEqual({ ...request, request_id: expect.any(String) });
  expect(vi.mocked(submitSessionInput).mock.calls[1][0].request_id).not.toBe(request.request_id);
});

it("drops the private receipt and draft after leaving and reopening the same endpoint", async () => {
  machine.scope = "https://viewer.example";
  vi.mocked(submitSessionInput).mockRejectedValue(new Error("Connection lost"));
  const workspace = (authenticated: boolean) => authenticated
    ? <SessionInputWorkspace><SessionComposer session={session} /></SessionInputWorkspace>
    : <main>Connect to your viewer</main>;
  const view = render(workspace(true)); await ready();
  draft("Private draft for the previous login");
  fireEvent.click(screen.getByRole("button", { name: "Queue" }));
  await screen.findByRole("button", { name: "Check delivery" });

  view.rerender(workspace(false));
  machine.invoke = vi.fn();
  view.rerender(workspace(true)); await ready();
  expect(field()).toHaveValue("");
  expect(screen.queryByRole("button", { name: "Check delivery" })).not.toBeInTheDocument();
  expect(lookupSessionInputReceipt).toHaveBeenCalledOnce();
  expect(submitSessionInput).toHaveBeenCalledOnce();
});
