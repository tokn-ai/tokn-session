import { useCallback, useEffect, useRef, useState } from "react";
import { getToolInventory } from "./tauri";
import type { ToolInventory } from "./types";

interface ToolChange {
  status: string;
  result: Promise<string | null>;
}

// Native changes continue when Settings closes or switches machines. A reopened
// local panel waits for the same change before offering another mutation.
let local_change: ToolChange | null = null;

function describe(error: unknown): string {
  return error instanceof Error ? error.message : String(error);
}

export function useToolInventory(active: boolean) {
  const revision = useRef(0);
  const busy = useRef(false);
  const [inventory, setInventory] = useState<ToolInventory | null>(null);
  const [status, setStatus] = useState("");
  const [read_error, setReadError] = useState("");
  const [action_error, setActionError] = useState("");

  const read = useCallback(async (change: ToolChange | null) => {
    const request = ++revision.current;
    busy.current = true;
    setReadError("");
    setActionError("");
    setStatus(change?.status ?? "Checking tools…");
    if (change) {
      const failure = await change.result;
      if (request !== revision.current) return;
      setActionError(failure ?? "");
      setStatus("Checking tools…");
    }
    try {
      const next = await getToolInventory();
      if (request === revision.current) setInventory(next);
    } catch (error) {
      if (request === revision.current) setReadError(describe(error));
    } finally {
      if (request === revision.current) {
        busy.current = false;
        setStatus("");
      }
    }
  }, []);

  useEffect(() => {
    if (active) void read(local_change);
    return () => { revision.current += 1; busy.current = false; };
  }, [active, read]);

  function refresh() {
    if (active && !busy.current) void read(local_change);
  }

  function change(status: string, operation: () => Promise<void>) {
    if (!active || busy.current || local_change || !inventory || read_error) return;
    const result = operation().then(() => null, describe);
    const current = { status, result };
    local_change = current;
    void result.then(() => { if (local_change === current) local_change = null; });
    void read(current);
  }

  return { inventory, status, read_error, action_error, refresh, change };
}
