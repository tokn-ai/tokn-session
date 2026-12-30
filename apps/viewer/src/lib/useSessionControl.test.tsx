import { act, cleanup, fireEvent, render, renderHook, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { getSessionControl, setSessionControl, cancelSessionTurn } from "./tauri";
import { useSessionControl } from "./useSessionControl";
import { SessionControlSelector } from "../components/SessionControlSelector";
import type { SessionControlStatus, SessionSummary } from "./types";

const machine = vi.hoisted(() => ({
  scope: "machine-one",
  invoke: vi.fn(),
  closed: new Set<() => void>(),
  runtime_ready: null as Promise<void> | null,
  output_ready: null as Promise<void> | null,
  output: new Set<(event: { payload: { session_key: string | null } }) => void>(),
  changes: new Set<() => void>(),
}));
vi.mock("./transport", () => ({ viewerStorageScope: () => machine.scope,
  captureTransport: () => ({ invoke: machine.invoke, listen: async (_event: string, callback: () => void) => {
    if (_event === "session-live-output-changed") {
      if (machine.output_ready) await machine.output_ready;
      machine.output.add(callback); return () => machine.output.delete(callback);
    }
    if (machine.runtime_ready) await machine.runtime_ready;
    machine.changes.add(callback); return () => machine.changes.delete(callback);
  }, on_close: (callback: () => void) => {
    machine.closed.add(callback); return () => machine.closed.delete(callback);
  } }),
}));
vi.mock("./tauri", () => ({ getSessionControl: vi.fn(), setSessionControl: vi.fn(), cancelSessionTurn: vi.fn() }));
const session: SessionSummary = {
  session_key: "one", session_id: "one", parent_session_id: null, is_subagent: false, provider: "codex",
  title: "Session", preview: null, project: null, cwd: null, updated_at_ms: null, timestamp: null,
  agent_path: null, agent_nickname: null, agent_role: null, child_count: 0, has_unread: false,
};
const observedTurn = { type: "rpc", runtime_id: "runtime", instance_id: "instance", execution_id: "turn-a" } as const;
const status = (overrides: Partial<SessionControlStatus> = {}): SessionControlStatus => ({
  session_key: "one", provider: "codex", transport: "rpc", can_select: true, cancel_target: observedTurn, available: true,
  message: "", runtime_id: "runtime", instance_id: "instance", ...overrides,
});
function deferred<T>() {
  let resolve!: (value: T) => void;
  const promise = new Promise<T>((done) => { resolve = done; });
  return { promise, resolve };
}
function Controls({ selected = session }: { selected?: SessionSummary }) {
  const control = useSessionControl(selected);
  return <SessionControlSelector control={control} running={selected.is_running} />;
}
beforeEach(() => {
  machine.runtime_ready = null;
  machine.output_ready = null;
  vi.resetAllMocks(); machine.scope = "machine-one"; machine.closed.clear(); machine.changes.clear(); machine.output.clear();
  vi.mocked(getSessionControl).mockResolvedValue(status());
  vi.mocked(setSessionControl).mockImplementation(async (request) => status({ transport: request.transport }));
});
afterEach(cleanup);

it("shows the host-selected RPC route and keeps missing configuration explicit", async () => {
  vi.mocked(getSessionControl).mockResolvedValue(status({ available: false, message: "Configure an RPC profile." }));
  render(<Controls />);
  await waitFor(() => expect(screen.getByRole("combobox", { name: "Codex connection" })).toBeEnabled());
  expect(screen.getByRole("combobox")).toHaveValue("rpc");
  expect(screen.getByText("Configure an RPC profile.")).toBeVisible();
  expect(setSessionControl).not.toHaveBeenCalled();
  expect(getSessionControl).toHaveBeenCalledWith({ session_key: "one" }, machine.invoke);
});

it("switches only through the captured host command and blocks stale control state while saving", async () => {
  const saving = deferred<SessionControlStatus>();
  vi.mocked(setSessionControl).mockReturnValueOnce(saving.promise);
  render(<Controls />);
  const picker = await screen.findByRole("combobox", { name: "Codex connection" });
  await waitFor(() => expect(picker).toBeEnabled());
  await waitFor(() => expect(machine.changes.size).toBe(1));
  fireEvent.change(picker, { target: { value: "desktop" } });
  expect(picker).toBeDisabled();
  expect(screen.getByText("Changing control…")).toBeVisible();
  expect(setSessionControl).toHaveBeenCalledExactlyOnceWith({ session_key: "one", transport: "desktop", request_id: expect.any(String) }, machine.invoke);
  await act(async () => saving.resolve(status({ transport: "desktop", runtime_id: null, instance_id: null })));
  expect(picker).toBeEnabled();
  expect(picker).toHaveValue("desktop");
  expect(machine.changes.size).toBe(0);
});

it("leaves a failed switch unconfirmed without selecting another route or retrying the mutation", async () => {
  vi.mocked(setSessionControl).mockRejectedValueOnce(new Error("RPC ownership changed"));
  render(<Controls />);
  const picker = await screen.findByRole("combobox");
  await waitFor(() => expect(picker).toBeEnabled());
  fireEvent.change(picker, { target: { value: "desktop" } });
  await screen.findByText(/Could not confirm session control/);
  expect(picker).toBeDisabled();
  expect(setSessionControl).toHaveBeenCalledTimes(1);
  fireEvent.click(screen.getByRole("button", { name: "Retry control" }));
  await waitFor(() => expect(picker).toBeEnabled());
  expect(picker).toHaveValue("rpc");
  expect(setSessionControl).toHaveBeenCalledTimes(1);
});

it("hides transport selection for read-only clients and non-Codex sessions", async () => {
  vi.mocked(getSessionControl).mockResolvedValue(status({ can_select: false, cancel_target: undefined, available: false, message: "Viewing only" }));
  const view = render(<Controls />);
  await waitFor(() => expect(screen.queryByLabelText("Session control")).not.toBeInTheDocument());
  view.rerender(<Controls selected={{ ...session, provider: "pi" }} />);
  expect(screen.queryByRole("combobox")).not.toBeInTheDocument();
  expect(getSessionControl).toHaveBeenCalledTimes(1);
});

it("ignores delayed status and switch replies after selecting another session", async () => {
  const older = deferred<SessionControlStatus>();
  vi.mocked(getSessionControl).mockReturnValueOnce(older.promise)
    .mockResolvedValue(status({ session_key: "two", transport: "desktop" }));
  const next = { ...session, session_key: "two" };
  const { result, rerender } = renderHook(({ selected }) => useSessionControl(selected), { initialProps: { selected: session } });
  rerender({ selected: next });
  await waitFor(() => expect(result.current.status?.transport).toBe("desktop"));
  await act(async () => older.resolve(status()));
  expect(result.current.status?.session_key).toBe("two");
  const saving = deferred<SessionControlStatus>();
  vi.mocked(setSessionControl).mockReturnValueOnce(saving.promise);
  act(() => { void result.current.choose("rpc"); });
  vi.mocked(getSessionControl).mockResolvedValue(status());
  rerender({ selected: session });
  await waitFor(() => expect(result.current.status?.session_key).toBe("one"));
  await act(async () => saving.resolve(status({ session_key: "two" })));
  expect(result.current.status?.session_key).toBe("one");
});

it("clears live routing proof on disconnect and exposes Stop only for active RPC sessions", async () => {
  vi.mocked(cancelSessionTurn).mockImplementation(async (request) => ({ request_id: request.request_id, status: "accepted", message: "Stop requested" }));
  render(<Controls selected={{ ...session, is_running: true }} />);
  const stop = await screen.findByRole("button", { name: "Stop" });
  fireEvent.click(stop);
  await screen.findByText("Stop requested");
  expect(cancelSessionTurn).toHaveBeenCalledWith({ session_key: "one", request_id: expect.any(String), target: observedTurn }, machine.invoke);
  act(() => { for (const callback of machine.closed) callback(); });
  expect(screen.queryByRole("button", { name: "Stop" })).not.toBeInTheDocument();
  expect(screen.getByRole("combobox")).toBeDisabled();
  expect(screen.getByText(/Machine disconnected/)).toBeVisible();
});

it.each(["dsh", "zcode", "qoder", "grok"] as const)("offers native %s cancellation using the host capability", async (provider) => {
  vi.mocked(getSessionControl).mockResolvedValue(status({ provider, can_select: false, cancel_target: observedTurn }));
  vi.mocked(cancelSessionTurn).mockImplementation(async (request) => ({ request_id: request.request_id, status: "accepted", message: "Stop requested" }));
  render(<Controls selected={{ ...session, provider, is_running: true }} />);
  expect(await screen.findByRole("button", { name: "Stop" })).toBeEnabled();
  expect(screen.queryByRole("combobox")).not.toBeInTheDocument();
  fireEvent.click(screen.getByRole("button", { name: "Stop" }));
  await screen.findByText("Stop requested");
  expect(cancelSessionTurn).toHaveBeenCalledWith({ session_key: "one", request_id: expect.any(String), target: observedTurn }, machine.invoke);
});

it("keeps ZCode composer availability independent of its Stop lookup", async () => {
  vi.mocked(getSessionControl).mockRejectedValue(new Error("Control status unavailable"));
  const { result } = renderHook(() => useSessionControl({ ...session, provider: "zcode" }));
  expect(result.current.blocked).toBe(false);
  await waitFor(() => expect(result.current.error).toBe("Control status unavailable"));
  expect(result.current.blocked).toBe(false);
});

it.each(["codex", "zcode", "qoder", "grok", "opencode", "dsh"] as const)("shows Stop from native %s activity before any historical output and clears it on completion", async (provider) => {
  const can_select = provider === "codex";
  vi.mocked(getSessionControl).mockResolvedValue(status({ provider, can_select, is_running: false }));
  const view = render(<Controls selected={{ ...session, provider, is_running: false }} />);
  await waitFor(() => expect(machine.changes.size).toBe(1));
  expect(screen.queryByRole("button", { name: "Stop" })).not.toBeInTheDocument();
  vi.mocked(getSessionControl).mockResolvedValue(status({ provider, can_select, is_running: true }));
  act(() => { for (const changed of machine.changes) changed(); });
  expect(await screen.findByRole("button", { name: "Stop" })).toBeEnabled();
  vi.mocked(getSessionControl).mockResolvedValue(status({ provider, can_select, is_running: false }));
  act(() => { for (const changed of machine.changes) changed(); });
  await waitFor(() => expect(screen.queryByRole("button", { name: "Stop" })).not.toBeInTheDocument());
  view.unmount();
  expect(machine.changes.size).toBe(0);
});

it("keeps cancellation available while input is awaiting acknowledgement", async () => {
  const { result } = renderHook(() => useSessionControl(session));
  await waitFor(() => expect(result.current.status).not.toBeNull());
  render(<SessionControlSelector control={result.current} input_busy running />);
  expect(screen.getByRole("combobox")).toBeDisabled();
  expect(screen.getByRole("button", { name: "Stop" })).toBeEnabled();
});

it("refreshes saved Qoder history before retiring its current-turn preview and ignores a late completion after selection changes", async () => {
  const output = { prompt_id: "prompt", parts: [{ kind: "text" as const, text: "Streaming" }], truncated: false };
  vi.mocked(getSessionControl).mockResolvedValue(status({ provider: "qoder", can_select: false, is_running: true, live_output: output }));
  const refreshed = deferred<void>();
  const complete = vi.fn(() => refreshed.promise);
  const { result, rerender } = renderHook(({ key }) => useSessionControl({ ...session, provider: "qoder", session_key: key }, 0, complete), {
    initialProps: { key: "one" },
  });
  await waitFor(() => expect(result.current.status?.live_output).toEqual(output));
  vi.mocked(getSessionControl).mockResolvedValue(status({ provider: "qoder", can_select: false, is_running: false }));
  act(() => { for (const changed of machine.changes) changed(); });
  await waitFor(() => expect(complete).toHaveBeenCalledWith("one"));
  expect(result.current.status?.live_output).toEqual(output);
  vi.mocked(getSessionControl).mockResolvedValue(status({ session_key: "two", provider: "qoder", can_select: false, is_running: false }));
  rerender({ key: "two" });
  await waitFor(() => expect(result.current.status?.session_key).toBe("two"));
  await act(async () => refreshed.resolve());
  expect(result.current.status?.session_key).toBe("two");
  expect(result.current.status?.live_output).toBeUndefined();
});

it("applies authoritative Qoder completion even when refreshing saved messages fails", async () => {
  const output = { prompt_id: "prompt", parts: [{ kind: "text" as const, text: "Streaming" }], truncated: false };
  vi.mocked(getSessionControl).mockResolvedValue(status({ provider: "qoder", is_running: true, live_output: output }));
  const complete = vi.fn(async () => { throw new Error("History unavailable"); });
  const { result } = renderHook(() => useSessionControl({ ...session, provider: "qoder" }, 0, complete));
  await waitFor(() => expect(result.current.status?.live_output).toEqual(output));
  vi.mocked(getSessionControl).mockResolvedValue(status({ provider: "qoder", is_running: false }));
  act(() => { for (const changed of machine.changes) changed(); });
  await waitFor(() => expect(result.current.status?.is_running).toBe(false));
  expect(result.current.status?.live_output).toBeUndefined();
  expect(result.current.error).toBe("Could not refresh messages.");
  expect(complete).toHaveBeenCalledWith("one");
});

it("refreshes cancellation after activation and explicit input revisions without polling", async () => {
  vi.mocked(getSessionControl).mockResolvedValue(status({ cancel_target: undefined }));
  const { result, rerender } = renderHook(({ running, revision }) => useSessionControl({ ...session, is_running: running }, revision), {
    initialProps: { running: false, revision: 0 },
  });
  await waitFor(() => expect(result.current.status?.cancel_target).toBeUndefined());
  await waitFor(() => expect(getSessionControl).toHaveBeenCalledTimes(2));
  vi.mocked(getSessionControl).mockResolvedValue(status());
  rerender({ running: true, revision: 0 });
  await waitFor(() => expect(result.current.status?.cancel_target).toEqual(observedTurn));
  expect(getSessionControl).toHaveBeenCalledTimes(3);
  rerender({ running: true, revision: 1 });
  await waitFor(() => expect(getSessionControl).toHaveBeenCalledTimes(4));
  await waitFor(() => expect(result.current.checking).toBe(false));
});

it("refreshes verified Codex RPC activity without blocking the composer", async () => {
  vi.mocked(getSessionControl).mockResolvedValue(status({ is_running: true }));
  const { result } = renderHook(() => useSessionControl(session));
  await waitFor(() => expect(result.current.status?.is_running).toBe(true));
  await waitFor(() => expect(getSessionControl).toHaveBeenCalledTimes(2));
  const refresh = deferred<SessionControlStatus>();
  vi.mocked(getSessionControl).mockReturnValueOnce(refresh.promise);
  act(() => { for (const changed of machine.changes) changed(); });
  expect(getSessionControl).toHaveBeenCalledTimes(3);
  expect(result.current.blocked).toBe(false);
  expect(result.current.status?.is_running).toBe(true);
  await act(async () => refresh.resolve(status({ is_running: false })));
  expect(result.current.status?.is_running).toBe(false);
});

it("publishes each completed read and coalesces runtime changes during a slow read", async () => {
  vi.mocked(getSessionControl).mockResolvedValue(status({ is_running: false }));
  const completed = vi.fn();
  const { result } = renderHook(() => useSessionControl(session, 0, completed));
  await waitFor(() => expect(getSessionControl).toHaveBeenCalledTimes(2));
  const running = deferred<SessionControlStatus>();
  const idle = deferred<SessionControlStatus>();
  vi.mocked(getSessionControl).mockReturnValueOnce(running.promise).mockReturnValueOnce(idle.promise);
  const changed = [...machine.changes][0];
  act(() => { changed(); changed(); changed(); });
  expect(getSessionControl).toHaveBeenCalledTimes(3);
  expect(result.current.blocked).toBe(false);

  await act(async () => running.resolve(status({ is_running: true })));
  expect(result.current.status?.is_running).toBe(true);
  expect(getSessionControl).toHaveBeenCalledTimes(4);
  await act(async () => idle.resolve(status({ is_running: false })));
  expect(result.current.status?.is_running).toBe(false);
  expect(completed).toHaveBeenCalledExactlyOnceWith("one");
  expect(getSessionControl).toHaveBeenCalledTimes(4);
});

it("will not redirect a previous Stop button to another turn on the same runtime", async () => {
  vi.mocked(getSessionControl).mockResolvedValue(status({ is_running: true }));
  vi.mocked(cancelSessionTurn).mockImplementation(async request => ({ request_id: request.request_id, status: "accepted", message: "" }));
  const { result } = renderHook(() => useSessionControl(session));
  await waitFor(() => expect(getSessionControl).toHaveBeenCalledTimes(2));
  const oldStop = result.current.cancel;
  const nextTurn = { ...observedTurn, execution_id: "turn-b" };
  vi.mocked(getSessionControl).mockResolvedValue(status({ is_running: true, cancel_target: nextTurn }));
  const changed = [...machine.changes][0];
  await act(async () => changed());
  expect(result.current.status?.cancel_target).toEqual(nextTurn);
  await act(oldStop);
  expect(cancelSessionTurn).not.toHaveBeenCalled();
  await act(() => result.current.cancel());
  expect(cancelSessionTurn).toHaveBeenCalledWith({ session_key: "one", request_id: expect.any(String), target: nextTurn }, machine.invoke);
});

it("recovers on the next runtime change after a transient read failure without using stale Stop permission", async () => {
  vi.mocked(getSessionControl).mockResolvedValue(status({ is_running: true }));
  const { result } = renderHook(() => useSessionControl(session));
  await waitFor(() => expect(getSessionControl).toHaveBeenCalledTimes(2));
  const oldStop = result.current.cancel;
  vi.mocked(getSessionControl).mockRejectedValueOnce(new Error("Status temporarily unavailable"));
  const changed = [...machine.changes][0];
  await act(async () => changed());
  expect(result.current.error).toBe("Status temporarily unavailable");
  expect(result.current.status).toBeNull();
  expect(result.current.blocked).toBe(true);
  await act(oldStop);
  expect(cancelSessionTurn).not.toHaveBeenCalled();
  expect(machine.changes.has(changed)).toBe(true);
  await act(async () => changed());
  expect(result.current.status?.is_running).toBe(true);
  expect(result.current.error).toBeNull();
  expect(result.current.blocked).toBe(false);
});

it("keeps an explicit refresh pending until the queued read confirms the current binding", async () => {
  const { result } = renderHook(() => useSessionControl(session));
  await waitFor(() => expect(getSessionControl).toHaveBeenCalledTimes(2));
  const background = deferred<SessionControlStatus>();
  const requested = deferred<SessionControlStatus>();
  const checked = vi.fn();
  vi.mocked(getSessionControl).mockReturnValueOnce(background.promise).mockReturnValueOnce(requested.promise);
  const changed = [...machine.changes][0];
  act(() => { changed(); changed(); void result.current.refresh().then(checked); });
  expect(result.current.blocked).toBe(true);
  const revision = result.current.revision;
  await act(async () => background.resolve(status()));
  expect(checked).not.toHaveBeenCalled();
  expect(result.current.blocked).toBe(true);
  await act(async () => requested.resolve(status({ instance_id: "replacement" })));
  expect(checked).toHaveBeenCalledTimes(1);
  expect(result.current.blocked).toBe(false);
  expect(result.current.revision).not.toBe(revision);
  expect(getSessionControl).toHaveBeenCalledTimes(4);
});

it("keeps a rejected Stop visible across background reads until an explicit retry", async () => {
  vi.mocked(getSessionControl).mockResolvedValue(status({ is_running: true }));
  vi.mocked(cancelSessionTurn).mockImplementation(async (request) => ({
    request_id: request.request_id, status: "not_sent", message: "The runtime rejected Stop.",
  }));
  const { result } = renderHook(() => useSessionControl(session));
  await waitFor(() => expect(getSessionControl).toHaveBeenCalledTimes(2));
  await act(() => result.current.cancel());
  expect(getSessionControl).toHaveBeenCalledTimes(3);
  await act(async () => { for (const changed of machine.changes) changed(); });
  expect(result.current.error).toBe("The runtime rejected Stop.");
  expect(result.current.status?.is_running).toBe(true);
  await act(() => result.current.refresh());
  expect(result.current.error).toBeNull();
  expect(cancelSessionTurn).toHaveBeenCalledTimes(1);
});

it("drops a queued runtime read when the connection switches to Desktop", async () => {
  const { result } = renderHook(() => useSessionControl(session));
  await waitFor(() => expect(getSessionControl).toHaveBeenCalledTimes(2));
  const old = deferred<SessionControlStatus>();
  vi.mocked(getSessionControl).mockReturnValueOnce(old.promise);
  const changed = [...machine.changes][0];
  act(() => { changed(); changed(); });
  expect(getSessionControl).toHaveBeenCalledTimes(3);
  await act(() => result.current.choose("desktop"));
  expect(result.current.status?.transport).toBe("desktop");
  await act(async () => old.resolve(status({ is_running: true })));
  expect(getSessionControl).toHaveBeenCalledTimes(3);
  expect(result.current.status?.transport).toBe("desktop");
  expect(machine.changes.size).toBe(0);
});

it("keeps draft routing stable for ordinary checks and cancellation but retires a replaced runtime", async () => {
  vi.mocked(cancelSessionTurn).mockImplementation(async (request) => ({ request_id: request.request_id, status: "accepted", message: "Stop requested" }));
  const { result, rerender } = renderHook(({ running }) => useSessionControl({ ...session, is_running: running }), {
    initialProps: { running: false },
  });
  await waitFor(() => expect(result.current.checking).toBe(false));
  const before = result.current.revision;
  rerender({ running: true });
  await waitFor(() => expect(result.current.checking).toBe(false));
  expect(result.current.revision).toBe(before);
  await act(() => result.current.cancel());
  expect(result.current.revision).toBe(before);
  vi.mocked(getSessionControl).mockResolvedValue(status({ instance_id: "replacement" }));
  await act(() => result.current.refresh());
  expect(result.current.revision).not.toBe(before);
});

it("refreshes live output only for the matching session and clears the listener on unmount", async () => {
  vi.mocked(getSessionControl).mockResolvedValue(status({provider: "qoder", is_running: true}));
  const { result, unmount } = renderHook(() => useSessionControl({ ...session, provider: "qoder" }));
  await waitFor(() => expect(result.current.status?.is_running).toBe(true));
  expect(machine.output.size).toBe(1);
  vi.mocked(getSessionControl).mockClear();
  act(() => { for (const listener of machine.output) listener({ payload: { session_key: "other" } }); });
  expect(getSessionControl).not.toHaveBeenCalled();
  act(() => { for (const listener of machine.output) listener({ payload: { session_key: "one" } }); });
  await waitFor(() => expect(getSessionControl).toHaveBeenCalledTimes(1));
  unmount();
  expect(machine.output.size).toBe(0);
});

it("catches up on output arriving while the output listener connects", async () => {
  const ready = deferred<void>();
  machine.output_ready = ready.promise;
  vi.mocked(getSessionControl).mockResolvedValue(status({ provider: "grok", is_running: false }));
  const { result } = renderHook(() => useSessionControl({ ...session, provider: "grok" }));
  await waitFor(() => expect(result.current.checking).toBe(false));
  expect(machine.changes.size).toBe(1);
  expect(machine.output.size).toBe(0);
  expect(result.current.status?.is_running).toBe(false);
  vi.mocked(getSessionControl).mockClear().mockResolvedValue(status({ provider: "grok", is_running: true }));
  await act(async () => ready.resolve());
  expect(machine.output.size).toBe(1);
  expect(result.current.status?.is_running).toBe(true);
  expect(getSessionControl).toHaveBeenCalledTimes(1);
});

it("reads control once for a ready listener and refreshes on a new revision", async () => {
  vi.mocked(getSessionControl).mockResolvedValue(status({ provider: "opencode", can_select: false }));
  const { result, rerender } = renderHook(({ revision }) =>
    useSessionControl({ ...session, provider: "opencode" }, revision), { initialProps: { revision: 0 } });
  await waitFor(() => expect(result.current.checking).toBe(false));
  expect(getSessionControl).toHaveBeenCalledTimes(1);
  rerender({ revision: 1 });
  await waitFor(() => expect(getSessionControl).toHaveBeenCalledTimes(2));
});

it("still reads while the listener is connecting and catches up when ready", async () => {
  const ready = deferred<void>();
  machine.runtime_ready = ready.promise;
  vi.mocked(getSessionControl).mockResolvedValue(status({ provider: "dsh", is_running: false }));
  const { result } = renderHook(() => useSessionControl({ ...session, provider: "dsh" }));
  await waitFor(() => expect(result.current.status?.is_running).toBe(false));
  expect(getSessionControl).toHaveBeenCalledTimes(1);
  vi.mocked(getSessionControl).mockResolvedValue(status({ provider: "dsh", is_running: true }));
  await act(async () => ready.resolve());
  expect(result.current.status?.is_running).toBe(true);
  expect(getSessionControl).toHaveBeenCalledTimes(2);
});
