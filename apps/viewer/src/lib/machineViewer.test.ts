import { afterEach, expect, it, vi } from "vitest";
import { installViewerHost, viewerHost, type ViewerHost } from "./platform";
import { openMachineViewer, validSshAlias, type SshPrompt } from "./machineViewer";

let restore: (() => void) | undefined;
afterEach(() => restore?.());

function host() {
  const handlers = new Map<string, (event: { payload: unknown }) => void>();
  const invoke = vi.fn(async (_command: string, _payload?: Record<string, unknown>): Promise<unknown> => undefined);
  const listen: ViewerHost["listen"] = async (event, handler) => {
    handlers.set(event, handler as (event: { payload: unknown }) => void);
    return () => { handlers.delete(event); };
  };
  restore = installViewerHost({ ...viewerHost(), kind: "desktop", invoke: invoke as ViewerHost["invoke"], listen });
  return { invoke, handlers };
}

it("uses a stable machine key while routing requests and events by the live connection ID", async () => {
  const { invoke, handlers } = host();
  const client = await openMachineViewer({ kind: "ssh", alias: "dev@build-box" }, new AbortController().signal, vi.fn());
  const connection_id = client.subscription_prefix;
  expect(client.endpoint).toBe("ssh:dev@build-box");
  expect(invoke).toHaveBeenCalledWith("machine_viewer_open", { machine: { kind: "ssh", alias: "dev@build-box" }, connection_id });
  const receive = vi.fn();
  const state = vi.fn();
  const on_close = vi.fn();
  client.setStateListener(state);
  client.onClose(on_close);
  await client.listen("rpc-runtimes-changed", receive);
  expect(invoke).toHaveBeenCalledWith("machine_viewer_listen", { connection_id, subscription_prefix: connection_id });
  await client.invoke("list_rpc_runtimes");
  expect(invoke).toHaveBeenCalledWith("machine_viewer_request", { connection_id, command: "list_rpc_runtimes", payload: {} });
  handlers.get("machine-viewer-event")?.({ payload: { connection_id: "retired", event: "rpc-runtimes-changed", payload: {} } });
  expect(receive).not.toHaveBeenCalled();
  handlers.get("machine-viewer-event")?.({ payload: { connection_id, event: "rpc-runtimes-changed", payload: {} } });
  handlers.get("machine-viewer-state")?.({ payload: { connection_id, state: "reconnecting" } });
  expect(receive).toHaveBeenCalledWith({ payload: {} });
  expect(state).toHaveBeenCalledWith("reconnecting");
  handlers.get("machine-viewer-state")?.({ payload: { connection_id, state: "closed" } });
  expect(on_close).toHaveBeenCalledOnce();
  expect(invoke).toHaveBeenCalledWith("machine_viewer_close", { connection_id });
  await expect(client.invoke("list_rpc_runtimes")).rejects.toThrow("disconnected");
});

it("closes the same pending connection and rejects a late successful open after cancellation", async () => {
  const { invoke } = host();
  let finish!: () => void;
  invoke.mockImplementation((command) => command === "machine_viewer_open" ? new Promise((resolve) => { finish = () => resolve(undefined); }) : Promise.resolve());
  const controller = new AbortController();
  const opening = openMachineViewer({ kind: "ssh", alias: "build-box" }, controller.signal, vi.fn());
  const result = expect(opening).rejects.toThrow("canceled");
  await vi.waitFor(() => expect(finish).toBeDefined());
  const connection_id = invoke.mock.calls[0]?.[1]?.connection_id;
  controller.abort();
  expect(invoke).toHaveBeenCalledWith("machine_viewer_close", { connection_id });
  finish();
  await result;
  expect(invoke.mock.calls.filter(([command]) => command === "machine_viewer_close")).toHaveLength(2);
});

it("listens before opening and scopes answers to the pending SSH prompt", async () => {
  const { invoke, handlers } = host();
  const on_prompt = vi.fn<(prompt: SshPrompt) => void>();
  let finish!: () => void;
  let connection_id!: string;
  invoke.mockImplementation((command, payload) => {
    if (command !== "machine_viewer_open") return Promise.resolve();
    connection_id = payload?.connection_id as string;
    const emit = handlers.get("ssh-viewer-prompt");
    expect(emit).toBeDefined();
    emit?.({ payload: { connection_id: "other", prompt_id: "stale", kind: "input", text: "Other password" } });
    const first = { connection_id, prompt_id: "first", kind: "input", text: "Password" };
    emit?.({ payload: first });
    emit?.({ payload: first });
    return new Promise((resolve) => { finish = () => resolve(undefined); });
  });
  const opening = openMachineViewer({ kind: "ssh", alias: "build-box" }, new AbortController().signal, on_prompt);
  await vi.waitFor(() => expect(on_prompt).toHaveBeenCalledOnce());
  const [first] = on_prompt.mock.calls[0];
  await first.answer("fixture-password");
  expect(invoke).toHaveBeenCalledWith("ssh_viewer_answer", { connection_id, prompt_id: "first", answer: "fixture-password" });
  await expect(first.answer("duplicate")).rejects.toThrow("closed");
  handlers.get("ssh-viewer-prompt")?.({ payload: { connection_id, prompt_id: "second", kind: "input", text: "Verification code" } });
  expect(on_prompt).toHaveBeenCalledTimes(2);
  finish();
  const client = await opening;
  expect(handlers.has("ssh-viewer-prompt")).toBe(false);
  await expect(on_prompt.mock.calls[1][0].answer("expired")).rejects.toThrow("closed");
  client.close();
});

it.each(["", "-build", "ssh://build", "dev@@build", "dev@-build", "build\n", "build box", "a".repeat(256)])(
  "rejects malformed SSH aliases before any native request", async (alias) => {
    const { invoke } = host();
    expect(validSshAlias(alias)).toBe(false);
    await expect(openMachineViewer({ kind: "ssh", alias }, new AbortController().signal, vi.fn())).rejects.toThrow("SSH alias");
    expect(invoke).not.toHaveBeenCalled();
  },
);
