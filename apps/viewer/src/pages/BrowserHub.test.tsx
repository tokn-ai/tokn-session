import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { useState, type ReactNode } from "react";
import { afterEach, expect, it, vi } from "vitest";
import App from "../App";
import { openHubAccess, type HubAccessService } from "../lib/hubAccess";
import { RemoteClient, selectMachine } from "../lib/transport";

vi.mock("../lib/hubAccess", () => ({ openHubAccess: vi.fn() }));
vi.mock("./ViewerPage", () => ({
  ViewerPage: ({ visible, connection }: { visible: boolean; connection: ReactNode }) => {
    const [search, setSearch] = useState("");
    return <main hidden={!visible}><label>Session search<input value={search} onChange={(event) => setSearch(event.target.value)} /></label>{connection}</main>;
  },
}));

afterEach(() => {
  cleanup();
  selectMachine();
  window.history.replaceState(null, "", "/");
  vi.clearAllMocks();
  vi.restoreAllMocks();
});

const host = {
  host_id: "c16337e3-ed65-47cd-9556-4a98ab2046e2", host_public_key: "Q".repeat(43),
  name: "Build server", machine_address: "private:build",
};

function setupHub() {
  const request = vi.spyOn(globalThis, "fetch").mockImplementation(async (input) => {
    const path = new URL(String(input)).pathname;
    switch (path) {
      case "/hub/v1/auth/status": return Response.json({ configured: true, authenticated: false });
      default: throw new Error(`Unexpected Hub request: ${path}`);
    }
  });
  const client = new RemoteClient(`${location.origin}/machine/${host.host_id}`, "");
  vi.spyOn(client, "setStateListener").mockImplementation((listener) => listener("connected"));
  const close = vi.spyOn(client, "close");
  const service: HubAccessService = {
    hub_url: location.origin,
    status: vi.fn().mockResolvedValue({ hosts: [host], selected_host_id: null, device_public_key: "D".repeat(43) }),
    connect: vi.fn().mockResolvedValue(client),
    presence: vi.fn().mockResolvedValue({ machines: [{ host_id: host.host_id, online: true }] }),
    dispose: vi.fn(),
    privateAccess: vi.fn().mockResolvedValue({ roster: { device_id: "browser", device_name: "My browser", machines: [host] } }),
  };
  vi.mocked(openHubAccess).mockResolvedValue(service);
  return { request, close, service };
}

async function traverseHistory(delta: number) {
  await act(async () => {
    const popped = new Promise<void>((resolve) => window.addEventListener("popstate", () => resolve(), { once: true }));
    window.history.go(delta);
    await popped;
  });
}

it("takes a new private Hub directly to owner setup without opening any account or device service", async () => {
  const fetch = vi.spyOn(globalThis, "fetch").mockImplementation(async () =>
    Response.json({ configured: false, authenticated: false }));
  render(<App />);
  expect(await screen.findByRole("heading", { name: "Set up your Hub" })).toBeVisible();
  expect(screen.queryByText("Open your machines")).not.toBeInTheDocument();
  expect(screen.queryByText("Pair with this Hub")).not.toBeInTheDocument();
  expect(openHubAccess).not.toHaveBeenCalled();
  expect(fetch).toHaveBeenCalledTimes(1);
});

it("keeps a workspace through the gallery and administration and closes it on device revocation", async () => {
  const { request, service, close } = setupHub();
  render(<App />);
  fireEvent.click(await screen.findByRole("button", { name: "Open Build server" }));
  const search = await screen.findByRole("textbox", { name: "Session search" });
  fireEvent.change(search, { target: { value: "deploy notes" } });

  fireEvent.click(screen.getByRole("button", { name: /connection settings/i }));
  fireEvent.click(screen.getByRole("button", { name: "Machines" }));
  await traverseHistory(-1);
  expect(await screen.findByRole("textbox", { name: "Session search" })).toHaveValue("deploy notes");
  await traverseHistory(1);
  fireEvent.click(await screen.findByRole("link", { name: "Hub administration" }));
  expect(await screen.findByRole("heading", { name: "Hub administration" })).toBeVisible();
  await traverseHistory(-1);
  fireEvent.click(await screen.findByRole("button", { name: "Resume Build server" }));
  expect(await screen.findByRole("textbox", { name: "Session search" })).toHaveValue("deploy notes");
  expect(openHubAccess).toHaveBeenCalledOnce();
  expect(service.connect).toHaveBeenCalledOnce();
  expect(close).not.toHaveBeenCalled();
  expect(request).toHaveBeenCalledOnce();

  await traverseHistory(-1);
  vi.mocked(service.privateAccess).mockResolvedValue({ roster: null });
  fireEvent.click(await screen.findByRole("button", { name: "Forget this device" }));
  fireEvent.click(screen.getByRole("button", { name: "Confirm removal" }));
  await waitFor(() => expect(close).toHaveBeenCalledOnce());
  await traverseHistory(1);
  expect(await screen.findByRole("button", { name: "Sign in with passkey" })).toBeVisible();
  expect(screen.queryByRole("textbox", { name: "Session search" })).not.toBeInTheDocument();
  expect(service.connect).toHaveBeenCalledOnce();
});
