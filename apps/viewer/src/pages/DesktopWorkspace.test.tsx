import { StrictMode } from "react";
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { DesktopWorkspace } from "./DesktopWorkspace";
import { initializeLocalViewer } from "../lib/tauri";
import { readMachinePreferences, rememberMachine } from "../lib/machinePreferences";
import type { HubMachineSelection } from "../lib/types";
import { invoke as invokeViewer, selectMachine, viewerStorageScope } from "../lib/transport";
import { useLocalSessionDrafts } from "../components/SessionDraftsProvider";
import { listenHost } from "../lib/platform";
import { invoke } from "@tauri-apps/api/core";

const selection: HubMachineSelection = { kind: "hub", hub_url: "https://hub.example", host_id: "550e8400-e29b-41d4-a716-446655440000" };
vi.mock("../components/LocalHostProvider", () => ({ LocalHostProvider: ({ children }: { children: import("react").ReactNode }) => children }));
vi.mock("../components/NativeDevicePreferencesProvider", () => ({ NativeDevicePreferencesProvider: ({ children }: { children: import("react").ReactNode }) => children }));

vi.mock("../lib/tauri", async (original) => ({ ...await original<typeof import("../lib/tauri")>(), initializeLocalViewer: vi.fn() }));
// Observe subscriptions at the host boundary. The desktop adapter's lazy import
// can otherwise finish after cleanup and register a listener in the next test.
vi.mock("../lib/platform", async (original) => ({
  ...await original<typeof import("../lib/platform")>(),
  listenHost: vi.fn().mockResolvedValue(vi.fn()),
}));
vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));
vi.mock("../components/HubAccess", () => ({ HubAccess: ({ initial_hub_url, startup_host_id, on_local, on_machine_open, on_hub_ready, local_error, desktop_machines, account_control }: {
  initial_hub_url: string; startup_host_id: string | null; on_local: () => void; local_error?: string;
  on_machine_open: (selection: HubMachineSelection) => void; on_hub_ready: (hub_url: string) => void;
  account_control?: import("react").ReactNode;
  desktop_machines?: (before_open: () => void) => import("react").ReactNode;
}) => <main><h1>Machines</h1><p>Hub: {initial_hub_url}</p><p>Reopen: {startup_host_id ?? "none"}</p>
  {account_control}
  {desktop_machines?.(() => {})}
  {local_error && <p role="alert">{local_error}</p>}<button onClick={on_local}>Open This machine</button>
  <button onClick={() => on_machine_open(selection)}>Open remote machine</button>
  <button onClick={() => on_hub_ready("https://other.example")}>Load another Hub</button>
</main> }));
vi.mock("./ViewerPage", () => ({ ViewerPage: ({ on_open_machines, remote, machine_label, connection }: {
  on_open_machines: () => void; remote?: boolean; machine_label?: string; connection?: import("react").ReactNode;
}) => {
  const drafts = useLocalSessionDrafts();
  if (remote) return <><p>Remote sessions opened on {machine_label}</p>{connection}</>;
  return <><p>Local sessions opened</p><button onClick={on_open_machines}>Machines</button>
    <button onClick={() => drafts?.createDraft("project")}>New draft</button>
    {drafts?.drafts.map((draft) => <label key={draft.draft_id}>Draft message<input value={draft.prompt}
      onChange={(event) => drafts.updateDraft(draft.draft_id, { prompt: event.target.value })} /></label>)}
  </>;
} }));

beforeEach(() => {
  vi.stubGlobal("__TAURI_INTERNALS__", {});
  vi.mocked(initializeLocalViewer).mockResolvedValue(undefined);
  vi.mocked(invoke).mockImplementation(async (command) => command === "ssh_viewer_supported" ? true : undefined);
});
afterEach(() => { cleanup(); vi.unstubAllGlobals(); selectMachine(); localStorage.clear(); vi.restoreAllMocks(); vi.clearAllMocks(); });

