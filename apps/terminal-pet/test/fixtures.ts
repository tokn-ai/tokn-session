import type { AgentEvent, PetEvent } from "@tokn/pet-client/protocol";

export function petEvent(
  event: AgentEvent,
  topic = "codex.session-1"
): PetEvent {
  return {
    session_key: "key-" + topic,
    topic,
    session: {
      provider: topic.split(".", 1)[0],
      session_id: topic.split(".").slice(1).join("."),
      agent_path: "/root",
      project: {
        name: "tokn-session",
        project_name: "tokn-agent",
        folder: "/tmp/tokn-agent",
        folder_name: "tokn-agent",
        repository_name: "tokn-session"
      }
    },
    event
  };
}
