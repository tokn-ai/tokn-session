import { StrictMode } from "react";
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { HubConnection } from "./HubConnection";
import { HubClient } from "../lib/hub";

const hosts = [
  { host_id: "host/a", machine_address: "private:workstation", name: "Workstation", online: true, access: "control" },
  { host_id: "host-b", machine_address: "private:laptop", name: "Laptop", online: false, access: "view" },
];
beforeEach(() => {
  vi.spyOn(HubClient.prototype, "authenticate").mockImplementation(async () => new HubClient("owner-token"));
  vi.spyOn(globalThis, "fetch").mockImplementation(async (input, init) => {
    const url = String(input);
    if (url.endsWith("/private/owner-browser")) return Response.json({ device_id: "owner" });
    if (url.endsWith("/private/devices")) return Response.json({ devices: [] });
    if (url.endsWith("/hosts")) return Response.json({ hosts });
    if (init?.method === "DELETE" || url.endsWith("/auth/logout")) return new Response(null, { status: 204 });
    throw new Error(`Unexpected request ${url}`);
  });
});
afterEach(() => { cleanup(); vi.restoreAllMocks(); vi.useRealTimers(); });

async function signIn() {
  fireEvent.click(screen.getByRole("button", { name: "Sign in with passkey" }));
  await screen.findByRole("heading", { name: "private:workstation" });
}

it("sets up the owner with the fragment bootstrap credential and presents online hosts", async () => {
  render(<StrictMode><HubConnection initial_status={{ configured: false, authenticated: false }} bootstrap_token="setup-secret" /></StrictMode>);
  expect(screen.getByLabelText("Setup token")).toHaveValue("setup-secret");
  fireEvent.click(screen.getByRole("button", { name: "Create passkey" }));
  expect(await screen.findByRole("heading", { name: "private:workstation" })).toBeInTheDocument();
  expect(HubClient.prototype.authenticate).toHaveBeenCalledWith(true, "setup-secret");
  expect(screen.getByRole("heading", { name: "private:laptop" })).toBeInTheDocument();
  expect(screen.getByText("Online")).toBeInTheDocument();
  expect(screen.getByText("Offline")).toBeInTheDocument();
  expect(screen.getByText(/View only/)).toBeInTheDocument();
  expect(screen.queryByLabelText("Setup token")).not.toBeInTheDocument();
  expect(fetch).toHaveBeenCalledWith(`${window.location.origin}/hub/v1/hosts`, expect.objectContaining({ headers: expect.objectContaining({ Authorization: "Bearer owner-token" }) }));
});

it("signs out and revokes the administrator session", async () => {
  render(<HubConnection initial_status={{ configured: true, authenticated: false }} />);
  await signIn();
  fireEvent.click(screen.getByRole("button", { name: "Sign out" }));
  expect(screen.getByRole("button", { name: "Sign in with passkey" })).toBeInTheDocument();
  expect(fetch).toHaveBeenCalledWith(`${window.location.origin}/hub/v1/auth/logout`, expect.objectContaining({ method: "POST", headers: expect.objectContaining({ Authorization: "Bearer owner-token" }) }));
});

it("requires confirmation before revocation", async () => {
  render(<HubConnection initial_status={{ configured: true, authenticated: false }} />);
  await signIn();
  fireEvent.click(screen.getByRole("button", { name: "Revoke Laptop" }));
  expect(vi.mocked(fetch).mock.calls.some(([, options]) => options?.method === "DELETE")).toBe(false);
  fireEvent.click(screen.getByRole("button", { name: "Confirm revoke" }));
  await waitFor(() => expect(fetch).toHaveBeenCalledWith(`${window.location.origin}/hub/v1/hosts/host-b`, expect.objectContaining({ method: "DELETE" })));
});

it("clears the local session and returns to passkey login when Hub expires it", async () => {
  vi.mocked(fetch).mockResolvedValue(Response.json({ error: "Session expired" }, { status: 401 }));
  const close = vi.spyOn(HubClient.prototype, "close");
  render(<HubConnection initial_status={{ configured: true, authenticated: false }} />);
  fireEvent.click(screen.getByRole("button", { name: "Sign in with passkey" }));
  expect(await screen.findByText("Your Hub session expired. Sign in again.")).toBeInTheDocument();
  expect(screen.getByRole("button", { name: "Sign in with passkey" })).toBeInTheDocument();
  expect(close).toHaveBeenCalled();
});

it("adds another passkey using the current session and confirms the new credential", async () => {
  vi.mocked(HubClient.prototype.authenticate)
    .mockResolvedValueOnce(new HubClient("owner-token"))
    .mockResolvedValueOnce(new HubClient("replacement-token"));
  render(<HubConnection initial_status={{ configured: true, authenticated: false }} />);
  await signIn();
  fireEvent.click(screen.getByRole("button", { name: "Add passkey" }));
  expect(await screen.findByText("Passkey added. You can use it the next time you sign in.")).toBeInTheDocument();
  expect(HubClient.prototype.authenticate).toHaveBeenLastCalledWith(true);
  await waitFor(() => expect(fetch).toHaveBeenCalledWith(`${window.location.origin}/hub/v1/hosts`, expect.objectContaining({ headers: expect.objectContaining({ Authorization: "Bearer replacement-token" }) })));
});

