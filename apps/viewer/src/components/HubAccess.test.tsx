import { installViewerHost } from "../lib/platform";
import { createApellHost } from "../lib/apellHost";
import { StrictMode, useState, type ReactNode } from "react";
import { flushSync } from "react-dom";
import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { HubAccess } from "./HubAccess";
import { HubClient } from "../lib/hub";
import { openHubAccess, type HubAccessService } from "../lib/hubAccess";
import type { SavedHubHost } from "../lib/types";
import { RemoteClient, selectMachine, viewerStorageScope } from "../lib/transport";
vi.mock("./HostSetup", async (importOriginal) => ({ ...await importOriginal<typeof import("./HostSetup")>(), HostSetup: () => <div>Host setup</div> }));
vi.mock("../lib/hubAccess", () => ({ openHubAccess: vi.fn() }));
vi.mock("../pages/ViewerPage", () => ({ ViewerPage: ({ visible = true, connection }: { visible?: boolean; connection: ReactNode }) =>
  <div hidden={!visible}><div>Encrypted sessions</div><input aria-label="Workspace draft" />{connection}</div> }));
const host = { host_id: "550e8400-e29b-41d4-a716-446655440000", host_public_key: "H".repeat(43), machine_address: "private:workstation", name: "Workstation" };
let service: HubAccessService;
let client: RemoteClient;
let restore_host: (() => void) | undefined;
beforeEach(() => {
  client = new RemoteClient("https://hub.example/encrypted/machine", "");
  service = {
    hub_url: "https://hub.example",
    status: vi.fn().mockResolvedValue({ hosts: [host], selected_host_id: null }),
    privateAccess: vi.fn().mockResolvedValue({ roster: { device_id: "id", device_name: "My device", machines: [host] } }),
    dispose: vi.fn(),
    connect: vi.fn().mockResolvedValue(client),
    presence: vi.fn().mockImplementation(async (host_ids: string[]) => ({ machines: host_ids.map((host_id) => ({ host_id, online: true })) })),
  };
  vi.mocked(openHubAccess).mockResolvedValue(service);
});
afterEach(() => { cleanup(); restore_host?.(); restore_host = undefined; selectMachine(); Reflect.deleteProperty(window, "__TAURI_INTERNALS__"); localStorage.clear(); vi.restoreAllMocks(); vi.clearAllMocks(); });

async function ready() { await screen.findByRole("heading", { name: "Your machines" }); }
const laptop = { ...host, host_id: "550e8400-e29b-41d4-a716-446655440001", machine_address: "private:laptop", name: "Laptop" };

it("shows initial connection progress without an address form and disposes a canceled late service", async () => {
  let finish!: (result: HubAccessService) => void;
  vi.mocked(openHubAccess).mockImplementationOnce(() => new Promise((resolve) => { finish = resolve; }));
  service.dispose = vi.fn();
  const on_hub_ready = vi.fn();
  render(<HubAccess initial_hub_url="https://hub.example" on_hub_ready={on_hub_ready} />);
  expect(screen.getByRole("heading", { name: "Connecting to your Hub" })).toBeInTheDocument();
  expect(screen.getByText(/hub\.example/)).toBeInTheDocument();
  expect(screen.getByRole("status")).toHaveTextContent(/loading|connecting/i);
  expect(screen.queryByLabelText("Hub address")).not.toBeInTheDocument();
  expect(screen.queryByRole("button", { name: "Connect to Hub" })).not.toBeInTheDocument();
  fireEvent.click(screen.getByRole("button", { name: "Cancel" }));
  expect(screen.getByRole("heading", { name: "Connect to your Hub" })).toBeInTheDocument();
  expect(screen.getByLabelText("Hub address")).toHaveValue("https://hub.example");
  expect(screen.getByRole("button", { name: "Connect to Hub" })).toBeEnabled();
  fireEvent.change(screen.getByLabelText("Hub address"), { target: { value: "https://edited.example" } });
  await act(async () => { finish(service); });
  expect(service.dispose).toHaveBeenCalledOnce();
  expect(service.status).not.toHaveBeenCalled();
  expect(on_hub_ready).not.toHaveBeenCalled();
  expect(screen.getByLabelText("Hub address")).toHaveValue("https://edited.example");
  expect(screen.queryByRole("button", { name: "Add machine" })).not.toBeInTheDocument();
  expect(screen.queryByRole("alert")).not.toBeInTheDocument();
});

