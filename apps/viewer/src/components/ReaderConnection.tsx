import { useCallback, useEffect, useId, useRef, useState } from "react";
import { configureReader, getReaderStatus, listenForReaderStatus, listenForTransportReconnect } from "../lib/tauri";
import { useFloatingPanel } from "../lib/useFloatingPanel";
import { HostQuickControl } from "./HostSetup";
import { ChevronIcon, CloseIcon } from "./Icons";
import type { ReaderSettings, ReaderStatus } from "../lib/types";
import "./ConnectionPanel.css";

const PHASE_LABELS: Record<ReaderStatus["phase"], string> = {
  starting: "Connecting",
  live: "Live updates",
  stopped: "Reader stopped",
  failed: "Connection needs attention",
};
const STATUS_LOAD_ERROR = "Session reader status is unavailable.";

export function ReaderConnection({ on_open_machines }: { on_open_machines?: () => void }) {
  const [status, setStatus] = useState<ReaderStatus | null>(null);
  const [settings, setSettings] = useState<ReaderSettings>({ include_native: false });
  const [busy, setBusy] = useState(false);
  const [loadError, setLoadError] = useState<string | null>(null);
  const [saveError, setSaveError] = useState<string | null>(null);
  const statusRevision = useRef(0);
  const [is_open, setOpen] = useState(false);
  const panel_id = useId();
  const trigger_ref = useRef<HTMLButtonElement>(null);
  const close = useCallback(() => setOpen(false), []);
  const panel_ref = useFloatingPanel(is_open, close, trigger_ref);
  useEffect(() => {
    let disposed = false;
    let stop: (() => void) | undefined;
    let stopReconnect: (() => void) | undefined;
    let settingsInitialized = false;
    let connectionEpoch = 0;
    void listenForTransportReconnect(() => {
      if (disposed) return;
      const epoch = ++connectionEpoch;
      const before = statusRevision.current;
      void getReaderStatus().then((next) => {
        if (!disposed && epoch === connectionEpoch) {
          setLoadError(null);
          if (statusRevision.current === before) {
            statusRevision.current += 1;
            setStatus(next);
            if (!settingsInitialized) {
              settingsInitialized = true;
              setSettings(next.settings);
            }
          }
        }
      }).catch(() => {
        if (!disposed && epoch === connectionEpoch && statusRevision.current === before) {
          setLoadError(STATUS_LOAD_ERROR);
        }
      });
    }).then((unlisten) => {
      if (disposed) unlisten();
      else stopReconnect = unlisten;
    }).catch(() => {});
    const subscribeEpoch = connectionEpoch;
    const subscribeRevision = statusRevision.current;
    void listenForReaderStatus((next) => {
      statusRevision.current += 1;
      if (!disposed) {
        setStatus(next);
        setLoadError(null);
        if (!settingsInitialized) {
          settingsInitialized = true;
          setSettings(next.settings);
        }
      }
    }).then(async (unlisten) => {
      if (disposed) { unlisten(); return; }
      stop = unlisten;
      const epoch = connectionEpoch;
      const before = statusRevision.current;
      try {
        const next = await getReaderStatus();
        if (!disposed && epoch === connectionEpoch) {
          setLoadError(null);
          if (statusRevision.current === before) {
            statusRevision.current += 1;
            setStatus(next);
            if (!settingsInitialized) {
              settingsInitialized = true;
              setSettings(next.settings);
            }
          }
        }
      } catch {
        if (!disposed && epoch === connectionEpoch && statusRevision.current === before) {
          setLoadError(STATUS_LOAD_ERROR);
        }
      }
    }).catch(() => {
      if (!disposed && connectionEpoch === subscribeEpoch && statusRevision.current === subscribeRevision) {
        setLoadError(STATUS_LOAD_ERROR);
      }
    });
    return () => { disposed = true; stop?.(); stopReconnect?.(); };
  }, []);

  async function save() {
    if (busy || !status) return;
    setBusy(true);
    setSaveError(null);
    const before = statusRevision.current;
    try {
      const next = await configureReader(settings);
      if (statusRevision.current === before) {
        statusRevision.current += 1;
        setStatus(next);
      }
      setLoadError(null);
    } catch (error) {
      setSaveError(String(error));
    } finally {
      setBusy(false);
    }
  }

  const phase = status?.phase ?? "starting";
  const error = saveError ?? loadError;
  const label = saveError ? "Settings need attention"
    : loadError ? "Connection unavailable"
    : PHASE_LABELS[phase];

  return (
    <div className="connection-menu">
      <button
        aria-controls={panel_id}
        aria-expanded={is_open}
        aria-haspopup="dialog"
        aria-label={`${on_open_machines ? "This machine. " : ""}${label}. Connection settings`}
        className="status-bar__connection"
        data-phase={error ? "failed" : phase}
        onClick={() => {
          if (!is_open && status && !busy) setSettings(status.settings);
          setOpen((open) => !open);
        }}
        ref={trigger_ref}
        title="Connection settings"
        type="button"
      >
        <span aria-hidden="true" className="connection-dot" />
        <span>{on_open_machines ? `This machine · ${label}` : label}</span>
      </button>
      {is_open && <div
        aria-labelledby={`${panel_id}-title`}
        aria-modal="false"
        className="connection-panel"
        id={panel_id}
        ref={panel_ref}
        role="dialog"
        tabIndex={-1}
      >
        <header className="connection-panel__header">
          <div>
            <h2 id={`${panel_id}-title`}>Connection</h2>
            <p className="connection-panel__summary">{label}</p>
          </div>
          <button aria-label="Close connection settings" className="icon-button" onClick={close} type="button"><CloseIcon /></button>
        </header>
        {on_open_machines && <div className="connection-panel__machine">
          <dl className="connection-summary"><div><dt>Machine</dt><dd>This machine</dd></div></dl>
          <button className="connection-panel__primary" onClick={on_open_machines} type="button">Machines<ChevronIcon className="connection-panel__navigate" /></button>
        </div>}
        {on_open_machines && <HostQuickControl on_open_settings={close} return_focus={trigger_ref} />}
        <form className="reader-settings" onSubmit={(event) => { event.preventDefault(); void save(); }}>
          <label className="reader-native">
            <input type="checkbox" checked={settings.include_native} disabled={busy || !status} onChange={(event) => setSettings({ ...settings, include_native: event.target.checked })} />
            Include native records
          </label>
          <p>Include provider-specific details in the inspector for this machine.</p>
          {(error || status?.error) && <p role="alert">{error ?? status?.error}</p>}
          <div className="connection-panel__footer"><button className="connection-panel__apply" type="submit" disabled={busy || !status}>{busy ? "Saving…" : phase === "failed" ? "Retry" : "Apply"}</button></div>
        </form>
      </div>}
    </div>
  );
}
