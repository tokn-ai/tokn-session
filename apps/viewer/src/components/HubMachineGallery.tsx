import { useId } from "react";
import type { HubAccessService } from "../lib/hubAccess";
import type { SavedHubHost } from "../lib/types";
import { useHubPresence } from "../lib/useHubPresence";
import { HubMachineCard } from "./HubMachineCard";
import "./HubMachineGallery.css";

interface HubMachineGalleryProps {
  visible?: boolean;
  resumable_host_id?: string;
  service: HubAccessService;
  hosts: SavedHubHost[];
  busy: boolean;
  opening_host_id?: string;
  on_open: (host: SavedHubHost) => void;
}

export function HubMachineGallery({ visible = true, resumable_host_id, service, hosts, busy, opening_host_id, on_open }: HubMachineGalleryProps) {
  const heading_id = useId();
  const presence = useHubPresence(service, hosts.map((host) => host.host_id), visible);
  if (!visible) return null;
  return <section className="hub-gallery" aria-labelledby={heading_id}>
    <header className="hub-gallery__heading"><h2 id={heading_id}>Your machines</h2><span aria-label={`${hosts.length} machines`}>{hosts.length}</span></header>
    <ul className="hub-machine-grid" aria-label="Machines">
      {hosts.map((host) => <HubMachineCard key={host.host_id} host={host} status={presence.get(host.host_id)!}
        resumable={resumable_host_id === host.host_id} busy={busy} opening={opening_host_id === host.host_id} on_open={on_open} />)}
    </ul>
    {hosts.length === 0 && <div className="hub-empty"><h3>No machines yet</h3>
      <p>Machines appear here automatically when a host enrolls with this Hub.</p></div>}
  </section>;
}
