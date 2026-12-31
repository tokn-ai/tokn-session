import { useState } from "react";
import { HubAccess } from "../components/HubAccess";
import { HubConnection } from "../components/HubConnection";
import { HubNavigation, useHubNavigation } from "../components/HubNavigation";
import type { HubStatus } from "../lib/hub";

// A direct link to administration doesn't need a machine service.
// Once opened, the workspace owns the connection for the document's lifetime.
function useVisited(visible: boolean) {
  const [visited, setVisited] = useState(visible);
  if (visible && !visited) setVisited(true);
  return visited || visible;
}

export function BrowserHub({ status, bootstrap_token }: { status: HubStatus; bootstrap_token?: string }) {
  const route = useHubNavigation();
  const [configured, setConfigured] = useState(status.configured);
  const [open_request, setOpenRequest] = useState<{ host_id: string }>();
  // A new private Hub has no one who could issue the first viewer code yet.
  const setup = !configured;
  const admin = route.page === "admin" || setup;
  const visited_workspace = useVisited(!admin);
  const [setup_token, setSetupToken] = useState(admin ? bootstrap_token : undefined);
  if (!admin && setup_token) setSetupToken(undefined);
  return <HubNavigation.Provider value={route.navigate}>
    {visited_workspace && <HubAccess visible={!admin} browser_view={{ host_id: route.host_id, on_change: route.showMachine, open_request }} />}
    {admin && <HubConnection initial_status={{ ...status, configured }} bootstrap_token={setup_token}
      on_open={(host_id) => { setOpenRequest({ host_id }); route.navigate("/"); }}
      on_configured={() => {
        if (setup) route.navigate("/admin");
        setConfigured(true);
        setSetupToken(undefined);
      }} />}
  </HubNavigation.Provider>;
}
