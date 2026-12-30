export type JsonObject = Record<string, unknown>;

export interface PetSession {
  provider?: string;
  session_id: string;
  parent_session_id?: string | null;
  agent_path?: string | null;
  agent_nickname?: string | null;
  agent_role?: string | null;
  title?: string | null;
  cwd?: string | null;
  started_at?: string | null;
  project?: {
    name?: string | null;
    project_name?: string | null;
    folder?: string | null;
    folder_name?: string | null;
    repository_name?: string | null;
  } | null;
}

export interface AgentEvent extends JsonObject {
  type: string;
  provider?: string;
  session_id?: string | null;
  timestamp?: string | null;
}

/** Only session_key addresses a daemon session. The human-readable topic
 * is a label used for the terminal's provider-local parent/child graph. */
export interface PetEvent {
  session_key: string;
  topic: string;
  session: PetSession;
  event: AgentEvent;
}

export interface InputReceipt {
  request_id: string;
  status: "accepted" | "not_sent" | "pending" | "unknown";
  message: string;
}

export type SendInput = (key: string, text: string) => Promise<InputReceipt>;

export type Frame =
  | { type: "ready" }
  | { type: "disconnected" }
  | ({ type: "receipt" } & InputReceipt)
  | ({ type: "activity" } & PetEvent);

export function parseFrame(value: unknown): Frame {
  const frame = asObject(value);
  if (frame?.type === "ready" || frame?.type === "disconnected") return { type: frame.type };
  if (frame?.type === "receipt" && asString(frame.request_id)
    && typeof frame.status === "string"
    && ["accepted", "not_sent", "pending", "unknown"].includes(frame.status)
    && typeof frame.message === "string") {
    return frame as Frame;
  }
  const session = asObject(frame?.session);
  const session_key = asString(frame?.session_key);
  const provider = asString(session?.provider);
  const id = asString(session?.session_id);
  const event = asObject(frame?.event);
  const project = asObject(session?.project);
  if (frame?.type !== "activity" || !session_key || !session || !provider || !id
    || !event || !asString(event.type)
    || (session.parent_session_id !== null && !asString(session.parent_session_id))
    || !hasOptionalStrings(session, ["agent_path", "agent_nickname", "agent_role", "title", "cwd", "started_at"])
    || (session.project != null && (!project || !hasOptionalStrings(project, [
      "name", "project_name", "folder", "folder_name", "repository_name"
    ])))
    || !hasOptionalStrings(event, ["timestamp"])
    || (event.provider != null && event.provider !== provider)
    || (event.session_id != null && event.session_id !== id)) {
    throw new Error("Invalid pet client frame");
  }
  return {
    type: "activity", session_key, topic: provider + "." + id,
    session: session as unknown as PetSession, event: event as AgentEvent
  };
}

function hasOptionalStrings(value: JsonObject, keys: string[]): boolean {
  return keys.every((key) => value[key] == null || typeof value[key] === "string");
}

export function asObject(value: unknown): JsonObject | null {
  return typeof value === "object" && value !== null && !Array.isArray(value)
    ? value as JsonObject
    : null;
}

export function asString(value: unknown): string | undefined {
  return typeof value === "string" && value.length > 0 ? value : undefined;
}

export function asNumber(value: unknown): number | undefined {
  return typeof value === "number" && Number.isFinite(value) ? value : undefined;
}
