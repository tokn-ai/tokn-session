import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, expect, it, vi } from "vitest";
import { installViewerHost, viewerHost, type ViewerHost } from "../lib/platform";
import type { ToolCopy, ToolInventory } from "../lib/types";
import { ToolInventorySettings } from "./ToolInventorySettings";

let restore: (() => void) | undefined;
function host(command: (name: string, payload?: Record<string, unknown>) => Promise<unknown>, kind: ViewerHost["kind"] = "desktop") {
  restore?.();
  const original = viewerHost();
  const invoke = vi.fn(command);
  restore = installViewerHost({ ...original, kind, invoke: invoke as ViewerHost["invoke"],
    capabilities: { ...original.capabilities, runtime_management: kind === "desktop" } });
  return invoke;
}
afterEach(() => { cleanup(); restore?.(); restore = undefined; });

const external: ToolCopy = { source: "external", path: "/opt/tools/search", version: null, generation: null, selected: true, ready: true };
const managed: ToolCopy = { source: "tokn_installed", path: "/data/tools/search", version: "2.1", generation: "installed-a", selected: false, ready: true };
const bundled: ToolCopy = { source: "bundled", path: "/app/resources/bin/search", version: "2.0", generation: null, selected: false, ready: true };
function inventory(copies: ToolCopy[], install_changes_default = false): ToolInventory {
  return { tools: [{ id: "search", name: "Search", group: "common", installable: true, install_changes_default, copies }] };
}

it("orders tools by purpose, identifies the default copy and lists read-only MCP servers with common tools", async () => {
  const snapshot = inventory([managed, bundled, external]);
  snapshot.tools.push({ id: "agent", name: "Agent CLI", group: "agents", installable: true, copies: [external] });
  snapshot.tools.push({ id: "tokn_session", name: "Tokn Session", group: "tokn", installable: false, copies: [] });
  snapshot.tools.push({ id: "unavailable", name: "Other utility", group: "common", installable: false, copies: [] });
  snapshot.tools.push({ id: "formatter", name: "Formatter", group: "common", installable: false, copies: [{ ...external, path: "/opt/tools/format", selected: false }] });
  snapshot.endpoints = [{ name: "Docs server", url: "https://tools.example.test/mcp" }];
  const invoke = host(async () => snapshot);
  render(<ToolInventorySettings active />);
  const common = within(await screen.findByRole("region", { name: "Common tools" }));
  expect(screen.getAllByRole("heading", { level: 3 }).map((heading) => heading.textContent)).toEqual(["Tokn", "Agents", "Common tools"]);
  expect(within(screen.getByRole("region", { name: "Tokn" })).getByRole("article", { name: "Tokn Session" })).toBeVisible();
  expect(within(screen.getByRole("region", { name: "Agents" })).getByRole("article", { name: "Agent CLI" })).toBeVisible();
  const tool = within(common.getByRole("article", { name: "Search" }));
  const toggle = tool.getByRole("button", { name: "Search" });
  expect(toggle).toHaveAttribute("aria-expanded", "false");
  expect(toggle).toHaveAccessibleDescription("Version unknown External 3 copies");
  expect(tool.queryByText(external.path)).toBeNull();
  fireEvent.click(toggle);
  expect(toggle).toHaveAttribute("aria-expanded", "true");
  const rows = tool.getAllByRole("listitem").map((row) => within(row));
  for (const [index, copy] of [external, managed, bundled].entries()) {
    expect(rows[index].getByText(copy.path)).toBeVisible();
    expect(rows[index].getByText(copy.version ? `Version ${copy.version}` : "Version unknown")).toBeVisible();
    expect(rows[index].queryAllByRole("button")).toHaveLength(copy.source === "tokn_installed" ? 2 : 0);
  }
  expect(rows[0].getByText("External")).toBeVisible();
  expect(rows[0].getByText("Default")).toBeVisible();
  expect(rows[1].getByText("Managed")).toBeVisible();
  expect(rows[2].getByText("Bundled")).toBeVisible();
  expect(tool.queryByRole("button", { name: "Install with Tokn (Search)" })).toBeNull();
  fireEvent.click(toggle);
  expect(tool.queryByRole("list", { name: "Copies of Search" })).toBeNull();
  const missing = within(screen.getByRole("article", { name: "Other utility" }));
  expect(missing.getByText("Not found")).toBeVisible();
  expect(missing.queryByRole("button")).toBeNull();
  const formatter = within(screen.getByRole("article", { name: "Formatter" }));
  expect(formatter.getByText("No default")).toBeVisible();
  expect(formatter.queryByRole("button", { name: "Install with Tokn (Formatter)" })).toBeNull();
  fireEvent.click(common.getByRole("button", { name: "Remote MCP servers" }));
  const servers = within(common.getByRole("list", { name: "Registered external MCP servers" }));
  expect(servers.getByText("Docs server")).toBeVisible();
  expect(servers.getByText("https://tools.example.test/mcp")).toBeVisible();
  expect(servers.queryByRole("button")).toBeNull();
  expect(servers.queryByRole("link")).toBeNull();
  expect(invoke.mock.calls).toEqual([["get_tool_inventory", undefined]]);
});

