import { useId, useRef, useState } from "react";
import { installTool, removeTool, updateTool } from "../lib/tauri";
import type { InventoryTool, ToolCopy, ToolInventory } from "../lib/types";
import { useToolInventory } from "../lib/useToolInventory";
import { ChevronIcon } from "./Icons";
import "./ToolInventorySettings.css";

const source_names: Record<ToolCopy["source"], string> = {
  bundled: "Bundled",
  tokn_installed: "Managed",
  external: "External",
};

type Change = (status: string, operation: () => Promise<void>) => void;

function CopyRow({ tool, copy, disabled, change }: {
  tool: InventoryTool; copy: ToolCopy; disabled: boolean; change: Change;
}) {
  const path_id = useId();
  const remove_button = useRef<HTMLButtonElement>(null);
  const [confirm_generation, setConfirmation] = useState<string | null>(null);
  const managed = copy.source === "tokn_installed";
  const request = managed && copy.generation
    ? { tool: tool.id, source: "tokn_installed" as const, generation: copy.generation } : null;
  const confirming = request && confirm_generation === request.generation;
  const needs_repair = managed && !copy.ready;
  const update_label = needs_repair ? "Repair" : "Update";
  return <li className="tool-inventory__copy">
    <div className="tool-inventory__copy-info">
      <div className="tool-inventory__metadata">
        <strong>{source_names[copy.source]}</strong>
        <span>{copy.version ? `Version ${copy.version}` : "Version unknown"}</span>
        {copy.selected && <span className="tool-inventory__default">Default</span>}
      </div>
      <code id={path_id}>{copy.path}</code>
    </div>
    {request && <div className="tool-inventory__actions">
      {tool.installable && <button type="button" disabled={disabled || !!confirming} aria-label={`${update_label} ${tool.name}`}
        aria-describedby={path_id} onClick={() => change(needs_repair ? `Repairing ${tool.name}…` : `Updating ${tool.name}…`, () => updateTool(request))}>
        {update_label}
      </button>}
      <button type="button" ref={remove_button} disabled={disabled} aria-expanded={!!confirming} aria-label={`Remove ${tool.name}`}
        aria-describedby={path_id} onClick={() => setConfirmation(confirming ? null : request.generation)}>Remove</button>
    </div>}
    {managed && !request && <p className="tool-inventory__note">Refresh to verify this copy before making changes.</p>}
    {request && needs_repair && <p className="tool-inventory__note">The executable is missing or damaged.</p>}
    {confirming && <div className="tool-inventory__confirm">
      <p>Remove this managed copy of {tool.name}?</p>
      <button type="button" autoFocus disabled={disabled} onClick={() => {
        setConfirmation(null);
        remove_button.current?.focus();
      }}>Keep copy</button>
      <button type="button" disabled={disabled} aria-describedby={path_id}
        onClick={() => { setConfirmation(null); change(`Removing ${tool.name}…`, () => removeTool(request)); }}>Remove copy</button>
    </div>}
  </li>;
}

function ToolRow({ tool, disabled, change }: { tool: InventoryTool; disabled: boolean; change: Change }) {
  const id = useId();
  const [expanded, setExpanded] = useState(false);
  const selected = tool.copies.find((copy) => copy.selected);
  const installed = tool.copies.find((copy) => copy.source === "tokn_installed");
  const can_install = tool.installable && !installed && !tool.issue;
  const changes_default = can_install && tool.install_changes_default;
  const count = tool.copies.length;
  const name_id = `${id}-name`;
  const summary_id = `${id}-summary`;
  const count_id = `${id}-count`;
  const details_id = `${id}-details`;
  const impact_id = `${id}-impact`;
  const summary = <span className="tool-inventory__summary">
    <span id={name_id} className="tool-inventory__name">{tool.name}</span>
    <span id={summary_id} className="tool-inventory__metadata tool-inventory__summary-meta">
      {selected ? <>
        <span className="tool-inventory__version">{selected.version ?? "Version unknown"}</span>{" "}
        <span>{source_names[selected.source]}</span>
      </> : <span>{count ? "No default" : "Not found"}</span>}
      {installed && !installed.ready && <>{" "}<span className="tool-inventory__attention">Managed copy needs repair</span></>}
    </span>
  </span>;
  return <article className="tool-inventory__tool" aria-labelledby={name_id}>
    <div className="tool-inventory__row">
      {count ? <button type="button" className="tool-inventory__toggle" aria-expanded={expanded}
        aria-controls={details_id} aria-labelledby={name_id} aria-describedby={`${summary_id} ${count_id}`}
        onClick={() => setExpanded((open) => !open)}>
        {summary}
        <span id={count_id} className="tool-inventory__count">{count} {count === 1 ? "copy" : "copies"}</span>
        <ChevronIcon className="tool-inventory__chevron" width={16} height={16} />
      </button> : <div className="tool-inventory__static">{summary}</div>}
      {can_install && <button className="tool-inventory__install" type="button" disabled={disabled}
        aria-label={`Install with Tokn (${tool.name})`} aria-describedby={changes_default ? impact_id : undefined}
        onClick={() => change(`Installing ${tool.name}…`, () => installTool({ tool: tool.id }))}>Install with Tokn</button>}
    </div>
    {changes_default && <p id={impact_id} className="tool-inventory__impact">
      Becomes Tokn’s default for new launches without an override.
    </p>}
    {tool.issue && <p className="settings-page__error tool-inventory__issue" role="alert">{tool.issue}</p>}
    {count > 0 && <div id={details_id} className="tool-inventory__details" hidden={!expanded}>
      {expanded && <ul aria-label={`Copies of ${tool.name}`}>
        {[...tool.copies].sort((a, b) => Number(b.selected) - Number(a.selected)).map((copy) =>
          <CopyRow key={JSON.stringify([copy.source, copy.path])} tool={tool} copy={copy} disabled={disabled} change={change} />)}
      </ul>}
    </div>}
  </article>;
}

