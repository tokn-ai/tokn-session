import type { InputReceipt } from "@tokn/pet-client/protocol";
import type { PetFocus } from "./state";

/** Capture the exact observed key when editing begins. A focus change or a
 * provisional subagent must never redirect a draft to another session. */
export function inputTarget(focus?: PetFocus): string | undefined {
  return focus && !focus.is_provisional ? focus.session_key : undefined;
}

export function sessionInputAdmissionStatus(receipt: InputReceipt): string {
  const label = {
    accepted: "Accepted",
    not_sent: "Not sent",
    pending: "Delivery pending",
    unknown: "Delivery unknown"
  }[receipt.status];
  return receipt.message ? label + " · " + receipt.message : label;
}
