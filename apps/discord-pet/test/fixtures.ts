import type { PetEvent } from "@tokn/pet-client/protocol";

export function petEvent(
  event: Record<string, unknown>,
  overrides: Partial<PetEvent> = {}
): PetEvent {
  return {
    session_key: "verified-key",
    topic: "codex.session-12345678",
    session: {
      provider: "codex",
      session_id: "session-12345678",
      parent_session_id: null,
      project: {
        project_name: "tokn-agent"
      }
    },
    event: {
      type: "message",
      ...event
    },
    ...overrides
  };
}