it.each(["resolves", "rejects"])("ignores canceled initial status that %s while a newer Hub connection is pending", async (outcome) => {
  Object.defineProperty(window, "__TAURI_INTERNALS__", { value: {}, configurable: true });
  let finish_status!: (result: Awaited<ReturnType<HubAccessService["status"]>>) => void;
  let fail_status!: (error: Error) => void;
  vi.mocked(service.status).mockImplementationOnce(() => new Promise((resolve, reject) => { finish_status = resolve; fail_status = reject; }));
  service.dispose = vi.fn();
  const next = { ...service, hub_url: "https://other.example", status: vi.fn().mockResolvedValue({ hosts: [], selected_host_id: null }), dispose: vi.fn() };
  let finish_next!: (result: HubAccessService) => void;
  vi.mocked(openHubAccess).mockResolvedValueOnce(service).mockImplementationOnce(() => new Promise((resolve) => { finish_next = resolve; }));
  const on_hub_ready = vi.fn();
  const on_machine_open = vi.fn();
  render(<HubAccess initial_hub_url="https://hub.example" on_hub_ready={on_hub_ready} on_machine_open={on_machine_open} />);
  await waitFor(() => expect(service.status).toHaveBeenCalledOnce());
  fireEvent.click(screen.getByRole("button", { name: "Cancel" }));
  fireEvent.change(screen.getByLabelText("Hub address"), { target: { value: next.hub_url } });
  fireEvent.click(screen.getByRole("button", { name: "Connect to Hub" }));
  expect(openHubAccess).toHaveBeenLastCalledWith(next.hub_url);
  await act(async () => {
    if (outcome === "resolves") finish_status({ hosts: [host], selected_host_id: host.host_id });
    else fail_status(new Error("Abandoned Hub failed"));
  });
  expect(service.dispose).toHaveBeenCalledOnce();
  expect(service.connect).not.toHaveBeenCalled();
  expect(on_hub_ready).not.toHaveBeenCalled();
  expect(on_machine_open).not.toHaveBeenCalled();
  expect(screen.getByRole("heading", { name: "Connecting to your Hub" })).toBeInTheDocument();
  expect(screen.getByRole("button", { name: "Cancel" })).toBeEnabled();
  expect(screen.queryByLabelText("Hub address")).not.toBeInTheDocument();
  expect(screen.queryByRole("alert")).not.toBeInTheDocument();
  await act(async () => { finish_next(next); });
  await ready();
  expect(screen.getByRole("region", { name: "Current Hub" })).toHaveTextContent(next.hub_url);
  expect(on_hub_ready).toHaveBeenCalledExactlyOnceWith(next.hub_url);
  expect(next.dispose).not.toHaveBeenCalled();
});

it("offers a compact initial connection failure and retries the same Hub", async () => {
  let finish!: (result: HubAccessService) => void;
  vi.mocked(openHubAccess).mockRejectedValueOnce(new Error("Hub unavailable"))
    .mockImplementationOnce(() => new Promise((resolve) => { finish = resolve; }));
  render(<HubAccess initial_hub_url="https://hub.example" />);
  expect(await screen.findByRole("heading", { name: "Couldn’t connect to your Hub" })).toBeInTheDocument();
  expect(screen.getByRole("alert")).toHaveTextContent("Hub unavailable");
  expect(screen.queryByLabelText("Hub address")).not.toBeInTheDocument();
  expect(screen.getByRole("button", { name: "Change Hub" })).toBeEnabled();
  fireEvent.click(screen.getByRole("button", { name: "Try again" }));
  expect(screen.getByRole("heading", { name: "Connecting to your Hub" })).toBeInTheDocument();
  expect(screen.queryByRole("alert")).not.toBeInTheDocument();
  expect(openHubAccess).toHaveBeenCalledTimes(2);
  expect(openHubAccess).toHaveBeenLastCalledWith("https://hub.example");
  await act(async () => { finish(service); });
  await ready();
  expect(screen.queryByRole("heading", { name: "Connecting to your Hub" })).not.toBeInTheDocument();
  expect(screen.queryByLabelText("Hub address")).not.toBeInTheDocument();
});

it("lets the user edit the Hub address after initial connection failure", async () => {
  const next = { ...service, hub_url: "https://other.example" };
  vi.mocked(openHubAccess).mockRejectedValueOnce(new Error("Hub unavailable")).mockResolvedValueOnce(next);
  render(<HubAccess initial_hub_url="https://hub.example" />);
  fireEvent.click(await screen.findByRole("button", { name: "Change Hub" }));
  expect(screen.getByRole("heading", { name: "Connect to your Hub" })).toBeInTheDocument();
  expect(screen.getByLabelText("Hub address")).toHaveValue("https://hub.example");
  expect(screen.getByLabelText("Hub address")).toBeEnabled();
  fireEvent.change(screen.getByLabelText("Hub address"), { target: { value: next.hub_url } });
  fireEvent.click(screen.getByRole("button", { name: "Connect to Hub" }));
  await ready();
  expect(openHubAccess).toHaveBeenLastCalledWith(next.hub_url);
  expect(screen.getByRole("region", { name: "Current Hub" })).toHaveTextContent(next.hub_url);
  expect(screen.queryByRole("alert")).not.toBeInTheDocument();
});

it("applet first launch waits for a Hub address without trying a placeholder URL", () => {
  restore_host = installViewerHost(createApellHost({ invoke: vi.fn(), onEvent: () => () => {} }));
  render(<HubAccess initial_hub_url="https://" startup_host_id={null} />);
  expect(screen.getByRole("heading", { name: "Connect to your Hub" })).toBeInTheDocument();
  expect(screen.getByLabelText("Hub address")).toHaveValue("https://");
  expect(screen.getByRole("button", { name: "Connect to Hub" })).toBeEnabled();
  expect(openHubAccess).not.toHaveBeenCalled();
  expect(screen.queryByRole("alert")).not.toBeInTheDocument();
});


