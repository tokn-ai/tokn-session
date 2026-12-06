import type { DashboardCoordinatorError } from "./types";

export const DASHBOARD_COORDINATOR_PROBLEMS = {
  invalid_profile: "Reconnect with the original teammate profile.",
  access_revoked: "This profile no longer has access to the Dashboard project.",
  unavailable: "Could not reach the project or private coordinator. Try again.",
  cursor_reset: "Reconnect to refresh the shared task.",
  protocol_error: "Tokn could not verify the coordinator request.",
  closed: "Reconnect to check the coordinator request.",
  busy: "Tokn is finishing a coordinator request. Try again.",
  invalid_state_dir: "Tokn could not read the local coordinator state folder.",
  coordinator_unavailable: "Check that your private coordinator is running, then refresh it here.",
  coordinator_incompatible: "Install matching builds of Tokn Viewer and the local Tokn daemon. Restart the daemon and reopen Dashboard.",
  coordinator_changed: "Your private coordinator changed. Refresh it before sending a new outcome.",
  coordinator_task_changed: "The shared task or board revision changed. Review the current selection before sending again.",
  invalid_coordinator_outcome: "Use plain text and shorten the outcome so it fits with the selected task context.",
  coordinator_request_unavailable: "Tokn could not verify the original coordinator request in this profile.",
  coordinator_unconfirmed: "Delivery is unconfirmed. Check the status of the original request.",
} satisfies Record<DashboardCoordinatorError, string>;
