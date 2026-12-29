import { useSubscriptionRead } from "./useSubscriptionRead";
import { createContext, useCallback, useEffect, useMemo, useRef, useState } from "react";
import { createUuid } from "./id";
import { getSessionControl, setSessionControl, cancelSessionTurn } from "./tauri";
import { captureTransport, viewerStorageScope } from "./transport";
import { errorMessage } from "./state";
import type { SessionControlStatus, SessionSummary, SessionTransport, TurnTarget } from "./types";

interface ControlView {
  owner: string;
  status: SessionControlStatus | null;
  checking: boolean;
  changing: boolean;
  stopping: boolean;
  error: string | null;
  notice: string | null;
  revision: number;
  binding_key: string | null;
  read_failed?: boolean;
  stop_error?: string | null;
}
interface ControlRead {
  generation: number;
  started: boolean;
  blocking: boolean;
  done: Promise<void>;
}
const emptyView = (owner: string): ControlView => ({ owner, status: null, checking: true,
  changing: false, stopping: false, error: null, notice: null, revision: 0, binding_key: null });
const bindingKey = (status: SessionControlStatus) => JSON.stringify([status.transport, status.runtime_id, status.instance_id]);

function sameTurn(a: TurnTarget, b: TurnTarget) {
  if (a.type !== b.type || a.instance_id !== b.instance_id) return false;
  return a.type === "managed" || (b.type === "rpc" && a.runtime_id === b.runtime_id && a.execution_id === b.execution_id);
}

export const SessionControlContext = createContext<{ session_key: string | null; revision: string; blocked: boolean } | null>(null);