it("starts in Machines without initializing local sessions on a new installation", () => {
  render(<DesktopWorkspace />);
  expect(screen.getByRole("heading", { name: "Machines" })).toBeInTheDocument();
  expect(initializeLocalViewer).not.toHaveBeenCalled();
  expect(listenHost).not.toHaveBeenCalled();
  expect(screen.getByText("Reopen: none")).toBeInTheDocument();
});

it("opens and remembers an SSH machine, then reopens it without switching to Local or Hub", async () => {
  const view = render(<DesktopWorkspace />);
  fireEvent.click(await screen.findByRole("button", { name: "Add SSH machine" }));
  fireEvent.change(screen.getByRole("textbox", { name: "SSH alias" }), { target: { value: "build-box" } });
  fireEvent.click(screen.getByRole("button", { name: "Connect" }));
  expect(await screen.findByText("Remote sessions opened on build-box")).toBeInTheDocument();
  expect(readMachinePreferences().selected_machine).toEqual({ kind: "ssh", alias: "build-box" });
  expect(viewerStorageScope()).toBe("ssh:build-box");
  await invokeViewer("list_rpc_runtimes");
  const first = vi.mocked(invoke).mock.calls.find(([command]) => command === "ssh_viewer_open")?.[1] as { connection_id: string } | undefined;
  expect(first).toMatchObject({ alias: "build-box", connection_id: expect.any(String) });
  expect(invoke).toHaveBeenCalledWith("ssh_viewer_request", { connection_id: first?.connection_id, command: "list_rpc_runtimes", payload: {} });

  fireEvent.click(screen.getByRole("button", { name: /build-box.*connection settings/i }));
  expect(screen.getByRole("dialog")).toHaveTextContent("SSH");
  fireEvent.click(screen.getByRole("button", { name: "Disconnect" }));
  expect(await screen.findByRole("button", { name: "Open SSH machine build-box" })).toBeInTheDocument();
  await waitFor(() => expect(invoke).toHaveBeenCalledWith("ssh_viewer_close", { connection_id: first?.connection_id }));
  view.unmount();

  render(<DesktopWorkspace />);
  expect(await screen.findByText("Remote sessions opened on build-box")).toBeInTheDocument();
  const opens = vi.mocked(invoke).mock.calls.filter(([command]) => command === "ssh_viewer_open");
  expect(opens).toHaveLength(2);
  expect(opens[1][1]).toEqual({ alias: "build-box", connection_id: expect.any(String) });
  expect(opens[1][1]).not.toEqual(first);
  expect(initializeLocalViewer).not.toHaveBeenCalled();
});

it("keeps the remembered machine when opening an unsaved SSH alias fails", async () => {
  vi.mocked(invoke).mockImplementation(async (command) => {
    if (command === "ssh_viewer_supported") return true;
    if (command === "ssh_viewer_open") throw new Error("Tokn is unavailable on this SSH host.");
    return undefined;
  });
  rememberMachine(readMachinePreferences(), selection);
  render(<DesktopWorkspace />);
  fireEvent.click(await screen.findByRole("button", { name: "Add SSH machine" }));
  fireEvent.change(screen.getByRole("textbox", { name: "SSH alias" }), { target: { value: "build-box" } });
  fireEvent.click(screen.getByRole("button", { name: "Connect" }));
  expect(await screen.findByRole("alert")).toHaveTextContent("Tokn is unavailable on this SSH host.");
  expect(screen.getByRole("textbox", { name: "SSH alias" })).toHaveValue("build-box");
  expect(readMachinePreferences().selected_machine).toEqual(selection);
  expect(readMachinePreferences().ssh_aliases).toBeUndefined();
});

it("waits for native SSH events before remembering the new machine", async () => {
  let ready!: () => void;
  vi.mocked(invoke).mockImplementation((command) => {
    if (command === "ssh_viewer_supported") return Promise.resolve(true);
    if (command === "ssh_viewer_listen") return new Promise((resolve) => { ready = () => resolve(undefined); });
    return Promise.resolve(undefined);
  });
  rememberMachine(readMachinePreferences(), selection);
  render(<DesktopWorkspace />);
  fireEvent.click(await screen.findByRole("button", { name: "Add SSH machine" }));
  fireEvent.change(screen.getByRole("textbox", { name: "SSH alias" }), { target: { value: "build-box" } });
  fireEvent.click(screen.getByRole("button", { name: "Connect" }));
  await waitFor(() => expect(ready).toBeDefined());
  expect(screen.getByRole("status")).toHaveTextContent("Connecting over SSH");
  expect(readMachinePreferences().selected_machine).toEqual(selection);
  ready();
  expect(await screen.findByText("Remote sessions opened on build-box")).toBeInTheDocument();
  expect(readMachinePreferences().selected_machine).toEqual({ kind: "ssh", alias: "build-box" });
});