it("approves an applet with a single Hub viewer code", async () => {
  restore_host = installViewerHost(createApellHost({ invoke: vi.fn(), onEvent: () => () => {} }));
  vi.mocked(service.privateAccess).mockResolvedValueOnce({ roster: null });
  render(<HubAccess initial_hub_url={service.hub_url} />);
  fireEvent.change(await screen.findByLabelText("Viewer code"), { target: { value: "viewer-code" } });
  expect(screen.queryByText("Sign in with passkey")).not.toBeInTheDocument();
  expect(screen.queryByText("Host setup")).not.toBeInTheDocument();
  fireEvent.click(screen.getByRole("button", { name: "Pair this device" }));
  await ready();
  expect(service.privateAccess).toHaveBeenLastCalledWith(expect.any(AbortSignal), { code: "viewer-code", name: "My Viewer" });
  expect(screen.getByRole("button", { name: "Open Workstation" })).toBeEnabled();
});
it("applet reopens a remembered machine using its native pairing", async () => {
  restore_host = installViewerHost(createApellHost({ invoke: vi.fn(), onEvent: () => () => {} }));
  vi.mocked(service.status).mockResolvedValue({ hosts: [host], selected_host_id: host.host_id });
  render(<HubAccess initial_hub_url="https://hub.example" startup_host_id={host.host_id} />);
  expect(await screen.findByText("Encrypted sessions")).toBeInTheDocument();
  expect(service.connect).toHaveBeenCalledWith(host, expect.any(AbortSignal));
  fireEvent.click(screen.getByRole("button", { name: /connection settings/i }));
  fireEvent.click(screen.getByRole("button", { name: "Machines" }));
  expect(await screen.findByRole("button", { name: "Forget this device" })).toBeEnabled();
});

it("retains the browser viewer and its drafts while navigating away, then releases it on disconnect", async () => {
  vi.mocked(service.status).mockResolvedValue({ hosts: [host], selected_host_id: null });
  const close = vi.spyOn(client, "close");
  const listen = vi.spyOn(client, "setStateListener");
  render(<StrictMode><HubAccess initial_hub_url="https://hub.example" /></StrictMode>);
  await ready();
  expect(screen.getByRole("link", { name: "Hub administration" })).toHaveAttribute("href", "/admin");
  fireEvent.click(screen.getByRole("button", { name: "Open Workstation" }));
  expect(await screen.findByText("Encrypted sessions")).toBeInTheDocument();
  fireEvent.click(screen.getByRole("button", { name: /connection settings/i }));
  expect(screen.getByRole("dialog")).toHaveTextContent("private:workstation");
  expect(screen.getByRole("dialog")).toHaveTextContent("https://hub.example");
  expect(screen.getByRole("dialog")).toHaveTextContent("End-to-end encrypted");
  fireEvent.change(screen.getByLabelText("Workspace draft"), { target: { value: "In progress" } });
  fireEvent.click(screen.getByRole("button", { name: "Machines" }));
  expect(close).not.toHaveBeenCalled();
  expect(screen.getByText("Encrypted sessions")).not.toBeVisible();
  act(() => listen.mock.calls[0][0]("reconnecting"));
  fireEvent.click(await screen.findByRole("button", { name: "Resume Workstation" }));
  await waitFor(() => expect(screen.getByText("Encrypted sessions")).toBeVisible());
  expect(screen.getByLabelText("Workspace draft")).toHaveValue("In progress");
  expect(service.connect).toHaveBeenCalledOnce();
  expect(screen.queryByRole("dialog")).not.toBeInTheDocument();
  fireEvent.click(screen.getByRole("button", { name: /Reconnecting.*Connection settings/i }));
  fireEvent.click(screen.getByRole("button", { name: "Disconnect machine" }));
  expect(await screen.findByRole("button", { name: "Open Workstation" })).toBeVisible();
  expect(close).toHaveBeenCalledOnce();
});

it("releases a parked machine on device removal or machine change", async () => {
  const other = laptop;
  const status = { hosts: [host, other], selected_host_id: null };
  vi.mocked(service.status).mockResolvedValue(status);
  vi.mocked(service.privateAccess).mockResolvedValue({ roster: { device_id: "id", device_name: "My Viewer", machines: status.hosts } });
  const other_client = new RemoteClient("https://hub.example/encrypted/other", "");
  vi.mocked(service.connect).mockResolvedValueOnce(client).mockResolvedValueOnce(other_client);
  const first_close = vi.spyOn(client, "close");
  const other_close = vi.spyOn(other_client, "close");
  render(<HubAccess initial_hub_url="https://hub.example" />);
  for (const label of ["Workstation", "Laptop"]) {
    fireEvent.click(await screen.findByRole("button", { name: `Open ${label}` }));
    fireEvent.click(await screen.findByRole("button", { name: /connection settings/i }));
    fireEvent.click(screen.getByRole("button", { name: "Machines" }));
  }
  expect(first_close).toHaveBeenCalledOnce();
  expect(other_close).not.toHaveBeenCalled();
  vi.mocked(service.privateAccess).mockResolvedValue({ roster: null });
  fireEvent.click(screen.getByRole("button", { name: "Forget this device" }));
  fireEvent.click(screen.getByRole("button", { name: "Confirm removal" }));
  await waitFor(() => expect(other_close).toHaveBeenCalledOnce());
  expect(screen.queryByText("Encrypted sessions")).not.toBeInTheDocument();
});

