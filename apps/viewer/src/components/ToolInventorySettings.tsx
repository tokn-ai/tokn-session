import { useId, useRef, useState } from "react";
import { installTool, removeTool, updateTool } from "../lib/tauri";
import type { InventoryTool, ToolCopy, ToolInventory } from "../lib/types";
import { useToolInventory } from "../lib/useToolInventory";
import "./ToolInventorySettings.css";

const source_names: Record<ToolCopy["source"], string> = {
  bundled: "Bundled",
  tokn_installed: "Tokn-installed",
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
      {tool.installable && <button type="button" disabled={disabled || !!confirming} aria-label={`Update ${tool.name}`}
        aria-describedby={path_id} onClick={() => change(`Updating ${tool.name}…`, () => updateTool(request))}>Update</button>}
      <button type="button" ref={remove_button} disabled={disabled} aria-expanded={!!confirming} aria-label={`Remove ${tool.name}`}
        aria-describedby={path_id} onClick={() => setConfirmation(confirming ? null : request.generation)}>Remove</button>
    </div>}
    {managed && !request && <p className="tool-inventory__note">Refresh to verify this copy before making changes.</p>}
    {request && copy.ready === false && <p className="tool-inventory__note">
      {tool.installable ? "The executable is missing or damaged. Update to repair it." : "The executable is missing or damaged."}
    </p>}
    {confirming && <div className="tool-inventory__confirm">
      <p>Remove this Tokn-installed copy of {tool.name}?</p>
      <button type="button" autoFocus disabled={disabled} onClick={() => {
        setConfirmation(null);
        remove_button.current?.focus();
      }}>Keep copy</button>
      <button type="button" disabled={disabled} aria-describedby={path_id}
        onClick={() => { setConfirmation(null); change(`Removing ${tool.name}…`, () => removeTool(request)); }}>Remove copy</button>
    </div>}
  </li>;
}

function ToolCard({ tool, disabled, change }: { tool: InventoryTool; disabled: boolean; change: Change }) {
  const id = useId();
  const installed = tool.copies.some((copy) => copy.source === "tokn_installed");
  return <article className="tool-inventory__tool" aria-labelledby={id}>
    <div className="tool-inventory__heading">
      <h5 id={id}>{tool.name}</h5>
      {tool.copies.length > 1 && <span className="tool-inventory__count">{tool.copies.length} copies</span>}
      {!tool.installable && !installed && tool.copies.length > 0 && <span className="tool-inventory__count">Discovery only</span>}
      {tool.installable && !installed && !tool.issue && <button type="button" disabled={disabled} aria-label={`Install ${tool.name}`}
        onClick={() => change(`Installing ${tool.name}…`, () => installTool({ tool: tool.id }))}>Install</button>}
    </div>
    {tool.issue && <p className="settings-page__error" role="alert">{tool.issue}</p>}
    {tool.copies.length ? <ul aria-label={`Copies of ${tool.name}`}>{tool.copies.map((copy) =>
      <CopyRow key={JSON.stringify([copy.source, copy.path])} tool={tool} copy={copy} disabled={disabled} change={change} />
    )}</ul> : !tool.issue && <p className="tool-inventory__note">{tool.installable ? "No copies found." : "No copies found. Installation through Tokn is unavailable."}</p>}
    {tool.copies.length > 0 && !tool.copies.some((copy) => copy.selected) && <p className="tool-inventory__note">No default copy selected.</p>}
  </article>;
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
      <h4 id={heading_id}>{title}</h4>
      {tools.map((tool) => <ToolCard key={tool.id} tool={tool} disabled={disabled} change={change} />)}
      {show_endpoints && <div className="tool-inventory__tool">
        <div className="tool-inventory__heading"><h5>Remote MCP servers</h5></div>
        <ul aria-label="Registered external MCP servers">
          {endpoints.map((endpoint) =>
            <li key={JSON.stringify([endpoint.name, endpoint.url])} className="tool-inventory__copy">
              <div className="tool-inventory__copy-info">
                <div className="tool-inventory__metadata"><strong>{endpoint.name}</strong><span>External</span></div>
                <code>{endpoint.url}</code>
              </div>
            </li>
          )}
        </ul>
      </div>}
    </section>;
  })}</div>;
}

export function ToolInventorySettings({ active }: { active: boolean }) {
  const id = useId();
  const { inventory, status, read_error, action_error, refresh, change } = useToolInventory(active);
  return <section className="tool-inventory" aria-labelledby={id}>
    <div className="tool-inventory__heading">
      <h3 id={id}>Tools</h3>
      <button type="button" disabled={!active || !!status} onClick={refresh}>Refresh tools</button>
    </div>
    <p className="tool-inventory__intro">Executable copies on this computer. A project or runtime profile can override the default copy.</p>
    {status && <p className="tool-inventory__note" role="status">{status}</p>}
    {action_error && <p className="settings-page__error" role="alert">{action_error}</p>}
    {read_error && <p className="settings-page__error" role="alert">Couldn’t refresh tools. {read_error}</p>}
    {inventory && <InventoryGroups inventory={inventory} disabled={!active || !!status || !!read_error} change={change} />}
  </section>;
}