it("keeps the picker available on a desktop without native SSH support", async () => {
  vi.mocked(invoke).mockResolvedValue(false);
  rememberMachine(readMachinePreferences(), { kind: "ssh", alias: "build-box" });
  render(<DesktopWorkspace />);
  expect(await screen.findByRole("heading", { name: "Machines" })).toBeInTheDocument();
  expect(screen.queryByRole("button", { name: "Add SSH machine" })).not.toBeInTheDocument();
  expect(invoke).not.toHaveBeenCalledWith("ssh_viewer_open", expect.anything());
});

it("reopens the exact remembered remote without initializing local sessions", () => {
  rememberMachine(readMachinePreferences(), selection);
  render(<StrictMode><DesktopWorkspace /></StrictMode>);
  expect(screen.getByText(`Hub: ${selection.hub_url}`)).toBeInTheDocument();
  expect(screen.getByText(`Reopen: ${selection.host_id}`)).toBeInTheDocument();
  expect(initializeLocalViewer).not.toHaveBeenCalled();
  fireEvent.click(screen.getByRole("button", { name: "Load another Hub" }));
  expect(readMachinePreferences().selected_machine).toEqual(selection);
});

it("opens a desktop viewer approval in the browser and cancels the same attempt when dismissed", async () => {
  const hub_url = "https://other.example";
  vi.mocked(invoke).mockImplementation(async (command) => {
    if (command === "hub_account_status") return { supported: true } as never;
    if (command === "hub_account_login_start") return {
      user_code: "ABCD-EFGH", verification_url: `${hub_url}/account?user_code=ABCD-EFGH&device=viewer`,
      expires_at: Math.floor(Date.now() / 1000) + 120, interval_ms: 5000,
    } as never;
    return undefined as never;
  });
  render(<DesktopWorkspace />);
  fireEvent.click(screen.getByRole("button", { name: "Load another Hub" }));
  await vi.waitFor(() => expect(invoke).toHaveBeenCalledWith("hub_account_status", { hub_url }), { timeout: 5_000 });
  fireEvent.click(await screen.findByRole("button", { name: "Sign in" }));
  expect(await screen.findByText("ABCD-EFGH")).toBeVisible();
  const start = vi.mocked(invoke).mock.calls.find(([command]) => command === "hub_account_login_start")?.[1];
  expect(start).toMatchObject({ hub_url, attempt_id: expect.any(String) });
  fireEvent.click(screen.getByRole("button", { name: "Open in browser" }));
  await waitFor(() => expect(invoke).toHaveBeenCalledWith("hub_account_login_open", start));
  fireEvent.click(screen.getByRole("button", { name: "Cancel" }));
  await waitFor(() => expect(invoke).toHaveBeenCalledWith("hub_account_login_cancel", start));
});

it("opens local sessions only after initialization succeeds and remembers Local for restart", async () => {
  let finish!: () => void;
  vi.mocked(initializeLocalViewer).mockImplementation(() => new Promise<void>((resolve) => { finish = resolve; }));
  const view = render(<DesktopWorkspace />);
  fireEvent.click(screen.getByRole("button", { name: "Open This machine" }));
  expect(screen.getByRole("status")).toHaveTextContent("Opening this machine");
  expect(screen.queryByText("Local sessions opened")).not.toBeInTheDocument();
  expect(listenHost).not.toHaveBeenCalled();
  expect(readMachinePreferences().selected_machine).toBeNull();
  finish();
  expect(await screen.findByText("Local sessions opened")).toBeInTheDocument();
  expect(readMachinePreferences().selected_machine).toEqual({ kind: "local" });
  fireEvent.click(screen.getByRole("button", { name: "Machines" }));
  expect(screen.getByText("Reopen: none")).toBeInTheDocument();
  view.unmount();
  vi.mocked(initializeLocalViewer).mockResolvedValue(undefined);
  render(<DesktopWorkspace />);
  expect(await screen.findByText("Local sessions opened")).toBeInTheDocument();
  expect(initializeLocalViewer).toHaveBeenCalledTimes(2);
});