it("does not navigate back to a machine when a connection finishes after leaving the gallery", async () => {
  vi.mocked(service.status).mockResolvedValue({ hosts: [host], selected_host_id: null });
  let finish!: (value: RemoteClient) => void;
  vi.mocked(service.connect).mockImplementation(() => new Promise((resolve) => { finish = resolve; }));
  const close = vi.spyOn(client, "close");
  const browser_view = { host_id: null, on_change: vi.fn() };
  const props = { browser_view, initial_hub_url: "https://hub.example" };
  const view = render(<HubAccess {...props} />);
  fireEvent.click(await screen.findByRole("button", { name: "Open Workstation" }));
  view.rerender(<HubAccess {...props} visible={false} />);
  await act(async () => finish(client));
  expect(browser_view.on_change).not.toHaveBeenCalled();
  expect(close).toHaveBeenCalledOnce();
  view.rerender(<HubAccess {...props} />);
  expect(await screen.findByRole("button", { name: "Open Workstation" })).toBeEnabled();
  expect(openHubAccess).toHaveBeenCalledOnce();
});

it("completes the opening gesture before publishing the browser route", async () => {
  function RoutedAccess() {
    const [host_id, setHostId] = useState<string | null>(null);
    return <HubAccess initial_hub_url="https://hub.example" browser_view={{
      host_id, on_change: (id) => flushSync(() => setHostId(id)),
    }} />;
  }
  vi.mocked(service.status).mockResolvedValue({ hosts: [host], selected_host_id: null });
  render(<RoutedAccess />);
  fireEvent.click(await screen.findByRole("button", { name: "Open Workstation" }));
  fireEvent.click(await screen.findByRole("button", { name: /connection settings/i }));
  expect(screen.getByRole("dialog")).not.toHaveTextContent(/connection canceled/i);
  expect(vi.mocked(service.connect).mock.calls[0][1].aborted).toBe(false);
});

it("checks the current saved pin before revealing a machine through browser history", async () => {
  vi.mocked(service.status).mockResolvedValue({ hosts: [host], selected_host_id: null });
  const close = vi.spyOn(client, "close");
  const on_change = vi.fn();
  const access = (host_id: string | null) => <HubAccess initial_hub_url="https://hub.example" browser_view={{ host_id, on_change }} />;
  const view = render(access(null));
  fireEvent.click(await screen.findByRole("button", { name: "Open Workstation" }));
  await waitFor(() => expect(on_change).toHaveBeenCalledWith(host.host_id));
  view.rerender(access(host.host_id));
  await waitFor(() => expect(screen.getByText("Encrypted sessions")).toBeVisible());
  view.rerender(access(null));
  vi.mocked(service.status).mockResolvedValue({ hosts: [], selected_host_id: null });
  view.rerender(access(host.host_id));
  expect(screen.getByText("Encrypted sessions")).not.toBeVisible();
  await waitFor(() => expect(close).toHaveBeenCalledOnce());
  expect(screen.queryByText("Encrypted sessions")).not.toBeInTheDocument();
  expect(service.connect).toHaveBeenCalledOnce();
});

it("rejects a connection if its saved pin changes while opening", async () => {
  const status = { hosts: [host], selected_host_id: null };
  vi.mocked(service.status).mockResolvedValueOnce(status).mockResolvedValue({
    ...status, hosts: [{ ...host, host_public_key: "K".repeat(43) }],
  });
  const close = vi.spyOn(client, "close");
  const on_change = vi.fn();
  render(<HubAccess initial_hub_url="https://hub.example" browser_view={{ host_id: null, on_change }} />);
  fireEvent.click(await screen.findByRole("button", { name: "Open Workstation" }));
  expect(await screen.findByRole("alert")).toHaveTextContent(/machine access changed/i);
  expect(on_change).not.toHaveBeenCalled();
  expect(close).toHaveBeenCalledOnce();
  expect(screen.queryByText("Encrypted sessions")).not.toBeInTheDocument();
});

it("cancels abandoned startup and rejects a late connection after unmount", async () => {
  Object.defineProperty(window, "__TAURI_INTERNALS__", { value: {}, configurable: true });
  let resolve_connection!: (client: RemoteClient) => void;
  vi.mocked(service.connect).mockImplementation(() => new Promise((resolve) => { resolve_connection = resolve; }));
  vi.mocked(service.status).mockResolvedValue({ hosts: [host], selected_host_id: host.host_id });
  const close = vi.spyOn(client, "close");
  const view = render(<HubAccess initial_hub_url="https://hub.example" />);
  await waitFor(() => expect(service.connect).toHaveBeenCalled());
  const signal = vi.mocked(service.connect).mock.calls[0][1];
  view.unmount(); expect(signal.aborted).toBe(true);
  resolve_connection(client);
  await waitFor(() => expect(close).toHaveBeenCalledOnce());
});

it("preserves a successor machine when an old picker's delayed cleanup runs", async () => {
  Object.defineProperty(window, "__TAURI_INTERNALS__", { value: {}, configurable: true });
  service.dispose = vi.fn();
  vi.mocked(service.status).mockResolvedValue({ hosts: [host], selected_host_id: host.host_id });
  const old_close = vi.spyOn(client, "close");
  const view = render(<HubAccess initial_hub_url="https://hub.example" />);
  expect(await screen.findByText("Encrypted sessions")).toBeInTheDocument();
  view.unmount();
  const successor = new RemoteClient("https://other.example/encrypted/successor", "");
  const successor_close = vi.spyOn(successor, "close");
  selectMachine(successor);
  await Promise.resolve();
  expect(viewerStorageScope()).toBe(successor.endpoint);
  expect(successor_close).not.toHaveBeenCalled();
  expect(old_close).toHaveBeenCalledOnce();
  expect(service.dispose).toHaveBeenCalledOnce();
});

