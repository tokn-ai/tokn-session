import type { PetEvent } from "@tokn/pet-client/protocol";

export function petEvent(
  overrides: Partial<PetEvent> = {}
): PetEvent {
  return {
    session_key: "verified-key",
    topic: "codex.session",
    session: {
      provider: "codex",
      session_id: "session",
      parent_session_id: null,
      project: {
        repository_name: "volty-web"
      }
    },
    event: {
      type: "message",
      role: "user",
      delivery: "unspecified",
      phase: "finished",
      text: "hello"
    },
    ...overrides
  };
}
