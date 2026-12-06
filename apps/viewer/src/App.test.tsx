import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import App from "./App";
import { RemoteClient } from "./lib/transport";
import { StrictMode, type ReactNode } from "react";
import type { HubAccessProps } from "./components/HubAccess";
vi.mock("./components/HubAccess", () => ({
  HubAccess: ({ account_control, account_roster }: HubAccessProps) => <div>
    Machine access{account_control}
    {account_roster?.machines.map((machine) => <p key={machine.host_id}>{machine.machine_address}</p>)}
    {account_roster?.unavailable && <button type="button" onClick={account_roster.on_retry}>Retry account machines</button>}
  </div>,
}));
vi.mock("./pages/ViewerPage", () => ({ ViewerPage: ({ remote, connection }: { remote?: boolean; connection?: ReactNode }) => <><div>{remote ? "Remote sessions" : "Desktop sessions"}</div>{connection}</> }));
beforeEach(() => { vi.spyOn(globalThis, "fetch").mockResolvedValue(new Response(null, { status: 404 })); });
afterEach(() => { cleanup(); vi.restoreAllMocks(); });
it("automatically connects to its own origin and closes the abandoned StrictMode connection", async () => {
  const stale = new RemoteClient(window.location.origin, "login-secret");
  const active = new RemoteClient(window.location.origin, "login-secret");
  const close = vi.spyOn(stale, "close");
  const connect = vi.spyOn(RemoteClient, "connect").mockResolvedValueOnce(stale).mockResolvedValueOnce(active);
  render(<StrictMode><App initial_token="login-secret" /></StrictMode>);
  expect(await screen.findByText("Remote sessions")).toBeInTheDocument();
  expect(connect).toHaveBeenCalledWith(window.location.origin, "login-secret");
  expect(close).toHaveBeenCalledOnce();
  fireEvent.click(screen.getByRole("button", { name: /connection settings/i }));
  fireEvent.click(screen.getByRole("button", { name: "Change machine" }));
  expect(screen.getByLabelText("Access token")).toHaveValue("");
  expect(connect).toHaveBeenCalledTimes(2);
});

it("returns to manual login when the login link is rejected", async () => {
  vi.spyOn(RemoteClient, "connect").mockRejectedValue(new Error("Invalid viewer API token"));
  render(<App initial_token="expired-secret" />);
  expect(await screen.findByRole("alert")).toHaveTextContent("Invalid viewer API token");
  expect(screen.getByRole("button", { name: "Connect" })).toBeEnabled();
  expect(screen.getByLabelText("Access token")).toHaveValue("");
});

it("remounts the Viewer when a new login connects to the same address", async () => {
  const first = new RemoteClient(window.location.origin, "first-token");
  const second = new RemoteClient(window.location.origin, "second-token");
  vi.spyOn(RemoteClient, "connect").mockResolvedValueOnce(first).mockResolvedValueOnce(second);
  const view = render(<App initial_token="first-token" />);
  const previous_view = await screen.findByText("Remote sessions");

  view.rerender(<App initial_token="second-token" />);
  await waitFor(() => expect(screen.getByText("Remote sessions")).not.toBe(previous_view));
});

it("reports connection failures, retries, and disconnects before switching machines", async () => {
  const client = new RemoteClient("http://selected-machine:5558", "secret");
  const close = vi.spyOn(client, "close");
  vi.spyOn(RemoteClient, "connect").mockRejectedValueOnce(new Error("Invalid viewer API token")).mockResolvedValueOnce(client);
  render(<App />);
  expect(await screen.findByRole("textbox", { name: "Viewer address" })).toHaveValue(window.location.origin);
  fireEvent.click(screen.getByRole("button", { name: "Connect" }));
  expect(RemoteClient.connect).toHaveBeenCalledWith(window.location.origin, "");
  expect(await screen.findByRole("alert")).toHaveTextContent("Invalid viewer API token");
  fireEvent.click(screen.getByRole("button", { name: "Connect" }));
  expect(await screen.findByText("Remote sessions")).toBeInTheDocument();
  fireEvent.click(screen.getByRole("button", { name: /connection settings/i }));
  fireEvent.click(screen.getByRole("button", { name: "Change machine" }));
  await waitFor(() => expect(close).toHaveBeenCalled());
  expect(screen.getByRole("button", { name: "Connect" })).toBeInTheDocument();
  expect(screen.queryByText("Remote sessions")).not.toBeInTheDocument();
});