it("shows an endpoint-only common group and omits empty groups", async () => {
  host(async () => ({ tools: [], endpoints: [{ name: "Docs", url: "https://docs.example.test/mcp" }] }));
  render(<ToolInventorySettings active />);
  const group = within(await screen.findByRole("region", { name: "Common tools" }));
  expect(group.getByRole("button", { name: "Remote MCP servers" })).toHaveAccessibleDescription("1 server");
  expect(screen.queryByRole("region", { name: "Agents" })).toBeNull();
  expect(screen.queryByRole("region", { name: "Tokn" })).toBeNull();
  expect(screen.queryByText("No executable tools found on this computer.")).toBeNull();
});

it("keeps other copies visible and other tools installable when one installation receipt is invalid", async () => {
  const snapshot = inventory([external, bundled]);
  const issue = "The installed Search receipt could not be validated.";
  snapshot.tools[0].issue = issue;
  snapshot.tools.push({ id: "formatter", name: "Formatter", group: "common", installable: true, copies: [], issue: null });
  const invoke = host(async (name) => { if (name === "get_tool_inventory") return snapshot; });
  render(<ToolInventorySettings active />);
  const search = within(await screen.findByRole("article", { name: "Search" }));
  expect(search.getByRole("alert")).toHaveTextContent(issue);
  fireEvent.click(search.getByRole("button", { name: "Search" }));
  expect(search.getByText(external.path)).toBeVisible();
  expect(search.getByText(bundled.path)).toBeVisible();
  expect(search.queryByRole("button", { name: "Install with Tokn (Search)" })).toBeNull();
  const install_formatter = screen.getByRole("button", { name: "Install with Tokn (Formatter)" });
  expect(install_formatter).not.toHaveAccessibleDescription();
  fireEvent.click(install_formatter);
  await waitFor(() => expect(invoke).toHaveBeenCalledWith("install_tool", { request: { tool: "formatter" } }));
  await waitFor(() => expect(screen.getByRole("button", { name: "Refresh tools" })).toBeEnabled());
});

it("explains a change to the default, installs alongside an external copy and manages only the Tokn copy", async () => {
  let copies = [external];
  const invoke = host(async (name) => {
    switch (name) {
      case "get_tool_inventory": return inventory(copies, copies.length === 1);
      case "install_tool": copies = [{ ...external, selected: false }, { ...managed, selected: true }]; return;
      case "update_tool": copies = [{ ...external, selected: false }, { ...managed, selected: true, generation: "installed-b", version: "2.2" }]; return;
      case "remove_tool": copies = [external]; return;
      default: throw new Error(name);
    }
  });
  render(<ToolInventorySettings active />);
  const install = await screen.findByRole("button", { name: "Install with Tokn (Search)" });
  expect(install).toHaveAccessibleDescription("Becomes Tokn’s default for new launches without an override.");
  fireEvent.click(install);
  await screen.findByText("2 copies");
  const toggle = screen.getByRole("button", { name: "Search" });
  expect(toggle).toHaveAccessibleDescription("2.1 Managed 2 copies");
  expect(screen.queryByText(external.path)).toBeNull();
  fireEvent.click(toggle);
  fireEvent.click(await screen.findByRole("button", { name: "Update Search" }));
  await screen.findByText("Version 2.2");
  const remove = screen.getByRole("button", { name: "Remove Search" });
  fireEvent.click(remove);
  expect(screen.getByRole("button", { name: "Keep copy" })).toHaveFocus();
  fireEvent.click(screen.getByRole("button", { name: "Keep copy" }));
  expect(remove).toHaveFocus();
  expect(invoke).not.toHaveBeenCalledWith("remove_tool", expect.anything());
  fireEvent.click(remove);
  fireEvent.click(screen.getByRole("button", { name: "Remove copy" }));
  await screen.findByRole("button", { name: "Install with Tokn (Search)" });
  expect(screen.getByText(external.path)).toBeVisible();
  expect(invoke.mock.calls).toEqual([
    ["get_tool_inventory", undefined], ["install_tool", { request: { tool: "search" } }], ["get_tool_inventory", undefined],
    ["update_tool", { request: { tool: "search", source: "tokn_installed", generation: "installed-a" } }], ["get_tool_inventory", undefined],
    ["remove_tool", { request: { tool: "search", source: "tokn_installed", generation: "installed-b" } }], ["get_tool_inventory", undefined],
  ]);
});

