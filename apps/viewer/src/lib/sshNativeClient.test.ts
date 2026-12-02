import { afterEach, expect, it, vi } from "vitest";
import { installViewerHost, viewerHost, type ViewerHost } from "./platform";
import { openSshViewer, validSshAlias } from "./sshNativeClient";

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
  const client = await openSshViewer("dev@build-box", new AbortController().signal);
  const connection_id = client.subscription_prefix;
  expect(client.endpoint).toBe("ssh:dev@build-box");
  expect(invoke).toHaveBeenCalledWith("ssh_viewer_open", { alias: "dev@build-box", connection_id });
  const receive = vi.fn();
  const state = vi.fn();
  const on_close = vi.fn();
  client.setStateListener(state);
  client.onClose(on_close);
  await client.listen("rpc-runtimes-changed", receive);
  expect(invoke).toHaveBeenCalledWith("ssh_viewer_listen", { connection_id, subscription_prefix: connection_id });
  await client.invoke("list_rpc_runtimes");
  expect(invoke).toHaveBeenCalledWith("ssh_viewer_request", { connection_id, command: "list_rpc_runtimes", payload: {} });
  handlers.get("ssh-viewer-event")?.({ payload: { connection_id: "retired", event: "rpc-runtimes-changed", payload: {} } });
  expect(receive).not.toHaveBeenCalled();
  handlers.get("ssh-viewer-event")?.({ payload: { connection_id, event: "rpc-runtimes-changed", payload: {} } });
  handlers.get("ssh-viewer-state")?.({ payload: { connection_id, state: "reconnecting" } });
  expect(receive).toHaveBeenCalledWith({ payload: {} });
  expect(state).toHaveBeenCalledWith("reconnecting");
  handlers.get("ssh-viewer-state")?.({ payload: { connection_id, state: "closed" } });
  expect(on_close).toHaveBeenCalledOnce();
  expect(invoke).toHaveBeenCalledWith("ssh_viewer_close", { connection_id });
  await expect(client.invoke("list_rpc_runtimes")).rejects.toThrow("disconnected");
});

it("closes the same pending connection and rejects a late successful open after cancellation", async () => {
  const { invoke } = host();
  let finish!: () => void;
  invoke.mockImplementation((command) => command === "ssh_viewer_open" ? new Promise((resolve) => { finish = () => resolve(undefined); }) : Promise.resolve());
  const controller = new AbortController();
  const opening = openSshViewer("build-box", controller.signal);
  const result = expect(opening).rejects.toThrow("canceled");
  const connection_id = invoke.mock.calls[0]?.[1]?.connection_id;
  controller.abort();
  expect(invoke).toHaveBeenCalledWith("ssh_viewer_close", { connection_id });
  finish();
  await result;
  expect(invoke.mock.calls.filter(([command]) => command === "ssh_viewer_close")).toHaveLength(2);
});

it.each(["", "-build", "ssh://build", "dev@@build", "dev@-build", "build\n", "build box", "a".repeat(256)])(
  "rejects malformed SSH aliases before any native request", async (alias) => {
    const { invoke } = host();
    expect(validSshAlias(alias)).toBe(false);
    await expect(openSshViewer(alias, new AbortController().signal)).rejects.toThrow("SSH alias");
    expect(invoke).not.toHaveBeenCalled();
  },
);