it("detects Hub machine access and retries failed discovery without exposing direct login", async () => {
  vi.mocked(fetch).mockRejectedValueOnce(new Error("Network unavailable")).mockResolvedValueOnce(Response.json({ configured: true, authenticated: false }));
  render(<App />);
  expect(await screen.findByRole("alert")).toHaveTextContent("Network unavailable");
  expect(screen.queryByLabelText("Access token")).not.toBeInTheDocument();
  fireEvent.click(screen.getByRole("button", { name: "Retry connection" }));
  expect(await screen.findByText("Machine access")).toBeInTheDocument();
});

it("keeps Hub administrator login separate from machine access", async () => {
  window.history.replaceState(null, "", "/admin");
  vi.mocked(fetch).mockResolvedValue(Response.json({ configured: true, authenticated: false }));
  render(<App />);
  expect(await screen.findByRole("heading", { name: "Hub administration" })).toBeInTheDocument();
  expect(screen.queryByText("Machine access")).not.toBeInTheDocument();
  window.history.replaceState(null, "", "/");
});

it("opens account sign-in for a CLI request on the Hub", async () => {
  window.history.replaceState(null, "", "/account?user_code=ABCD-EFGH");
  vi.mocked(fetch).mockImplementation(async (input) => {
    if (String(input).endsWith("/account/capabilities")) return Response.json({ enabled: true });
    if (String(input).endsWith("/account/browser/refresh")) return Response.json({ error: "Sign in required" }, { status: 401 });
    return Response.json({ configured: true, authenticated: false });
  });
  try {
    render(<App />);
    expect(await screen.findByLabelText("Email address")).toBeInTheDocument();
    expect(screen.getByText("ABCD-EFGH")).toBeInTheDocument();
    expect(screen.queryByText("Machine access")).not.toBeInTheDocument();
  } finally { window.history.replaceState(null, "", "/"); }
});

it("offers sign-in from Machines when signed out, including when email delivery needs setup", async () => {
  vi.mocked(fetch).mockImplementation(async (input) => {
    if (String(input).endsWith("/account/capabilities")) return Response.json({ enabled: false });
    if (String(input).endsWith("/account/browser/refresh")) return Response.json({ error: "Sign in required" }, { status: 401 });
    return Response.json({ configured: true, authenticated: false });
  });
  render(<App />);
  expect(await screen.findByRole("link", { name: "Sign in" })).toHaveAttribute("href", "/account");
  expect(screen.queryByRole("button", { name: /Account menu/ })).not.toBeInTheDocument();
});

it("loads the same-origin account roster and clears it when the account signs out in another tab", async () => {
  let signed_in = true;
  const identity = { user_id: "550e8400-e29b-41d4-a716-446655440000", username: "alice" };
  const machine = { host_id: "550e8400-e29b-41d4-a716-446655440001", machine_address: "alice:laptop", name: "Laptop", online: true };
  const request = vi.mocked(fetch).mockImplementation(async (input) => {
    if (String(input).endsWith("/account/capabilities")) return Response.json({ enabled: true, email_configured: false });
    if (String(input).endsWith("/account/browser/refresh")) {
      return signed_in ? Response.json(identity) : Response.json({ error: "Sign in required" }, { status: 401 });
    }
    if (String(input).endsWith("/account/machines")) return Response.json({ machines: [machine] });
    return Response.json({ configured: true, authenticated: false });
  });
  render(<App />);
  expect(await screen.findByText(machine.machine_address)).toBeInTheDocument();
  const account_menu = screen.getByRole("button", { name: "Account menu for alice" });
  fireEvent.click(account_menu);
  expect(screen.getByRole("menuitem", { name: "Profile" })).toHaveAttribute("href", "/account");
  expect(request).toHaveBeenCalledWith(`${window.location.origin}/hub/v1/account/machines`, expect.objectContaining({
    credentials: "same-origin", headers: expect.objectContaining({ "X-Tokn-Account-Id": identity.user_id }),
  }));
  signed_in = false;
  fireEvent.focus(window);
  await waitFor(() => expect(screen.queryByText(machine.machine_address)).not.toBeInTheDocument());
  expect(account_menu).not.toBeInTheDocument();
  expect(screen.getByRole("link", { name: "Sign in" })).toHaveAttribute("href", "/account");
  expect(screen.getByText("Machine access")).toBeInTheDocument();
  expect(request.mock.calls.filter(([url]) => String(url).endsWith("/account/browser/refresh"))).toHaveLength(2);
});