it("retires a stale removal confirmation and only allows changes after a successful read", async () => {
  let snapshot = inventory([managed]);
  let read_failure = false;
  const invoke = host(async (name) => {
    if (name === "update_tool") throw new Error("This copy is in use.");
    if (read_failure) throw new Error("Inventory is busy.");
    return snapshot;
  });
  render(<ToolInventorySettings active />);
  fireEvent.click(await screen.findByRole("button", { name: "Search" }));
  fireEvent.click(await screen.findByRole("button", { name: "Remove Search" }));
  snapshot = inventory([{ ...managed, version: "3.0", generation: "replaced" }]);
  fireEvent.click(screen.getByRole("button", { name: "Refresh tools" }));
  await screen.findByText("Version 3.0");
  expect(screen.queryByRole("button", { name: "Remove copy" })).toBeNull();
  read_failure = true;
  fireEvent.click(screen.getByRole("button", { name: "Update Search" }));
  await screen.findByText("This copy is in use.");
  await screen.findByText(/Inventory is busy/);
  expect(screen.getByRole("button", { name: "Update Search" })).toBeDisabled();
  read_failure = false;
  fireEvent.click(screen.getByRole("button", { name: "Refresh tools" }));
  await waitFor(() => expect(screen.getByRole("button", { name: "Update Search" })).toBeEnabled());
  expect(screen.queryByRole("alert")).toBeNull();
  expect(invoke).not.toHaveBeenCalledWith("remove_tool", expect.anything());
});

it("keeps a damaged managed copy actionable until an update repairs it", async () => {
  let ready = false;
  host(async (name) => {
    if (name === "update_tool") { ready = true; return; }
    return inventory([{ ...managed, ready }]);
  });
  render(<ToolInventorySettings active />);
  const toggle = await screen.findByRole("button", { name: "Search" });
  expect(toggle).toHaveAccessibleDescription(/Managed copy needs repair/);
  fireEvent.click(toggle);
  const notice = await screen.findByText("The executable is missing or damaged.");
  expect(screen.getByRole("button", { name: "Remove Search" })).toBeEnabled();
  fireEvent.click(screen.getByRole("button", { name: "Repair Search" }));
  await waitFor(() => expect(notice).not.toBeInTheDocument());
});

it("waits for a pending native install when Settings is reopened", async () => {
  let finish!: () => void;
  const install = new Promise<void>((resolve) => { finish = resolve; });
  let copies: ToolCopy[] = [];
  const invoke = host(async (name) => {
    if (name === "install_tool") { await install; copies = [managed]; return; }
    return inventory(copies);
  });
  const view = render(<ToolInventorySettings active />);
  const button = await screen.findByRole("button", { name: "Install with Tokn (Search)" });
  fireEvent.click(button);
  fireEvent.click(button);
  expect(button).toBeDisabled();
  view.unmount();
  render(<ToolInventorySettings active />);
  expect(screen.getByRole("status")).toHaveTextContent("Installing Search…");
  expect(screen.getByRole("button", { name: "Refresh tools" })).toBeDisabled();
  expect(invoke.mock.calls.map(([name]) => name)).toEqual(["get_tool_inventory", "install_tool"]);
  await act(async () => { finish(); await install; });
  await screen.findByRole("button", { name: "Search" });
  expect(invoke.mock.calls.map(([name]) => name)).toEqual(["get_tool_inventory", "install_tool", "get_tool_inventory"]);
});