it("keeps remote access and the previous selection available after local initialization fails", async () => {
  rememberMachine(readMachinePreferences(), selection);
  vi.mocked(initializeLocalViewer).mockRejectedValueOnce(new Error("Local database cannot be opened"));
  render(<DesktopWorkspace />);
  fireEvent.click(screen.getByRole("button", { name: "Open This machine" }));
  expect(await screen.findByRole("alert")).toHaveTextContent("Local database cannot be opened");
  expect(listenHost).not.toHaveBeenCalled();
  expect(readMachinePreferences().selected_machine).toEqual(selection);
  expect(screen.getByText("Reopen: none")).toBeInTheDocument();
  fireEvent.click(screen.getByRole("button", { name: "Open remote machine" }));
  expect(readMachinePreferences().selected_machine).toEqual(selection);
  fireEvent.click(screen.getByRole("button", { name: "Open This machine" }));
  expect(await screen.findByText("Local sessions opened")).toBeInTheDocument();
});

it("does not open or remember a canceled local initialization that finishes late", async () => {
  let finish!: () => void;
  vi.mocked(initializeLocalViewer).mockImplementation(() => new Promise<void>((resolve) => { finish = resolve; }));
  render(<DesktopWorkspace />);
  fireEvent.click(screen.getByRole("button", { name: "Open This machine" }));
  fireEvent.click(screen.getByRole("button", { name: "Cancel" }));
  fireEvent.click(screen.getByRole("button", { name: "Open remote machine" }));
  finish();
  await waitFor(() => expect(readMachinePreferences().selected_machine).toEqual(selection));
  expect(screen.queryByText("Local sessions opened")).not.toBeInTheDocument();
  expect(listenHost).not.toHaveBeenCalled();
});

it("ignores an abandoned StrictMode local attempt even if it rejects after its successor", async () => {
  rememberMachine(readMachinePreferences(), { kind: "local" });
  let reject_stale!: (error: Error) => void;
  vi.mocked(initializeLocalViewer).mockImplementationOnce(() => new Promise((_resolve, reject) => { reject_stale = reject; }))
    .mockResolvedValueOnce(undefined);
  render(<StrictMode><DesktopWorkspace /></StrictMode>);
  expect(await screen.findByText("Local sessions opened")).toBeInTheDocument();
  reject_stale(new Error("Abandoned initialization"));
  await waitFor(() => expect(screen.queryByRole("alert")).not.toBeInTheDocument());
  expect(readMachinePreferences().selected_machine).toEqual({ kind: "local" });
});

it("keeps local drafts while visiting Machines and reconnecting to the local viewer", async () => {
  render(<DesktopWorkspace />);
  fireEvent.click(screen.getByRole("button", { name: "Open This machine" }));
  expect(await screen.findByText("Local sessions opened")).toBeInTheDocument();
  fireEvent.click(screen.getByRole("button", { name: "New draft" }));
  fireEvent.change(screen.getByLabelText("Draft message"), { target: { value: "Continue this later" } });
  await waitFor(() => expect(listenHost).toHaveBeenCalledTimes(1));
  fireEvent.click(screen.getByRole("button", { name: "Machines" }));
  expect(screen.queryByLabelText("Draft message")).not.toBeInTheDocument();
  fireEvent.click(screen.getByRole("button", { name: "Open remote machine" }));
  fireEvent.click(screen.getByRole("button", { name: "Open This machine" }));
  expect(await screen.findByLabelText("Draft message")).toHaveValue("Continue this later");
  expect(listenHost).toHaveBeenCalledTimes(1);
});