it("cancels a remembered reconnect and ignores its late connection", async () => {
  Object.defineProperty(window, "__TAURI_INTERNALS__", { value: {}, configurable: true });
  let resolve_connection!: (client: RemoteClient) => void;
  vi.mocked(service.connect).mockImplementation(() => new Promise((resolve) => { resolve_connection = resolve; }));
  vi.mocked(service.status).mockResolvedValue({ hosts: [host], selected_host_id: host.host_id });
  const close = vi.spyOn(client, "close");
  const on_machine_open = vi.fn();
  render(<HubAccess initial_hub_url="https://hub.example" on_machine_open={on_machine_open} />);
  expect(await screen.findByText("Connecting to machine…")).toBeInTheDocument();
  const signal = vi.mocked(service.connect).mock.calls[0][1];
  fireEvent.click(screen.getByRole("button", { name: "Cancel" }));
  expect(signal.aborted).toBe(true);
  expect(screen.getByRole("button", { name: "Open Workstation" })).toBeEnabled();
  resolve_connection(client);
  await waitFor(() => expect(close).toHaveBeenCalledOnce());
  expect(screen.queryByText("Encrypted sessions")).not.toBeInTheDocument();
  expect(on_machine_open).not.toHaveBeenCalled();
});

it("keeps a failed remembered machine available for an explicit retry without pairing again", async () => {
  Object.defineProperty(window, "__TAURI_INTERNALS__", { value: {}, configurable: true });
  vi.mocked(service.status).mockResolvedValue({ hosts: [host], selected_host_id: host.host_id });
  vi.mocked(service.connect).mockRejectedValueOnce(new Error("Machine is offline"));
  render(<HubAccess initial_hub_url="https://hub.example" />);
  expect(await screen.findByRole("alert")).toHaveTextContent("Machine is offline");
  expect(screen.getByRole("button", { name: "Open Workstation" })).toBeEnabled();
  expect(service.connect).toHaveBeenCalledOnce();
  fireEvent.click(screen.getByRole("button", { name: "Open Workstation" }));
  expect(await screen.findByText("Encrypted sessions")).toBeInTheDocument();
  expect(service.connect).toHaveBeenCalledTimes(2);
});

it("keeps a long machine address visible beside a concise accessible open action", async () => {
  const machine_address = `private:${"b".repeat(63)}`;
  vi.mocked(service.privateAccess).mockResolvedValue({ roster: { device_id: "id", device_name: "My device", machines: [{ ...host, machine_address }] } });
  render(<HubAccess initial_hub_url="https://hub.example" />); await ready();
  expect(screen.getByText(machine_address)).toBeInTheDocument();
  expect(screen.getByRole("button", { name: "Open Workstation" })).toHaveTextContent(/^Open$/);
});

it("disables the Hub editor during a machine connection and restores its draft after failure", async () => {
  Object.defineProperty(window, "__TAURI_INTERNALS__", { value: {}, configurable: true });
  vi.mocked(service.status).mockResolvedValue({ hosts: [host], selected_host_id: null });
  let fail_connection!: (error: Error) => void;
  vi.mocked(service.connect).mockImplementationOnce(() => new Promise<RemoteClient>((_resolve, reject) => { fail_connection = reject; }));
  render(<HubAccess initial_hub_url="https://hub.example" startup_host_id={null} />); await ready();
  fireEvent.click(screen.getByRole("button", { name: "Change Hub" }));
  const hub_address = screen.getByLabelText("Hub address");
  fireEvent.change(hub_address, { target: { value: "https://other.example" } });
  fireEvent.click(screen.getByRole("button", { name: "Open Workstation" }));
  const signal = vi.mocked(service.connect).mock.calls[0][1];
  expect(hub_address).toBeDisabled();
  expect(screen.getByRole("button", { name: "Connect to Hub" })).toBeDisabled();
  expect(screen.getByRole("button", { name: "Keep current Hub" })).toBeDisabled();
  fireEvent.submit(hub_address.closest("form")!);
  expect(openHubAccess).toHaveBeenCalledOnce();
  expect(signal.aborted).toBe(false);
  expect(screen.getByText("Connecting to machine…")).toBeInTheDocument();
  await act(async () => { fail_connection(new Error("Machine unavailable")); });
  expect(screen.getByRole("alert")).toHaveTextContent("Machine unavailable");
  expect(hub_address).toBeEnabled();
  expect(hub_address).toHaveValue("https://other.example");
  expect(screen.getByRole("button", { name: "Connect to Hub" })).toBeEnabled();
  expect(screen.getByRole("button", { name: "Keep current Hub" })).toBeEnabled();
  expect(screen.getByRole("region", { name: "Current Hub" })).toHaveTextContent("https://hub.example");
});

it("separates a draft Hub address and removes the previous service after a failed switch", async () => {
  Object.defineProperty(window, "__TAURI_INTERNALS__", { value: {}, configurable: true });
  vi.mocked(service.status).mockResolvedValue({ hosts: [host], selected_host_id: null });
  vi.mocked(openHubAccess).mockResolvedValueOnce(service).mockRejectedValueOnce(new Error("New Hub unavailable"));
  render(<HubAccess initial_hub_url="https://hub.example" />); await ready();
  expect(screen.queryByLabelText("Hub address")).not.toBeInTheDocument();
  fireEvent.click(screen.getByRole("button", { name: "Change Hub" }));
  fireEvent.change(screen.getByLabelText("Hub address"), { target: { value: "https://other.example" } });
  expect(screen.getByRole("region", { name: "Current Hub" })).toHaveTextContent("https://hub.example");
  fireEvent.click(screen.getByRole("button", { name: "Connect to Hub" }));
  expect(await screen.findByRole("alert")).toHaveTextContent("New Hub unavailable");
  expect(screen.queryByRole("button", { name: "Open Workstation" })).not.toBeInTheDocument();
  expect(screen.queryByRole("region", { name: "Current Hub" })).not.toBeInTheDocument();
  expect(screen.queryByLabelText("Hub address")).not.toBeInTheDocument();
  fireEvent.click(screen.getByRole("button", { name: "Change Hub" }));
  expect(screen.getByLabelText("Hub address")).toHaveValue("https://other.example");
});

