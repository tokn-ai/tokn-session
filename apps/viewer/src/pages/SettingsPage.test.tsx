import { act, cleanup, fireEvent, render, screen, within } from "@testing-library/react";
import { useState } from "react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { installViewerHost, viewerHost, type ViewerHost } from "../lib/platform";
import type { MachineSettingsSnapshot, ViewerPreferences } from "../lib/types";
import { SettingsPage, type SettingsPageProps } from "./SettingsPage";

afterEach(cleanup);

const preferences: ViewerPreferences = {
  version: 1,
  sidebar_order: "time",
  show_lifecycle: false,
  background_updates_scope: "all",
  background_update_level: "messages",
  conversation_update_level: "steps",
};

const snapshot: MachineSettingsSnapshot = {
  version: 1,
  reader: {
    status: { settings: { include_native: false }, phase: "live", error: null },
    editable: true,
    edit_reason: null,
  },
  sources: [
    { provider: "codex", locations: [{ path: "/home/host/.codex/sessions", kind: "directory", exists: true }, { path: "/home/host/.codex/archived_sessions", kind: "directory", exists: false }], error: null },
    { provider: "opencode", locations: [{ path: "/home/host/.local/share/opencode/opencode.db", kind: "database", exists: true }], error: null },
  ],
  sources_editable: false,
  sources_edit_reason: "Locations are detected from this machine’s environment.",
  hosting: { available: false, editable: false, reason: "Remote hosting configuration is unavailable." },
};

function props(overrides: Partial<SettingsPageProps> = {}): SettingsPageProps {
  return {
    on_close: vi.fn(), machine_label: "Dev machine", machine_key: "local", preferences,
    on_preferences_change: vi.fn(), on_preferences_reset: vi.fn(), settings: snapshot,
    settings_loading: false, settings_error: null, on_settings_retry: vi.fn(),
    on_reader_apply: vi.fn().mockResolvedValue(undefined), hosting: null, ...overrides,
  };
}

function openSources() { fireEvent.click(screen.getByRole("button", { name: /^Sources & reader/ })); }
function openHosting() { fireEvent.click(screen.getByRole("button", { name: /^Hosting & access/ })); }
function openPreferences() { fireEvent.click(screen.getByRole("button", { name: /^Viewer preferences/ })); }

it("opens directly at Agent runtimes for draft configuration recovery", () => {
  render(<SettingsPage {...props({ initial_section: "agent_runtimes", machine_connected: false })} />);
  expect(screen.getByRole("button", { name: /^Agent runtimes/ })).toHaveAttribute("aria-current", "page");
  expect(screen.getByRole("heading", { name: "Agent runtimes" })).toBeVisible();
  expect(screen.getByText("Connect to a machine to manage its agent runtimes.")).toBeVisible();
});

it("loads Tools only when opened for the local desktop and returns to preferences after switching machines", async () => {
  const invoke = vi.fn(async (command: string) => {
    switch (command) {
      case "get_rpc_runtime_access": return { enabled: false, available: true };
      case "get_rpc_runtime_profiles": return { version: 1, revision: 0, profiles: [] };
      case "list_rpc_runtimes": return { version: 1, runtimes: [] };
      case "get_tool_inventory": return { tools: [] };
      default: throw new Error(`Unexpected command ${command}`);
    }
  });
  const original_host = viewerHost();
  const restore = installViewerHost({
    ...original_host,
    kind: "desktop",
    capabilities: { ...original_host.capabilities, local_machine: true, runtime_management: true },
    invoke: invoke as ViewerHost["invoke"],
    listen: async () => () => {},
  });
  try {
    const current = props();
    const view = render(<SettingsPage {...current} />);
    expect(invoke).not.toHaveBeenCalled();
    fireEvent.click(screen.getByRole("button", { name: /^Agent runtimes/ }));
    expect(await screen.findByRole("heading", { name: "Connected runtimes" })).toBeVisible();
    expect(invoke.mock.calls.map(([command]) => command)).not.toContain("get_tool_inventory");

    const tools = screen.getByRole("button", { name: /^Tools/ });
    fireEvent.click(tools);
    const panel = screen.getByRole("region", { name: "Tools" });
    expect(tools).toHaveAttribute("aria-current", "page");
    expect(tools).toHaveAttribute("aria-controls", panel.id);
    expect(within(panel).getByRole("heading", { name: "Tools" })).toBeVisible();
    await within(panel).findByText("No executable tools found on this computer.");
    expect(invoke).toHaveBeenCalledWith("get_tool_inventory", undefined);

    view.rerender(<SettingsPage {...current} machine_key="remote" machine_label="Remote machine" />);
    expect(screen.queryByRole("button", { name: /^Tools/ })).not.toBeInTheDocument();
    expect(screen.queryByRole("region", { name: "Tools", hidden: true })).not.toBeInTheDocument();
    expect(screen.getByRole("button", { name: /^Viewer preferences/ })).toHaveAttribute("aria-current", "page");
    view.rerender(<SettingsPage {...current} />);
    expect(screen.getByRole("button", { name: /^Viewer preferences/ })).toHaveAttribute("aria-current", "page");
    expect(invoke.mock.calls.filter(([command]) => command === "get_tool_inventory")).toHaveLength(1);
  } finally {
    restore();
  }
});

