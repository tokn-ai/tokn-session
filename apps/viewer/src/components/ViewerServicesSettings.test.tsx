import { cleanup, fireEvent, render, screen, within } from "@testing-library/react";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { ViewerServicesSettings } from "./ViewerServicesSettings";
import { SettingsPage, type SettingsPageProps } from "../pages/SettingsPage";
import { useViewerRuntimes } from "../lib/useViewerRuntimes";
import type { RuntimeInfo } from "../lib/types";
vi.mock("../lib/useViewerRuntimes", () => ({ useViewerRuntimes: vi.fn() }));
const row: RuntimeInfo = { runtime_id: "hosting", instance_id: "hosting:1", name: "Hub hosting", kind: "hosting", execution_kind: "subprocess", ownership: "viewer",
  status: "running", pid: 4321, started_at_ms: null, session_key: null, session_id: null, project_id: null, working_directory: "/project/aa",
  endpoint: null, detail: "Hosts this viewer", last_error: null, can_restart: true, restart_disabled_reason: null };
function state(overrides: Partial<ReturnType<typeof useViewerRuntimes>> = {}): ReturnType<typeof useViewerRuntimes> {
  return { desktop: true, inventory: { version: 1, runtimes: [row] }, loading: false, error: null, live_error: null,
    actions: new Map(), refresh: vi.fn(async () => {}), restart: vi.fn(async () => {}), ...overrides };
}
beforeEach(() => {
  vi.stubGlobal("__TAURI_INTERNALS__", {}); vi.resetAllMocks(); vi.mocked(useViewerRuntimes).mockReturnValue(state()); });
afterEach(() => { cleanup(); vi.unstubAllGlobals(); });

it("lists infrastructure only, keeps details folded, and offers supported restart actions", () => {
  const current = state({ inventory: { version: 1, runtimes: [row,
    { ...row, runtime_id: "reader", name: "Session reader", kind: "reader", ownership: "daemon", execution_kind: "embedded", pid: null, session_key: null, detail: null, can_restart: false, restart_disabled_reason: "Part of the viewer runtime" },
    { ...row, runtime_id: "external", name: "External service", kind: "reader", ownership: "external", execution_kind: "external", can_restart: true, restart_disabled_reason: "Manage this service outside the viewer" },
    { ...row, runtime_id: "pi:live", name: "Live Pi conversation", kind: "pi" },
    { ...row, runtime_id: "pi:saved", name: "Saved Pi conversation", kind: "pi", status: "stopped", pid: null, session_key: "saved" },
  ] } });
  vi.mocked(useViewerRuntimes).mockReturnValue(current);
  render(<ViewerServicesSettings active />);
  expect(screen.getByText("Viewer-managed · Subprocess")).not.toBeVisible();
  expect(screen.getByText("Daemon-managed · In-process")).not.toBeVisible();
  expect(screen.getByText("Externally managed · External connection")).not.toBeVisible();
  expect(screen.queryByText("Live Pi conversation")).not.toBeInTheDocument();
  expect(screen.queryByText("Saved Pi conversation")).not.toBeInTheDocument();
  expect(screen.getByText("External", { exact: true })).toBeVisible();
  const hosting = within(screen.getByRole("article", { name: "Hub hosting" }));
  expect(hosting.getByText("Hosts this viewer")).not.toBeVisible();
  expect(hosting.getByText("/project/aa")).not.toBeVisible();
  expect(hosting.getByText("4321")).not.toBeVisible();
  fireEvent.click(hosting.getByText("Details"));
  expect(hosting.getByText("/project/aa")).toBeVisible();
  expect(hosting.getByText("4321")).toBeVisible();
  expect(hosting.getByText("Viewer-managed · Subprocess")).toBeVisible();
  expect(screen.queryByRole("button", { name: "Restart Session reader" })).not.toBeInTheDocument();
  expect(screen.getByText("Part of the viewer runtime")).not.toBeVisible();
  expect(screen.queryByRole("button", { name: "Restart External service" })).not.toBeInTheDocument();
  fireEvent.click(screen.getByRole("button", { name: "Restart Hub hosting" }));
  expect(current.restart).toHaveBeenCalledExactlyOnceWith(row);
});

