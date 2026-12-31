import { StrictMode } from "react";
import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { DesktopWorkspace } from "./DesktopWorkspace";
import { initializeLocalViewer } from "../lib/tauri";
import { readMachinePreferences, rememberMachine } from "../lib/machinePreferences";
import type { HubMachineSelection } from "../lib/types";
import { invoke as invokeViewer, selectMachine, viewerStorageScope } from "../lib/transport";
import { useLocalSessionDrafts } from "../components/SessionDraftsProvider";
import { invokeHost as invoke, listenHost } from "../lib/platform";

const selection: HubMachineSelection = { kind: "hub", hub_url: "https://hub.example", host_id: "550e8400-e29b-41d4-a716-446655440000" };
vi.mock("../components/LocalHostProvider", () => ({ LocalHostProvider: ({ children }: { children: import("react").ReactNode }) => children }));
vi.mock("../components/NativeDevicePreferencesProvider", () => ({ NativeDevicePreferencesProvider: ({ children }: { children: import("react").ReactNode }) => children }));

vi.mock("../lib/tauri", async (original) => ({ ...await original<typeof import("../lib/tauri")>(), initializeLocalViewer: vi.fn() }));
// Mock commands and subscriptions at the host boundary so the desktop adapter's
// lazy imports cannot outlive the component that started them.
vi.mock("../lib/platform", async (original) => ({
  ...await original<typeof import("../lib/platform")>(),
  invokeHost: vi.fn(),
  listenHost: vi.fn().mockResolvedValue(vi.fn()),
}));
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
  vi.mocked(invoke).mockImplementation(async (command) => command === "machine_viewer_transport" ? "ssh" : undefined);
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
  const first = vi.mocked(invoke).mock.calls.find(([command]) => command === "machine_viewer_open")?.[1] as { connection_id: string } | undefined;
  expect(first).toMatchObject({ machine: { kind: "ssh", alias: "build-box" }, connection_id: expect.any(String) });
  expect(invoke).toHaveBeenCalledWith("machine_viewer_request", { connection_id: first?.connection_id, command: "list_rpc_runtimes", payload: {} });

  fireEvent.click(screen.getByRole("button", { name: /build-box.*connection settings/i }));
  expect(screen.getByRole("dialog")).toHaveTextContent("SSH");
  fireEvent.click(screen.getByRole("button", { name: "Disconnect" }));
  expect(await screen.findByRole("button", { name: "Open SSH machine build-box" })).toBeInTheDocument();
  await waitFor(() => expect(invoke).toHaveBeenCalledWith("machine_viewer_close", { connection_id: first?.connection_id }));
  view.unmount();

  render(<DesktopWorkspace />);
  expect(await screen.findByText("Remote sessions opened on build-box")).toBeInTheDocument();
  const opens = vi.mocked(invoke).mock.calls.filter(([command]) => command === "machine_viewer_open");
  expect(opens).toHaveLength(2);
  expect(opens[1][1]).toEqual({ machine: { kind: "ssh", alias: "build-box" }, connection_id: expect.any(String) });
  expect(opens[1][1]).not.toEqual(first);
  expect(initializeLocalViewer).not.toHaveBeenCalled();
});

