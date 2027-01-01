import { hubHostLabel } from "../lib/hubDeviceStore";
import type { SavedHubHost } from "../lib/types";
import type { MachinePresenceStatus } from "../lib/useHubPresence";
import { ChevronIcon, ServerIcon } from "./Icons";

interface HubMachineCardProps {
  host: SavedHubHost;
  status: MachinePresenceStatus;
  busy: boolean;
  opening: boolean;
  resumable?: boolean;
  on_open: (host: SavedHubHost) => void;
}

const presence_labels = {
  checking: "Checking…",
  unavailable: "Status unavailable",
  online: "Online",
  offline: "Offline",
};

export function HubMachineCard({ host, status, busy, opening, resumable, on_open }: HubMachineCardProps) {
  const label = hubHostLabel(host);
  const action = resumable ? "Resume" : "Open";
  return <li className="hub-machine-card">
    <div className="hub-machine-card__body">
      <div className="hub-machine-card__top">
        <span className="hub-machine-card__icon"><ServerIcon /></span>
        <div className="hub-machine-card__status">
          <span className={`hub-machine-card__presence is-${status.state}`} title={status.error ?? "Connector status reported by the Hub"}>
            {presence_labels[status.state]}
          </span>
          {status.connector_version && <span title="Connector version">v{status.connector_version}</span>}
        </div>
      </div>
      <div className="hub-machine-card__identity">
        <h3>{label}</h3>
        {host.machine_address && host.machine_address !== label && <p>{host.machine_address}</p>}
      </div>
    </div>
    <div className="hub-machine-card__footer">
      <span className="hub-machine-card__trust">Trusted device</span>
      <button className="hub-machine-card__primary" type="button" disabled={busy}
        aria-label={`${action} ${label}`} onClick={() => on_open(host)}>
        {opening ? "Connecting…" : action}<ChevronIcon />
      </button>
    </div>
  </li>;
}