it("falls back to preferences if Tools is unavailable in the browser", () => {
  render(<SettingsPage {...props({ initial_section: "tools" })} />);
  expect(screen.queryByRole("button", { name: /^Tools/ })).not.toBeInTheDocument();
  expect(screen.getByRole("heading", { name: "Viewer preferences" })).toBeVisible();
});

describe("SettingsPage", () => {
  it("applies only device preferences immediately and keeps close and reset explicit", () => {
    const change = vi.fn(); const reset = vi.fn(); const close = vi.fn(); const apply = vi.fn();
    function Harness() {
      const [current, setCurrent] = useState(preferences);
      return <SettingsPage {...props({ preferences: current, on_close: close, on_preferences_reset: reset, on_reader_apply: apply, on_preferences_change: (partial) => { change(partial); setCurrent((before) => ({ ...before, ...partial })); } })} />;
    }
    render(<Harness />);
    expect(screen.getByRole("heading", { name: "Viewer preferences" })).toBeInTheDocument();
    expect(screen.getByText("This device", { selector: ".settings-page__scope" })).toBeInTheDocument();
    fireEvent.change(screen.getByRole("combobox", { name: "Sidebar grouping" }), { target: { value: "project" } });
    const technical = screen.getByRole("checkbox", { name: "Technical events" });
    expect(technical).toHaveAccessibleDescription("Show token usage and routine lifecycle events in conversations and work groups.");
    fireEvent.click(technical);
    fireEvent.change(screen.getByRole("combobox", { name: "Background sessions" }), { target: { value: "sidebar" } });
    fireEvent.change(screen.getByRole("combobox", { name: "Background delivery" }), { target: { value: "final" } });
    fireEvent.change(screen.getByRole("combobox", { name: "Conversation delivery" }), { target: { value: "all" } });
    expect(change.mock.calls.map(([partial]) => partial)).toEqual([{ sidebar_order: "project" }, { show_lifecycle: true }, { background_updates_scope: "sidebar" }, { background_update_level: "final" }, { conversation_update_level: "all" }]);
    expect(screen.getByRole("combobox", { name: "Background delivery" })).toHaveAccessibleDescription("Final assistant replies and attention updates.");
    const streaming = screen.getByRole("checkbox", { name: "Stream assistant messages" });
    expect(streaming).toBeChecked();
    fireEvent.click(streaming);
    expect(streaming).not.toBeChecked();
    expect(change).toHaveBeenLastCalledWith({ message_delivery: "completed" });
    fireEvent.click(streaming);
    expect(change).toHaveBeenLastCalledWith({ message_delivery: "streaming" });
    expect(apply).not.toHaveBeenCalled();
    fireEvent.click(screen.getByRole("button", { name: "Reset viewer preferences" }));
    expect(reset).toHaveBeenCalledOnce();
    fireEvent.click(screen.getByRole("button", { name: "Close settings" }));
    expect(close).toHaveBeenCalledOnce();
  });

  it("identifies the selected machine and exposes source paths only as detected records", () => {
    render(<SettingsPage {...props({ settings: { ...snapshot, reader: { ...snapshot.reader, editable: false, edit_reason: "Remote reader configuration is read-only." } } })} />);
    openSources();
    expect(screen.getByRole("heading", { name: "Sources & reader" })).toBeInTheDocument();
    expect(within(screen.getByRole("region", { name: "Sources & reader" })).getByText("Dev machine", { selector: ".settings-page__scope" })).toBeInTheDocument();
    expect(screen.getByRole("checkbox", { name: "Native inspection records" })).toBeDisabled();
    expect(screen.getByText("Remote reader configuration is read-only.")).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "Apply reader settings" })).not.toBeInTheDocument();
    expect(screen.getByText("/home/host/.codex/sessions").tagName).toBe("CODE");
    expect(screen.getByText("Not found")).toBeInTheDocument();
    expect(screen.getByText("Database")).toBeInTheDocument();
    expect(screen.queryByRole("textbox")).not.toBeInTheDocument();
    openHosting();
    expect(screen.getByText("Remote hosting configuration is unavailable.")).toBeInTheDocument();
  });

  it("retains dirty reader drafts across live snapshots and section changes, then discards explicitly", () => {
    const current = props();
    const view = render(<SettingsPage {...current} />);
    openSources();
    fireEvent.click(screen.getByRole("checkbox", { name: "Native inspection records" }));
    expect(current.on_reader_apply).not.toHaveBeenCalled();
    const updated: MachineSettingsSnapshot = { ...snapshot, reader: { ...snapshot.reader, status: { ...snapshot.reader.status, phase: "starting" } } };
    view.rerender(<SettingsPage {...current} settings={updated} />);
    expect(screen.getByRole("checkbox", { name: "Native inspection records" })).toBeChecked();
    openPreferences(); openSources();
    expect(screen.getByRole("checkbox", { name: "Native inspection records" })).toBeChecked();
    view.rerender(<SettingsPage {...current} settings={updated} settings_error="Status refresh failed." />);
    expect(screen.getByRole("checkbox", { name: "Native inspection records" })).toBeChecked();
    fireEvent.click(screen.getByRole("button", { name: "Discard changes" }));
    expect(screen.getByRole("checkbox", { name: "Native inspection records" })).not.toBeChecked();
    expect(screen.getByRole("button", { name: "Apply reader settings" })).toBeDisabled();
  });

  it("retains a changed inspection setting after a rejected Apply", async () => {
    const apply = vi.fn().mockRejectedValue(new Error("Could not save reader settings."));
    render(<SettingsPage {...props({ on_reader_apply: apply })} />);
    openSources();
    const native = screen.getByRole("checkbox", { name: "Native inspection records" });
    fireEvent.click(native);
    await act(async () => fireEvent.click(screen.getByRole("button", { name: "Apply reader settings" })));
    expect(apply).toHaveBeenCalledExactlyOnceWith({ include_native: true });
    expect(screen.getByRole("alert")).toHaveTextContent("Could not save reader settings.");
    expect(native).toBeChecked();
    expect(screen.getByRole("button", { name: "Apply reader settings" })).toBeEnabled();
  });

  it("follows saved settings after edits are undone or confirmed by a live snapshot", () => {
    const current = props();
    const view = render(<SettingsPage {...current} />);
    openSources();
    const native = screen.getByRole("checkbox", { name: "Native inspection records" });
    fireEvent.click(native);
    fireEvent.click(native);
    expect(screen.getByRole("button", { name: "Apply reader settings" })).toBeDisabled();
    const saved: MachineSettingsSnapshot = { ...snapshot, reader: { ...snapshot.reader, status: { ...snapshot.reader.status, settings: { include_native: true } } } };
    view.rerender(<SettingsPage {...current} settings={saved} />);
    expect(native).toBeChecked();
    expect(screen.getByRole("button", { name: "Apply reader settings" })).toBeDisabled();
    fireEvent.click(native);
    view.rerender(<SettingsPage {...current} settings={snapshot} />);
    expect(screen.getByRole("button", { name: "Apply reader settings" })).toBeDisabled();
    view.rerender(<SettingsPage {...current} settings={saved} />);
    expect(native).toBeChecked();
    expect(current.on_reader_apply).not.toHaveBeenCalled();
  });

  it("disables pending changes and resets reader drafts when the selected machine changes", async () => {
    let resolve!: () => void;
    const apply = vi.fn(() => new Promise<void>((done) => { resolve = done; }));
    const current = props({ on_reader_apply: apply });
    const view = render(<SettingsPage {...current} />);
    openSources();
    fireEvent.click(screen.getByRole("checkbox", { name: "Native inspection records" }));
    fireEvent.click(screen.getByRole("button", { name: "Apply reader settings" }));
    expect(screen.getByRole("checkbox", { name: "Native inspection records" })).toBeDisabled();
    expect(screen.getByRole("button", { name: "Applying…" })).toBeDisabled();
    await act(async () => resolve());
    expect(screen.getByText("Reader settings applied.")).toBeInTheDocument();
    fireEvent.click(screen.getByRole("checkbox", { name: "Native inspection records" }));
    view.rerender(<SettingsPage {...current} machine_key="hub:other" machine_label="Other machine" settings={{ ...snapshot, reader: { ...snapshot.reader, editable: false } }} />);
    expect(screen.getByRole("checkbox", { name: "Native inspection records" })).not.toBeChecked();
    expect(screen.getByRole("checkbox", { name: "Native inspection records" })).toBeDisabled();
  });

  it("keeps device preferences usable while machine settings load or fail and offers retry", () => {
    const current = props({ settings: null, settings_loading: true });
    const view = render(<SettingsPage {...current} />);
    expect(screen.getByRole("combobox", { name: "Sidebar grouping" })).toBeEnabled();
    openSources();
    expect(screen.getByRole("status")).toHaveTextContent("Loading machine settings…");
    view.rerender(<SettingsPage {...current} settings_loading={false} settings_error="Machine settings require owner access." />);
    expect(screen.getByRole("alert")).toHaveTextContent("Machine settings require owner access.");
    expect(screen.queryByRole("checkbox", { name: "Native inspection records" })).not.toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: "Retry machine settings" }));
    expect(current.on_settings_retry).toHaveBeenCalledOnce();
    openPreferences();
    expect(screen.getByRole("combobox", { name: "Background sessions" })).toBeEnabled();
  });

  it("renders supplied hosting controls without loading secrets or conflating viewer reset", () => {
    const open_host = vi.fn(); const reset = vi.fn();
    render(<SettingsPage {...props({ on_preferences_reset: reset, hosting: <div><p>This computer is available while the app is open.</p><button onClick={open_host} type="button">Host this computer</button></div> })} />);
    openHosting();
    expect(screen.getByRole("heading", { name: "Hosting & access" })).toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: "Host this computer" }));
    expect(open_host).toHaveBeenCalledOnce();
    expect(reset).not.toHaveBeenCalled();
    expect(screen.queryByRole("img")).not.toBeInTheDocument();
  });
});