it("keeps the remembered machine when opening an unsaved SSH alias fails", async () => {
  vi.mocked(invoke).mockImplementation(async (command) => {
    if (command === "machine_viewer_transport") return "ssh";
    if (command === "machine_viewer_open") throw new Error("Tokn is unavailable on this SSH host.");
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
    if (command === "machine_viewer_transport") return Promise.resolve("ssh");
    if (command === "machine_viewer_listen") return new Promise((resolve) => { ready = () => resolve(undefined); });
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

it("answers sequential SSH challenges and clears each response before sending it", async () => {
  let prompt_event!: (event: { payload: unknown }) => void;
  let finish_open!: () => void;
  let finish_password!: () => void;
  vi.mocked(listenHost).mockImplementationOnce(async (event, handler, scope) => {
    expect(event).toBe("ssh-viewer-prompt");
    expect(scope).toBe("current_window");
    prompt_event = handler as typeof prompt_event;
    return vi.fn<() => void>();
  });
  vi.mocked(invoke).mockImplementation((command, payload) => {
    if (command === "machine_viewer_transport") return Promise.resolve("ssh");
    if (command === "machine_viewer_open") return new Promise((resolve) => { finish_open = () => resolve(undefined); });
    if (command === "ssh_viewer_answer" && payload?.prompt_id === "password") {
      return new Promise((resolve) => { finish_password = () => resolve(undefined); });
    }
    return Promise.resolve(undefined);
  });
  render(<DesktopWorkspace />);
  fireEvent.click(await screen.findByRole("button", { name: "Add SSH machine" }));
  fireEvent.change(screen.getByRole("textbox", { name: "SSH alias" }), { target: { value: "build-box" } });
  fireEvent.click(screen.getByRole("button", { name: "Connect" }));
  await waitFor(() => expect(finish_open).toBeDefined());
  const connection_id = vi.mocked(invoke).mock.calls.find(([command]) => command === "machine_viewer_open")?.[1]?.connection_id;
  act(() => prompt_event({ payload: { connection_id, prompt_id: "password", kind: "input", text: "Password:" } }));
  const password = screen.getByLabelText("Password:");
  expect(password).toHaveAttribute("type", "password");
  expect(password).toHaveFocus();
  fireEvent.change(password, { target: { value: "fixture-password" } });
  fireEvent.click(screen.getByRole("button", { name: "Continue" }));
  expect(password).toHaveValue("");
  expect(invoke).toHaveBeenCalledWith("ssh_viewer_answer", { connection_id, prompt_id: "password", answer: "fixture-password" });
  expect(readMachinePreferences().selected_machine).toBeNull();

  // OpenSSH can deliver the next question before the first IPC answer returns.
  act(() => prompt_event({ payload: { connection_id, prompt_id: "code", kind: "input", text: "Verification code:" } }));
  await act(async () => finish_password());
  const code = screen.getByLabelText("Verification code:");
  expect(code).toHaveFocus();
  expect(code).toHaveValue("");
  fireEvent.change(code, { target: { value: "012345" } });
  fireEvent.click(screen.getByRole("button", { name: "Continue" }));
  expect(invoke).toHaveBeenCalledWith("ssh_viewer_answer", { connection_id, prompt_id: "code", answer: "012345" });
  act(() => prompt_event({ payload: { connection_id, prompt_id: "confirm", kind: "confirm", text: "Use this security key?" } }));
  expect(screen.getByRole("form", { name: "SSH sign-in" })).toHaveAccessibleDescription("Use this security key?");
  expect(screen.getByRole("button", { name: "Decline" })).toHaveFocus();
  fireEvent.click(screen.getByRole("button", { name: "Approve" }));
  expect(invoke).toHaveBeenCalledWith("ssh_viewer_answer", { connection_id, prompt_id: "confirm", answer: "yes" });
  await act(async () => finish_open());
  expect(await screen.findByText("Remote sessions opened on build-box")).toBeInTheDocument();
  expect(readMachinePreferences().selected_machine).toEqual({ kind: "ssh", alias: "build-box" });
  expect(JSON.stringify(localStorage)).not.toMatch(/fixture-password|012345/);
});

it("cancels the pending SSH login without sending an unfinished response", async () => {
  let prompt_event!: (event: { payload: unknown }) => void;
  let finish_open!: () => void;
  vi.mocked(listenHost).mockImplementationOnce(async (_event, handler) => {
    prompt_event = handler as typeof prompt_event;
    return vi.fn<() => void>();
  });
  vi.mocked(invoke).mockImplementation((command) => {
    if (command === "machine_viewer_transport") return Promise.resolve("ssh");
    if (command === "machine_viewer_open") return new Promise((resolve) => { finish_open = () => resolve(undefined); });
    return Promise.resolve(undefined);
  });
  rememberMachine(readMachinePreferences(), { kind: "ssh", alias: "build-box" });
  render(<DesktopWorkspace />);
  await waitFor(() => expect(finish_open).toBeDefined());
  const connection_id = vi.mocked(invoke).mock.calls.find(([command]) => command === "machine_viewer_open")?.[1]?.connection_id;
  const prompt = { connection_id, prompt_id: "password", kind: "input", text: "Password:" };
  act(() => prompt_event({ payload: prompt }));
  fireEvent.change(screen.getByLabelText("Password:"), { target: { value: "unfinished" } });
  fireEvent.click(screen.getByRole("button", { name: "Cancel" }));
  expect(screen.getByRole("heading", { name: "Machines" })).toBeInTheDocument();
  await act(async () => { prompt_event({ payload: { ...prompt, prompt_id: "late" } }); finish_open(); });
  expect(screen.queryByLabelText("Password:")).not.toBeInTheDocument();
  expect(invoke).toHaveBeenCalledWith("machine_viewer_close", { connection_id });
  expect(vi.mocked(invoke).mock.calls.some(([command]) => command === "ssh_viewer_answer")).toBe(false);
});

it("keeps the picker available on a desktop without native SSH support", async () => {
  vi.mocked(invoke).mockResolvedValue(false);
  rememberMachine(readMachinePreferences(), { kind: "ssh", alias: "build-box" });
  render(<DesktopWorkspace />);
  expect(await screen.findByRole("heading", { name: "Machines" })).toBeInTheDocument();
  expect(screen.queryByRole("button", { name: "Add SSH machine" })).not.toBeInTheDocument();
  expect(invoke).not.toHaveBeenCalledWith("machine_viewer_open", expect.anything());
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

it("lists installed WSL distributions, remembers a ready host, and reopens it through a fresh connection", async () => {
  const machine = { kind: "wsl", distribution: "Ubuntu Work" };
  let names = ["Debian"];
  let ready!: () => void;
  vi.mocked(invoke).mockImplementation(async (command) => {
    if (command === "machine_viewer_transport") return "wsl";
    if (command === "wsl_distributions") return names;
    if (command === "machine_viewer_listen") return new Promise((resolve) => { ready = () => resolve(undefined); });
  });
  const desktop = render(<StrictMode><DesktopWorkspace /></StrictMode>);
  expect(await screen.findByRole("button", { name: "Open WSL machine Debian" })).toBeInTheDocument();
  expect(screen.queryByRole("button", { name: "Add SSH machine" })).not.toBeInTheDocument();
  expect(invoke).not.toHaveBeenCalledWith("machine_viewer_open", expect.anything());
  names = ["Ubuntu Work", "Debian"];
  fireEvent.click(screen.getByRole("button", { name: "Refresh WSL distributions" }));
  fireEvent.click(await screen.findByRole("button", { name: "Open WSL machine Ubuntu Work" }));
  await waitFor(() => expect(ready).toBeDefined());
  expect(screen.getByRole("status")).toHaveTextContent("Connecting to Tokn in WSL");
  expect(readMachinePreferences().selected_machine).toBeNull();
  expect(listenHost).not.toHaveBeenCalledWith("ssh-viewer-prompt", expect.anything(), expect.anything());
  await act(async () => ready());
  expect(await screen.findByText("Remote sessions opened on Ubuntu Work")).toBeInTheDocument();
  expect(initializeLocalViewer).not.toHaveBeenCalled();
  expect(readMachinePreferences()).toEqual({ version: 1, selected_machine: machine, hub_urls: [] });
  expect(viewerStorageScope()).toBe("wsl:Ubuntu Work");
  const first = vi.mocked(invoke).mock.calls.find(([command]) => command === "machine_viewer_open")?.[1];
  expect(first).toEqual({ machine, connection_id: expect.any(String) });
  await invokeViewer("list_rpc_runtimes");
  expect(invoke).toHaveBeenCalledWith("machine_viewer_request", { connection_id: first?.connection_id, command: "list_rpc_runtimes", payload: {} });
  fireEvent.click(screen.getByRole("button", { name: /Connection settings/ }));
  expect(screen.getByRole("dialog")).toHaveTextContent("WSL");
  fireEvent.click(screen.getByRole("button", { name: "Disconnect" }));
  expect(await screen.findByRole("button", { name: "Open WSL machine Debian" })).toBeInTheDocument();
  expect(invoke).toHaveBeenCalledWith("machine_viewer_close", { connection_id: first?.connection_id });
  desktop.unmount();
  const previous = ready;
  render(<StrictMode><DesktopWorkspace /></StrictMode>);
  await waitFor(() => expect(ready).not.toBe(previous));
  await act(async () => ready());
  expect(await screen.findByText("Remote sessions opened on Ubuntu Work")).toBeInTheDocument();
  const opens = vi.mocked(invoke).mock.calls.filter(([command]) => command === "machine_viewer_open");
  expect(opens).toHaveLength(2);
  expect(opens[1][1]).toEqual({ machine, connection_id: expect.any(String) });
  expect(opens[1][1]?.connection_id).not.toBe(first?.connection_id);
  expect(initializeLocalViewer).not.toHaveBeenCalled();
});

it("keeps the previous selection when WSL opens fail and can refresh after discovery fails", async () => {
  let available = false;
  vi.mocked(invoke).mockImplementation(async (command) => {
    if (command === "machine_viewer_transport") return "wsl";
    if (command === "wsl_distributions") {
      if (!available) throw new Error("Could not list distributions.");
      return ["Ubuntu"];
    }
    if (command === "machine_viewer_open") throw new Error("Install Tokn in WSL.");
  });
  rememberMachine(readMachinePreferences(), selection);
  render(<DesktopWorkspace />);
  expect(await screen.findByRole("alert")).toHaveTextContent("Could not list distributions.");
  available = true;
  fireEvent.click(screen.getByRole("button", { name: "Refresh WSL distributions" }));
  fireEvent.click(await screen.findByRole("button", { name: "Open WSL machine Ubuntu" }));
  expect(await screen.findByRole("alert")).toHaveTextContent("Install Tokn in WSL.");
  expect(readMachinePreferences().selected_machine).toEqual(selection);
  expect(initializeLocalViewer).not.toHaveBeenCalled();
});

it("falls back to Machines when the remembered distribution is unsupported on this desktop", async () => {
  rememberMachine(readMachinePreferences(), { kind: "wsl", distribution: "Ubuntu" });
  render(<DesktopWorkspace />);
  expect(await screen.findByRole("button", { name: "Add SSH machine" })).toBeInTheDocument();
  expect(invoke).not.toHaveBeenCalledWith("machine_viewer_open", expect.anything());
  expect(initializeLocalViewer).not.toHaveBeenCalled();
});
