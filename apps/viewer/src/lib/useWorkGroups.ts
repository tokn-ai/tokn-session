import { useCallback, useLayoutEffect, useMemo, useRef, useState } from "react";
import { groupMembers, type SessionReplica } from "./sessionReplica";
import type { WorkGroup } from "./types";

interface PendingGroup {
  error: string | null;
}

/** Keep only request status outside the replica. Visible rows always come
 * from one committed subscription, including nested activity groups. */
export function useWorkGroups(
  replica: SessionReplica | null,
  expanded: string | null,
  load: (session_key: string, group_key: string) => Promise<void>,
) {
  const requests = useRef(new Map<string, PendingGroup>());
  const [statuses, setStatuses] = useState<ReadonlyMap<string, PendingGroup>>(() => new Map());
  const clear = useCallback(() => {
    requests.current.clear();
    setStatuses(previous => previous.size ? new Map() : previous);
  }, []);

  useLayoutEffect(() => {
    clear();
    const active = requests.current;
    return () => active.clear();
  }, [clear, replica?.subscription_id, replica?.generation]);

  const groups = useMemo(() => {
    const result = new Map<string, WorkGroup>();
    if (!replica || !expanded) return result;
    const add = (key: string) => {
      const item = replica.items.get(key)?.summary;
      const members = groupMembers(replica, key);
      if (!members) {
        const pending = statuses.get(key);
        if (pending) result.set(key, {
          members: [], has_loaded: false, is_loading: pending.error === null, error: pending.error,
        });
        return;
      }
      result.set(key, { members, has_loaded: true, is_loading: false, error: null });
      if (item?.type === "trajectory") {
        for (const child of members) if (child.type === "activity_group") add(child.event_key);
      }
    };
    add(expanded);
    return result;
  }, [expanded, replica, statuses]);

  const request = useCallback((key: string, retry = false) => {
    if (!replica || !replica.items.has(key) || groupMembers(replica, key)) return;
    const active = requests.current;
    const previous = active.get(key);
    if (previous && (previous.error === null || !retry)) return;
    const pending: PendingGroup = { error: null };
    active.set(key, pending);
    setStatuses(new Map(active));
    void load(replica.session_key, key).then(() => {
      if (active.get(key) !== pending) return;
      active.delete(key);
      setStatuses(new Map(active));
    }, (error: unknown) => {
      if (active.get(key) !== pending) return;
      active.set(key, { error: error instanceof Error ? error.message : String(error) });
      setStatuses(new Map(active));
    });
  }, [load, replica]);
  return { groups, request, clear };
}