it("opens the desktop picker without a Hub and leaves This machine available", () => {
  Object.defineProperty(window, "__TAURI_INTERNALS__", { value: {}, configurable: true });
  const on_local = vi.fn();
  render(<HubAccess initial_hub_url="" startup_host_id={null} on_local={on_local} />);
  expect(screen.getByRole("heading", { name: "Machines" })).toBeInTheDocument();
  expect(screen.getByRole("heading", { name: "This machine" })).toBeInTheDocument();
  expect(openHubAccess).not.toHaveBeenCalled(); expect(service.connect).not.toHaveBeenCalled();
  fireEvent.click(screen.getByRole("button", { name: "Open This machine" }));
  expect(on_local).toHaveBeenCalledOnce();
  expect(screen.queryByText("Encrypted sessions")).not.toBeInTheDocument();
});

it("leaves This machine available after a Hub failure and exposes local retry feedback", async () => {
  Object.defineProperty(window, "__TAURI_INTERNALS__", { value: {}, configurable: true });
  vi.mocked(openHubAccess).mockRejectedValueOnce(new Error("Hub unavailable"));
  const on_local = vi.fn();
  render(<HubAccess initial_hub_url="https://hub.example" startup_host_id={null} on_local={on_local} local_error="This machine could not open its index." />);
  expect(await screen.findByText("Hub unavailable")).toBeInTheDocument();
  expect(screen.getByText("This machine could not open its index.")).toBeInTheDocument();
  expect(screen.getByRole("button", { name: "Open This machine" })).toHaveTextContent("Retry");
  fireEvent.click(screen.getByRole("button", { name: "Open This machine" }));
  expect(on_local).toHaveBeenCalledOnce();
});

it("honors picker startup instead of the Hub's remembered selected host", async () => {
  Object.defineProperty(window, "__TAURI_INTERNALS__", { value: {}, configurable: true });
  vi.mocked(service.status).mockResolvedValue({ hosts: [host], selected_host_id: host.host_id });
  const on_machine_open = vi.fn();
  render(<HubAccess initial_hub_url="https://hub.example" startup_host_id={null} on_machine_open={on_machine_open} />); await ready();
  expect(screen.getByRole("button", { name: "Open Workstation" })).toBeEnabled();
  expect(service.connect).not.toHaveBeenCalled(); expect(on_machine_open).not.toHaveBeenCalled();
});

it("opens only the explicit startup UUID and reports successful selection with its Hub", async () => {
  Object.defineProperty(window, "__TAURI_INTERNALS__", { value: {}, configurable: true });
  const other = { ...host, host_id: "550e8400-e29b-41d4-a716-446655440001", machine_address: "private:laptop" };
  vi.mocked(service.status).mockResolvedValue({ hosts: [host, other], selected_host_id: other.host_id });
  const on_machine_open = vi.fn();
  const on_hub_ready = vi.fn();
  render(<HubAccess initial_hub_url="https://hub.example" startup_host_id={host.host_id} on_machine_open={on_machine_open} on_hub_ready={on_hub_ready} />);
  expect(await screen.findByText("Encrypted sessions")).toBeInTheDocument();
  expect(service.connect).toHaveBeenCalledWith(host, expect.any(AbortSignal));
  expect(on_machine_open).toHaveBeenCalledOnce();
  expect(on_machine_open).toHaveBeenCalledWith({ kind: "hub", hub_url: "https://hub.example", host_id: host.host_id });
  expect(on_hub_ready).toHaveBeenCalledWith("https://hub.example");
});

it("does not substitute the Hub's last host for a missing explicit startup UUID", async () => {
  Object.defineProperty(window, "__TAURI_INTERNALS__", { value: {}, configurable: true });
  vi.mocked(service.status).mockResolvedValue({ hosts: [host], selected_host_id: host.host_id });
  const on_machine_open = vi.fn();
  render(<HubAccess initial_hub_url="https://hub.example" startup_host_id="550e8400-e29b-41d4-a716-446655440099" on_machine_open={on_machine_open} />); await ready();
  expect(screen.getByText(/selected machine is no longer available/)).toBeInTheDocument();
  expect(service.connect).not.toHaveBeenCalled(); expect(on_machine_open).not.toHaveBeenCalled();
});

it("does not publish a failed startup selection", async () => {
  Object.defineProperty(window, "__TAURI_INTERNALS__", { value: {}, configurable: true });
  vi.mocked(service.status).mockResolvedValue({ hosts: [host], selected_host_id: host.host_id });
  vi.mocked(service.connect).mockRejectedValueOnce(new Error("Machine unavailable"));
  const on_machine_open = vi.fn();
  render(<HubAccess initial_hub_url="https://hub.example" startup_host_id={host.host_id} on_machine_open={on_machine_open} />);
  expect(await screen.findByRole("alert")).toHaveTextContent("Machine unavailable");
  expect(on_machine_open).not.toHaveBeenCalled();
});