it("scopes restart progress and errors to one service", () => {
  vi.mocked(useViewerRuntimes).mockReturnValue(state({ inventory: { version: 1, runtimes: [
    { ...row, status: "stopped", pid: null, last_error: "Hosting could not reconnect" },
    { ...row, runtime_id: "reader", name: "Reader", kind: "reader" },
  ] }, actions: new Map([[row.runtime_id, { busy: true, error: null }]]) }));
  const view = render(<ViewerServicesSettings active />);
  expect(screen.getByText("Restarting", { exact: true })).toBeVisible();
  expect(screen.getByRole("button", { name: "Restarting Hub hosting" })).toBeDisabled();
  expect(screen.getByRole("button", { name: "Restart Reader" })).toBeEnabled();
  expect(screen.getByText(/Hosting could not reconnect/)).toBeInTheDocument();
  vi.mocked(useViewerRuntimes).mockReturnValue(state({ inventory: { version: 1, runtimes: [{ ...row, status: "stopped", pid: null }] },
    actions: new Map([[row.runtime_id, { busy: false, error: "Runtime instance changed" }]]) }));
  view.rerender(<ViewerServicesSettings active />);
  expect(screen.getByText("Stopped")).toBeVisible();
  expect(screen.getByRole("alert")).toHaveTextContent("Runtime instance changed");
});

it("retains stale rows during refresh failures and offers an explicit retry", () => {
  const current = state({ error: "Connection to runtime manager failed" });
  vi.mocked(useViewerRuntimes).mockReturnValue(current);
  render(<ViewerServicesSettings active />);
  expect(screen.getByText("Hub hosting")).toBeInTheDocument();
  expect(screen.getByRole("alert")).toHaveTextContent("Status may be outdated");
  fireEvent.click(screen.getByRole("button", { name: "Retry viewer services" }));
  expect(current.refresh).toHaveBeenCalledOnce();
});

it("renders loading, empty, and browser-unavailable states", () => {
  vi.mocked(useViewerRuntimes).mockReturnValue(state({ inventory: null, loading: true }));
  const view = render(<ViewerServicesSettings active />);
  expect(screen.getByRole("status")).toHaveTextContent("Loading viewer services…");
  expect(screen.getByRole("button", { name: "Refresh viewer services" })).toBeDisabled();
  vi.mocked(useViewerRuntimes).mockReturnValue(state({ inventory: { version: 1, runtimes: [] } }));
  view.rerender(<ViewerServicesSettings active />);
  expect(screen.getByText("No services are known to this viewer.")).toBeInTheDocument();
  vi.mocked(useViewerRuntimes).mockReturnValue(state({ desktop: false, inventory: null }));
  view.rerender(<ViewerServicesSettings active />);
  expect(screen.getByText("Viewer services are available in this computer’s desktop app.")).toBeInTheDocument();
  expect(screen.queryByRole("button")).not.toBeInTheDocument();
});

it("scopes Viewer services to this viewer while a remote machine or no machine is selected", () => {
  const props: SettingsPageProps = { on_close: vi.fn(), machine_label: "Remote machine", machine_key: "remote", machine_connected: false,
    preferences: { version: 1, sidebar_order: "time", show_lifecycle: false, background_updates_scope: "all", background_update_level: "messages", conversation_update_level: "steps" },
    on_preferences_change: vi.fn(), on_preferences_reset: vi.fn(), settings: null, settings_loading: false, settings_error: null,
    on_settings_retry: vi.fn(), on_reader_apply: vi.fn(async () => {}), hosting: null };
  render(<SettingsPage {...props} />);
  expect(useViewerRuntimes).toHaveBeenLastCalledWith(false);
  fireEvent.click(screen.getByRole("button", { name: /^Viewer services/ }));
  expect(useViewerRuntimes).toHaveBeenLastCalledWith(true);
  const section = screen.getByRole("region", { name: "Viewer services" });
  expect(within(section).getByText("This viewer")).toBeVisible();
  expect(within(section).getByText("Hub hosting")).toBeInTheDocument();
  fireEvent.click(screen.getByRole("button", { name: /^Viewer preferences/ }));
  expect(useViewerRuntimes).toHaveBeenLastCalledWith(false);
});