it("signs out through the account menu and discards a pending machine refresh", async () => {
  const identity = { user_id: "550e8400-e29b-41d4-a716-446655440000", username: "alice" };
  const machine = { host_id: "550e8400-e29b-41d4-a716-446655440001", machine_address: "alice:laptop", name: "Laptop", online: true };
  let finish_roster!: (response: Response) => void;
  const pending_roster = new Promise<Response>((resolve) => { finish_roster = resolve; });
  const request = vi.mocked(fetch).mockImplementation(async (input) => {
    if (String(input).endsWith("/account/capabilities")) return Response.json({ enabled: true });
    if (String(input).endsWith("/account/browser/refresh")) return Response.json(identity);
    if (String(input).endsWith("/account/machines")) return pending_roster;
    if (String(input).endsWith("/account/logout")) return new Response(null, { status: 204 });
    return Response.json({ configured: true, authenticated: false });
  });
  render(<App />);
  fireEvent.click(await screen.findByRole("button", { name: "Account menu for alice" }));
  fireEvent.click(screen.getByRole("menuitem", { name: "Sign out" }));
  expect(await screen.findByRole("link", { name: "Sign in" })).toBeInTheDocument();
  expect(request).toHaveBeenCalledWith(`${window.location.origin}/hub/v1/account/logout`, expect.objectContaining({
    method: "POST", credentials: "same-origin", headers: expect.objectContaining({ "X-Tokn-Account-Id": identity.user_id }),
  }));
  await act(async () => { finish_roster(Response.json({ machines: [machine] })); });
  expect(screen.queryByText(machine.machine_address)).not.toBeInTheDocument();
  expect(screen.queryByRole("button", { name: "Account menu for alice" })).not.toBeInTheDocument();
});

it("restores a pending roster and allows retry after a failed sign-out", async () => {
  let fail_logout = true;
  let roster_requests = 0;
  let finish_stale_roster!: (response: Response) => void;
  const stale_roster = new Promise<Response>((resolve) => { finish_stale_roster = resolve; });
  const machine = { host_id: "550e8400-e29b-41d4-a716-446655440001", machine_address: "alice:laptop", name: "Laptop", online: true };
  vi.mocked(fetch).mockImplementation(async (input) => {
    if (String(input).endsWith("/account/capabilities")) return Response.json({ enabled: true });
    if (String(input).endsWith("/account/browser/refresh")) return Response.json({ user_id: "550e8400-e29b-41d4-a716-446655440000", username: "alice" });
    if (String(input).endsWith("/account/machines")) {
      return ++roster_requests === 1 ? stale_roster : Response.json({ machines: [machine] });
    }
    if (String(input).endsWith("/account/logout")) {
      return fail_logout ? Response.json({ error: "Could not sign out" }, { status: 503 }) : new Response(null, { status: 204 });
    }
    return Response.json({ configured: true, authenticated: false });
  });
  render(<App />);
  fireEvent.click(await screen.findByRole("button", { name: "Account menu for alice" }));
  fireEvent.click(screen.getByRole("menuitem", { name: "Sign out" }));
  expect(await screen.findByRole("alert")).toHaveTextContent("Could not sign out");
  expect(await screen.findByText(machine.machine_address)).toBeInTheDocument();
  await act(async () => { finish_stale_roster(Response.json({ machines: [] })); });
  expect(screen.getByText(machine.machine_address)).toBeInTheDocument();
  expect(screen.getByRole("alert")).toHaveTextContent("Could not sign out");
  expect(screen.getByRole("button", { name: "Account menu for alice" })).toBeInTheDocument();
  fail_logout = false;
  fireEvent.click(screen.getByRole("menuitem", { name: "Sign out" }));
  expect(await screen.findByRole("link", { name: "Sign in" })).toBeInTheDocument();
});

it("keeps machine access available and retries a failed account roster request", async () => {
  let unavailable = true;
  vi.mocked(fetch).mockImplementation(async (input) => {
    if (String(input).endsWith("/account/capabilities")) return Response.json({ enabled: true });
    if (String(input).endsWith("/account/browser/refresh")) return Response.json({ user_id: "550e8400-e29b-41d4-a716-446655440000", username: "alice" });
    if (String(input).endsWith("/account/machines")) {
      return unavailable ? Response.json({ error: "Unavailable" }, { status: 503 }) : Response.json({ machines: [] });
    }
    return Response.json({ configured: true, authenticated: false });
  });
  render(<App />);
  const retry = await screen.findByRole("button", { name: "Retry account machines" });
  expect(screen.getByText("Machine access")).toBeInTheDocument();
  unavailable = false;
  fireEvent.click(retry);
  await waitFor(() => expect(retry).not.toBeInTheDocument());
});