it("keeps known Hubs accessible and loads the same UUID independently through each Hub", async () => {
  Object.defineProperty(window, "__TAURI_INTERNALS__", { value: {}, configurable: true });
  vi.mocked(service.status).mockResolvedValue({ hosts: [host], selected_host_id: host.host_id });
  const other_service = { ...service, hub_url: "https://other.example", connect: vi.fn().mockResolvedValue(client) };
  vi.mocked(openHubAccess).mockResolvedValueOnce(service).mockResolvedValueOnce(other_service);
  const on_machine_open = vi.fn();
  render(<HubAccess initial_hub_url="https://hub.example" startup_host_id={null} known_hub_urls={["https://other.example", "https://hub.example/"]} on_machine_open={on_machine_open} on_local={vi.fn()} />); await ready();
  expect(screen.getByRole("button", { name: "https://hub.example" })).toHaveAttribute("aria-pressed", "true");
  fireEvent.click(screen.getByRole("button", { name: "https://other.example" }));
  await waitFor(() => expect(screen.getByRole("region", { name: "Current Hub" })).toHaveTextContent("https://other.example"));
  expect(service.connect).not.toHaveBeenCalled(); expect(other_service.connect).not.toHaveBeenCalled();
  fireEvent.click(screen.getByRole("button", { name: "Open Workstation" }));
  expect(await screen.findByText("Encrypted sessions")).toBeInTheDocument();
  expect(other_service.connect).toHaveBeenCalledWith(host, expect.any(AbortSignal));
  expect(on_machine_open).toHaveBeenCalledWith({ kind: "hub", hub_url: "https://other.example", host_id: host.host_id });
});

it("does not reopen a machine when callbacks persist startup preferences", async () => {
  Object.defineProperty(window, "__TAURI_INTERNALS__", { value: {}, configurable: true });
  vi.mocked(service.status).mockResolvedValue({ hosts: [host], selected_host_id: null });
  const view = render(<HubAccess initial_hub_url="https://hub.example" startup_host_id={null} />); await ready();
  fireEvent.click(screen.getByRole("button", { name: "Open Workstation" }));
  expect(await screen.findByText("Encrypted sessions")).toBeInTheDocument();
  view.rerender(<HubAccess initial_hub_url="https://hub.example" startup_host_id={host.host_id} />);
  expect(service.connect).toHaveBeenCalledOnce(); expect(openHubAccess).toHaveBeenCalledOnce();
});

it("opens browser machines on demand and destroys keys on pagehide", async () => {
  service.dispose = vi.fn();
  vi.mocked(service.status).mockResolvedValue({ hosts: [host], selected_host_id: host.host_id });
  const close = vi.spyOn(client, "close");
  render(<HubAccess initial_hub_url="https://hub.example" />); await ready();
  expect(service.connect).not.toHaveBeenCalled();
  fireEvent.click(screen.getByRole("button", { name: "Open Workstation" }));
  await screen.findByText("Encrypted sessions");
  fireEvent(window, new PageTransitionEvent("pagehide"));
  expect(close).toHaveBeenCalledOnce();
  expect(service.dispose).toHaveBeenCalledOnce();
  expect(screen.queryByText("Encrypted sessions")).not.toBeInTheDocument();
});

it("requires an explicit browser selection even with a remembered startup UUID", async () => {
  vi.mocked(service.status).mockResolvedValue({ hosts: [host], selected_host_id: host.host_id });
  const on_machine_open = vi.fn();
  render(<HubAccess initial_hub_url="https://hub.example" startup_host_id={host.host_id} on_machine_open={on_machine_open} />); await ready();
  expect(screen.getByRole("button", { name: "Open Workstation" })).toBeEnabled();
  expect(service.connect).not.toHaveBeenCalled(); expect(on_machine_open).not.toHaveBeenCalled();
  expect(screen.queryByText(/selected machine is no longer saved/)).not.toBeInTheDocument();
  fireEvent.click(screen.getByRole("button", { name: "Open Workstation" }));
  expect(await screen.findByText("Encrypted sessions")).toBeInTheDocument();
  expect(on_machine_open).toHaveBeenCalledWith({ kind: "hub", hub_url: "https://hub.example", host_id: host.host_id });
});

it("opens the sole online machine directly after the owner uses a Hub passkey", async () => {
  const machine = { ...host, machine_address: "private:workstation" };
  let approved = false;
  const passkey = vi.spyOn(HubClient.prototype, "signInToMachines").mockImplementation(async () => { approved = true; });
  service.privateAccess = vi.fn(async () => ({
    roster: approved ? { device_id: "device", device_name: "Owner’s browser", machines: [machine] } : null }));
  vi.mocked(service.status).mockImplementation(async () => ({ hosts: approved ? [machine] : [], selected_host_id: null }));
  render(<HubAccess />);
  fireEvent.click(await screen.findByRole("button", { name: "Sign in with passkey" }));
  expect(await screen.findByText("Encrypted sessions")).toBeVisible();
  expect(passkey).toHaveBeenCalledTimes(1);
  expect(service.connect).toHaveBeenCalledExactlyOnceWith(machine, expect.any(AbortSignal));
});