it.each([false, true])("automatically trusts a private owner browser after WebAuthn when configured=%s", async (configured) => {
  const on_open = vi.fn();
  vi.mocked(fetch).mockImplementation(async (input, init) => {
    const path = new URL(String(input)).pathname;
    if (path.endsWith("/private/owner-browser")) {
      expect(init?.credentials).toBe("same-origin");
      expect(new Headers(init?.headers).get("Authorization")).toBe("Bearer owner-token");
      return Response.json({ device_id: "owner" });
    }
    if (path.endsWith("/hosts")) return Response.json({ hosts });
    if (path.endsWith("/private/devices")) return Response.json({ devices: [
      { device_id: "owner", name: "Owner’s browser", kind: "browser", created_at: 12345 },
    ] });
    throw new Error("Unexpected request");
  });
  render(<HubConnection initial_status={{ configured, authenticated: false }} bootstrap_token="setup" on_open={on_open} />);
  fireEvent.click(screen.getByRole("button", { name: configured ? "Sign in with passkey" : "Create passkey" }));
  fireEvent.click(await screen.findByRole("button", { name: "Open private:workstation" }));
  expect(on_open).toHaveBeenCalledExactlyOnceWith("host/a");
  expect(screen.queryByRole("button", { name: "Open private:laptop" })).not.toBeInTheDocument();
  expect(screen.queryByRole("button", { name: "Trust this browser" })).not.toBeInTheDocument();
  expect(vi.mocked(fetch).mock.calls.some(([url]) => String(url).endsWith("/invitations"))).toBe(false);
});

it("keeps administration usable if browser trust is full", async () => {
  vi.mocked(fetch).mockImplementation(async (input) => {
    const path = new URL(String(input)).pathname;
    if (path.endsWith("/private/owner-browser")) return Response.json({error: "Device limit reached"}, { status: 409 });
    if (path.endsWith("/hosts")) return Response.json({ hosts: [] });
    if (path.endsWith("/private/devices")) return Response.json({ devices: [] });
    throw new Error("Unexpected request");
  });
  render(<HubConnection initial_status={{ configured: true, authenticated: false }} />);
  fireEvent.click(screen.getByRole("button", { name: "Sign in with passkey" }));
  expect(await screen.findByText(/Device limit reached/)).toBeVisible();
  expect(await screen.findByRole("heading", { name: "Trusted devices" })).toBeVisible();
});

it("keeps device and host codes separate and revokes a private device through owner authorization", async () => {
  let approved = true;
  vi.mocked(fetch).mockImplementation(async (input, init) => {
    const path = new URL(String(input)).pathname;
    expect(new Headers(init?.headers).get("Authorization")).toBe("Bearer owner-token");
    if (path.endsWith("/hosts")) return Response.json({ hosts: [] });
    if (path.endsWith("/private/devices")) return Response.json({ devices: approved
      ? [{ device_id: "one", name: "Tablet", kind: "browser", created_at: 12345 }] : [] });
    if (path.endsWith("/private/invitations")) {
      const { purpose } = JSON.parse(String(init?.body));
      return Response.json({ code: `secret-${purpose}`, expires_at: Math.floor(Date.now()/1000) + 300 });
    }
    if (path.endsWith("/private/devices/one") && init?.method === "DELETE") {
      approved = false;
      return new Response(null, { status: 204 });
    }
    throw new Error("Unexpected owner request");
  });
  render(<HubConnection initial_status={{ configured: true, authenticated: false }} />);
  fireEvent.click(screen.getByRole("checkbox", { name: /Trust this browser/ }));
  fireEvent.click(screen.getByRole("button", { name: "Sign in with passkey" }));
  fireEvent.click(await screen.findByRole("button", { name: "Create host code" }));
  expect(vi.mocked(fetch).mock.calls.some(([url]) => String(url).endsWith("/owner-browser"))).toBe(false);
  expect(await screen.findByText("secret-host")).toBeVisible();
  fireEvent.click(screen.getByRole("button", { name: "Create viewer code" }));
  expect(await screen.findByText("secret-viewer")).toBeVisible();
  expect(screen.queryByText("secret-host")).not.toBeInTheDocument();
  fireEvent.click(screen.getByRole("button", { name: "Revoke Tablet" }));
  expect(approved).toBe(true);
  fireEvent.click(screen.getByRole("button", { name: "Confirm revoke" }));
  await screen.findByText("No devices have been approved yet.");
  expect(approved).toBe(false);
});
