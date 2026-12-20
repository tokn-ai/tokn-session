import type { EventSummary, EventPageResponse, OpenSessionRequest, LoadTrajectoryEventPageRequest, TrajectoryEventPageResponse } from "./types";

/** An opaque history cursor selects a neighboring page in either direction. */
export type WindowRequest = Pick<OpenSessionRequest, "session_key" | "history_cursor">;

/** A refresh reuses the reader's current scope, without moving the window. */
export function refreshEventWindow(
  session_key: string,
  load: (request: WindowRequest) => Promise<EventPageResponse>,
): Promise<EventPageResponse> {
  return load({ session_key });
}

/** Legacy transport pages are assembled atomically. A page boundary is never a
 * display boundary: commentary and complete inner groups must arrive together.
 */
export async function loadCompleteTrajectory(
  request: LoadTrajectoryEventPageRequest,
  load: (request: LoadTrajectoryEventPageRequest) => Promise<TrajectoryEventPageResponse>,
  current: () => boolean,
): Promise<TrajectoryEventPageResponse> {
  const initial = await load(request);
  const expected_total = initial.total_events;
  const before: EventSummary[][] = [];
  const after: EventSummary[][] = [];
  const cursors = new Set<string>();
  for (const direction of ["backward", "forward"] as const) {
    let cursor = direction === "backward" ? initial.previous_cursor : initial.next_cursor;
    while (current() && cursor) {
      if (cursors.has(cursor)) throw new Error("Work group load returned a repeated cursor");
      cursors.add(cursor);
      const more = await load({ ...request, cursor, direction });
      if (more.total_events !== expected_total) throw new Error("Work group changed while loading; try again");
      (direction === "backward" ? before : after).push(more.events);
      cursor = direction === "backward" ? more.previous_cursor : more.next_cursor;
    }
  }
  if (!current()) throw new Error("Work group load was superseded");
  // Flatten once, rather than repeatedly copying all previously loaded rows.
  const events = [...before.reverse().flat(), ...initial.events, ...after.flat()];
  const keys = new Set(events.map((event) => event.event_key));
  if (keys.size !== events.length || events.length !== expected_total) {
    throw new Error("Work group changed while loading; try again");
  }
  return { events, total_events: events.length, previous_cursor: null, next_cursor: null };
}