function RemoteMcpServers({ endpoints }: { endpoints: NonNullable<ToolInventory["endpoints"]> }) {
  const id = useId();
  const [expanded, setExpanded] = useState(false);
  return <div className="tool-inventory__tool">
    <button type="button" className="tool-inventory__toggle" aria-expanded={expanded} aria-controls={id}
      aria-labelledby={`${id}-name`} aria-describedby={`${id}-count`}
      onClick={() => setExpanded((open) => !open)}>
      <span id={`${id}-name`} className="tool-inventory__summary tool-inventory__name">Remote MCP servers</span>
      <span id={`${id}-count`} className="tool-inventory__count">{endpoints.length} {endpoints.length === 1 ? "server" : "servers"}</span>
      <ChevronIcon className="tool-inventory__chevron" width={16} height={16} />
    </button>
    <div id={id} className="tool-inventory__details" hidden={!expanded}>
      <ul aria-label="Registered external MCP servers">
        {endpoints.map((endpoint) =>
          <li key={JSON.stringify([endpoint.name, endpoint.url])} className="tool-inventory__copy">
            <div className="tool-inventory__copy-info">
              <div className="tool-inventory__metadata"><strong>{endpoint.name}</strong><span>External</span></div>
              <code>{endpoint.url}</code>
            </div>
          </li>)}
      </ul>
    </div>
  </div>;
}

function InventoryGroups({ inventory, disabled, change }: { inventory: ToolInventory; disabled: boolean; change: Change }) {
  const id = useId();
  const groups: Record<InventoryTool["group"], { title: string; tools: InventoryTool[] }> = {
    tokn: { title: "Tokn", tools: [] },
    agents: { title: "Agents", tools: [] },
    common: { title: "Common tools", tools: [] },
  };
  for (const tool of inventory.tools) groups[tool.group].tools.push(tool);
  const endpoints = inventory.endpoints ?? [];
  if (!inventory.tools.length && !endpoints.length) {
    return <p className="tool-inventory__note">No executable tools found on this computer.</p>;
  }
  return <div className="tool-inventory__groups">{Object.entries(groups).map(([group, { title, tools }]) => {
    const show_endpoints = group === "common" && endpoints.length > 0;
    if (!tools.length && !show_endpoints) return null;
    const heading_id = `${id}-${group}`;
    return <section key={group} className="tool-inventory__group" aria-labelledby={heading_id}>
      <h3 id={heading_id}>{title}</h3>
      <div className="tool-inventory__list">
        {tools.map((tool) => <ToolRow key={tool.id} tool={tool} disabled={disabled} change={change} />)}
        {show_endpoints && <RemoteMcpServers endpoints={endpoints} />}
      </div>
    </section>;
  })}</div>;
}

export function ToolInventorySettings({ active, heading_id, machine_label }: {
  active: boolean; heading_id?: string; machine_label?: string;
}) {
  const { inventory, status, read_error, action_error, refresh, change } = useToolInventory(active);
  return <div className="tool-inventory">
    <div className="settings-page__section-heading tool-inventory__title">
      <div>
        {machine_label && <span className="settings-page__scope">{machine_label}</span>}
        <h2 id={heading_id}>Tools</h2>
      </div>
      <button type="button" disabled={!active || !!status} onClick={refresh}>Refresh tools</button>
    </div>
    <p className="tool-inventory__intro">Each row shows the default copy. A project or runtime profile can override it.</p>
    {status && <p className="tool-inventory__note" role="status">{status}</p>}
    {action_error && <p className="settings-page__error" role="alert">{action_error}</p>}
    {read_error && <p className="settings-page__error" role="alert">Couldn’t refresh tools. {read_error}</p>}
    {inventory && <InventoryGroups inventory={inventory} disabled={!active || !!status || !!read_error} change={change} />}
  </div>;
}