it("lets the owner choose between two machines and opens the one requested from administration once", async () => {
  const machines = [{ ...host, machine_address: "private:studio" }, { ...host, ...laptop, machine_address: "private:laptop" }];
  const roster = { device_id: "device", device_name: "Owner’s browser", machines };
  let approved = false;
  vi.spyOn(HubClient.prototype, "signInToMachines").mockImplementation(async () => { approved = true; });
  service.privateAccess = vi.fn(async () => ({ roster: approved ? roster : null }));
  vi.mocked(service.status).mockImplementation(async () => ({ hosts: approved ? machines : [], selected_host_id: null }));
  const view = { host_id: null, on_change: vi.fn() };
  const page = render(<HubAccess browser_view={view} />);
  fireEvent.click(await screen.findByRole("button", { name: "Sign in with passkey" }));
  expect(await screen.findByRole("button", { name: "Open Laptop" })).toBeVisible();
  expect(service.connect).not.toHaveBeenCalled();
  page.rerender(<HubAccess browser_view={view} visible={false} />);
  const requested = { ...view, open_request: { host_id: machines[1].host_id } };
  page.rerender(<HubAccess browser_view={requested} />);
  await waitFor(() => expect(view.on_change).toHaveBeenCalledWith(machines[1].host_id));
  page.rerender(<HubAccess browser_view={requested} visible={false} />);
  page.rerender(<HubAccess browser_view={requested} />);
  expect(service.connect).toHaveBeenCalledExactlyOnceWith(machines[1], expect.any(AbortSignal));
});

it("approves a private device once, opens without machine sign-in and clears the active Viewer on revocation", async () => {
  const machine = { ...host, machine_address: "private:workstation" };
  let approved = false;
  const access = vi.fn<NonNullable<HubAccessService["privateAccess"]>>(async (_, action) => {
    if (action) approved = "code" in action;
    return { roster: approved ? { device_id: "device", device_name: "Test browser", machines: [machine] } : null };
  });
  service.privateAccess = access;
  vi.mocked(service.status).mockImplementation(async () => ({ hosts: approved ? [machine] : [], selected_host_id: null }));
  const on_hub_ready = vi.fn();
  render(<HubAccess on_hub_ready={on_hub_ready} />);
  fireEvent.click(await screen.findByRole("button", { name: "Use a viewer code" }));
  const name = await screen.findByLabelText("Device name");
  expect(on_hub_ready).toHaveBeenCalledExactlyOnceWith(service.hub_url);
  expect(access).toHaveBeenCalledTimes(1);
  expect(screen.queryByText("Add machine")).not.toBeInTheDocument();
  expect(screen.queryByText("Account login")).not.toBeInTheDocument();
  fireEvent.change(name, { target: { value: "Test browser" } });
  fireEvent.change(screen.getByLabelText("Viewer code"), { target: { value: "one-time-code" } });
  fireEvent.click(screen.getByRole("button", { name: "Pair this device" }));
  const open = await screen.findByRole("button", { name: "Open Workstation" });
  expect(access).toHaveBeenCalledWith(expect.any(AbortSignal), { name: "Test browser", code: "one-time-code" });
  expect(screen.queryByText("Set up discovery")).not.toBeInTheDocument();
  expect(screen.queryByText("Add machine")).not.toBeInTheDocument();
  fireEvent.click(open);
  expect(await screen.findByText("Encrypted sessions")).toBeVisible();
  expect(service.connect).toHaveBeenCalledWith(machine, expect.any(AbortSignal));
  approved = false;
  fireEvent.focus(window);
  fireEvent.click(await screen.findByRole("button", { name: "Use a viewer code" }));
  expect(await screen.findByLabelText("Viewer code")).toHaveValue("");
  expect(screen.queryByText("Encrypted sessions")).not.toBeInTheDocument();
  expect(screen.queryByText("Workstation")).not.toBeInTheDocument();
});

it("refreshes access on return from private Hub administration and recovers from a transient failure", async () => {
  const access = vi.fn<NonNullable<HubAccessService["privateAccess"]>>()
    .mockResolvedValueOnce({ roster: null })
    .mockRejectedValueOnce(new Error("Temporarily offline"))
    .mockResolvedValue({ roster: { device_id: "id", device_name: "Owner’s browser", machines: [] } });
  service.privateAccess = access;
  const page = render(<HubAccess />);
  expect(await screen.findByRole("button", { name: "Sign in with passkey" })).toBeVisible();
  page.rerender(<HubAccess visible={false} />);
  page.rerender(<HubAccess />);
  expect(await screen.findByText("Temporarily offline")).toBeVisible();
  fireEvent.focus(window);
  expect(await screen.findByText("Owner’s browser")).toBeVisible();
  expect(screen.queryByText("Temporarily offline")).not.toBeInTheDocument();
});

it("shows new private machines on focus and forgets access as a device", async () => {
  const roster = { device_id: "device", device_name: "My Viewer", machines: [] as SavedHubHost[] };
  service.privateAccess = vi.fn(async (_signal, change) => ({ roster: change ? null : { ...roster } }));
  render(<HubAccess />);
  expect(await screen.findByText("No machines yet")).toBeVisible();
  roster.machines = [{ ...host, machine_address: "private:workstation" }];
  fireEvent.focus(window);
  expect(await screen.findByText("Workstation")).toBeVisible();
  fireEvent.click(screen.getByRole("button", { name: "Forget this device" }));
  fireEvent.click(screen.getByRole("button", { name: "Confirm removal" }));
  expect(service.privateAccess).toHaveBeenCalledWith(expect.any(AbortSignal), { forget: true });
});