/** Host-owned routing is explicit. A failed RPC never chooses Desktop locally. */
export function useSessionControl(session: SessionSummary | null, refresh_key = 0,
  on_completed?: (session_key: string) => void | Promise<void>) {
  const provider = session?.provider;
  const gated_input = provider === "codex" || provider === "dsh";
  const live_activity = ["zcode", "qoder", "grok", "opencode", "dsh"].includes(provider ?? "");
  const enabled = !!session && (gated_input || live_activity) && !session.is_subagent;
  const session_key = enabled ? session.session_key : null;
  const scope = viewerStorageScope();
  const transport = useMemo(captureTransport, [scope]);
  const owner = JSON.stringify([scope, session_key]);
  const latest_owner = useRef(owner);
  latest_owner.current = owner;
  const generation = useRef(0);
  const read_tail = useRef<ControlRead | null>(null);
  const busy = useRef(false);
  const active = useRef(false);
  const [view, setView] = useState(() => emptyView(owner));
  const latest_view = useRef(view);
  const { read_failed, stop_error, ...value } = view.owner === owner ? view : emptyView(owner);
  // Keep watching the last confirmed RPC route through a temporary read error.
  // Consumers must get fresh confirmation before they can act on it again.
  const watch_codex_rpc = provider === "codex" && value.status?.can_select === true && value.status.transport === "rpc";
  const confirmed = read_failed ? null : value.status;
  const completed = useRef(on_completed);
  completed.current = on_completed;
  const update = useCallback((target: string, apply: (old: ControlView) => ControlView) => {
    if (!active.current || latest_owner.current !== target) return;
    const old = latest_view.current;
    latest_view.current = apply(old.owner === target ? old : emptyView(target));
    setView(latest_view.current);
  }, []);
  const readStatus = useCallback(async (quiet = false, acknowledge_stop = false) => {
    if (!session_key || busy.current || !active.current || latest_owner.current !== owner) return;
    if (!quiet) update(owner, (old) => ({ ...old, checking: true, error: null, stop_error: acknowledge_stop ? null : old.stop_error }));
    const current = generation.current;
    const previous = read_tail.current;
    if (previous?.generation === current && !previous.started) {
      previous.blocking ||= !quiet;
      return previous.done;
    }
    // Apply the in-flight snapshot even if more signals arrive. All signals
    // received during that read share one subsequent read and its promise.
    const read: ControlRead = { generation: current, started: false, blocking: !quiet, done: Promise.resolve() };
    read_tail.current = read;
    function stillCurrent() {
      return generation.current === current && active.current && latest_owner.current === owner;
    }
    function checking() {
      return read_tail.current !== read && read_tail.current?.blocking === true;
    }
    read.done = (async () => {
      try {
        if (previous?.generation === current) await previous.done;
        if (!stillCurrent()) return;
        read.started = true;
        const status = await getSessionControl({ session_key }, transport.invoke);
        if (!stillCurrent()) return;
        if (status.session_key !== session_key) throw new Error("Control status identifies another session.");
        const before = latest_view.current.owner === owner ? latest_view.current.status : null;
        let completion_error: string | null = null;
        if (before?.is_running === true && status.is_running === false
          && before.runtime_id === status.runtime_id && before.instance_id === status.instance_id) {
          try { await completed.current?.(session_key); }
          catch { completion_error = "Could not refresh messages."; }
          if (!stillCurrent()) return;
        }
        const blocking = checking();
        const binding = bindingKey(status);
        update(owner, (old) => {
          const replaced = old.binding_key !== null && old.binding_key !== binding;
          return { ...old, status, read_failed: false, checking: blocking, error: completion_error,
            stop_error: replaced ? null : old.stop_error, binding_key: binding, revision: old.revision + (replaced ? 1 : 0) };
        });
      } catch (error) {
        if (stillCurrent()) {
          const blocking = checking();
          update(owner, (old) => ({ ...old, read_failed: true, checking: blocking, error: errorMessage(error) }));
        }
      } finally {
        if (read_tail.current === read) read_tail.current = null;
      }
    })();
    return read.done;
  }, [owner, session_key, transport, update]);
  const refresh = useCallback((quiet = false) => readStatus(quiet, true), [readStatus]);

  useEffect(() => {
    active.current = true;
    busy.current = false;
    const stop = transport.on_close(() => {
      ++generation.current;
      busy.current = false;
      update(owner, (old) => ({ ...old, status: null, checking: false, changing: false, stopping: false,
        stop_error: null, notice: null, revision: old.revision + 1, error: "Machine disconnected. Reconnect to change session control." }));
      active.current = false;
    });
    return () => { active.current = false; ++generation.current; stop(); };
  }, [owner, transport, update]);
  const readConnected = useSubscriptionRead(readStatus, refresh_key, live_activity, session?.is_running);

  useEffect(() => {
    if (!session_key || (!live_activity && !watch_codex_rpc)) return;
    let cancelled = false;
    let unlisten: (() => void) | undefined;
    let stopOutput: (() => void) | undefined;
    if (provider === "qoder" || provider === "grok") {
      void transport.listen<{ session_key: string | null }>("session-live-output-changed", ({ payload }) => {
        if (!cancelled && (payload.session_key === null || payload.session_key === session_key)) void readStatus(true);
      }).then((stop) => {
        if (cancelled) stop();
        else {
          stopOutput = stop;
          // The routing listener may have already refreshed while this
          // listener was still connecting. Catch up on the missing interval.
          if (unlisten) void readStatus(true);
        }
      }).catch(() => {
        if (!cancelled) update(owner, (old) => ({ ...old, error: "Live output is unavailable. Refresh to check this session." }));
      });
    }
    void transport.listen("rpc-runtimes-changed", () => {
      if (!cancelled) void readStatus(watch_codex_rpc);
    }).then((stop) => {
      if (cancelled) stop();
      else { unlisten = stop; void (watch_codex_rpc ? readStatus(true) : readConnected()); }
    }).catch(() => {
      if (!cancelled) update(owner, (old) => ({ ...old, error: "Live control updates are unavailable. Retry control to check this session." }));
    });
    return () => { cancelled = true; unlisten?.(); stopOutput?.(); };
  }, [owner, provider, live_activity, watch_codex_rpc, readStatus, readConnected, session_key, transport, update]);

  function actionStatus() {
    const current = latest_view.current;
    if (!active.current || latest_owner.current !== owner || current.owner !== owner || busy.current
      || current.read_failed || current.checking || !confirmed || current.binding_key !== bindingKey(confirmed)) return null;
    return current.status;
  }
  async function choose(next: SessionTransport) {
    const status = actionStatus();
    if (!session_key || !status?.can_select || next === status.transport) return;
    busy.current = true;
    const request = ++generation.current;
    update(owner, (old) => ({ ...old, changing: true, error: null, stop_error: null, notice: null, revision: old.revision + 1 }));
    try {
      const status = await setSessionControl({ session_key, request_id: createUuid(), transport: next }, transport.invoke);
      if (generation.current !== request) return;
      if (status.session_key !== session_key) throw new Error("Control response identifies another session.");
      update(owner, (old) => ({ ...old, status, changing: false, binding_key: bindingKey(status), revision: old.revision + 1 }));
    } catch (error) {
      if (generation.current === request) {
        update(owner, (old) => ({ ...old, status: null, changing: false,
          revision: old.revision + 1, error: `Could not confirm session control. ${errorMessage(error)}` }));
      }
    } finally {
      if (generation.current === request) busy.current = false;
    }
  }
  async function cancel() {
    const target = confirmed?.cancel_target;
    const status = actionStatus();
    if (!session_key || !target || !status?.cancel_target || status.transport !== "rpc"
      || !status.available || !sameTurn(target, status.cancel_target)) return;
    busy.current = true;
    const request = ++generation.current;
    update(owner, (old) => ({ ...old, stopping: true, error: null, stop_error: null, notice: null }));
    try {
      const request_id = createUuid();
      const result = await cancelSessionTurn({ session_key, request_id, target }, transport.invoke);
      if (generation.current !== request) return;
      if (result.request_id !== request_id || result.status !== "accepted") throw new Error(result.message || "Cancellation was not confirmed. Check the session before retrying.");
      update(owner, (old) => ({ ...old, stopping: false, notice: result.message || "Stop requested." }));
    } catch (error) {
      if (generation.current === request) update(owner, (old) => ({ ...old, stopping: false, stop_error: errorMessage(error) }));
    } finally {
      if (generation.current === request) {
        busy.current = false;
        if (live_activity || watch_codex_rpc) void readStatus(watch_codex_rpc);
      }
    }
  }
  // Single-transport agents keep optional Stop inspection independent of input.
  const blocked = gated_input && !!session_key && (value.checking || value.changing || !confirmed);
  const revision = JSON.stringify([owner, value.revision]);
  return { ...value, status: confirmed, error: value.error ?? stop_error ?? null,
    provider: session?.provider, enabled, blocked, revision, choose, cancel, refresh };
}
export type SessionControlController = ReturnType<typeof useSessionControl>;
