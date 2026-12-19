import { useCallback, useEffect, useRef } from "react";

/** A connected transport usually registers its listener in this turn. Let
 * that listener take the first snapshot. If registration stalls, start the
 * read independently and still catch up when the listener becomes ready. */
export function useSubscriptionRead(read: () => Promise<void>, refresh_key: number,
  wait_for_listener = true, is_running?: boolean) {
  const pending = useRef<number | null>(null);
  const readNow = useCallback(() => {
    if (pending.current !== null) window.clearTimeout(pending.current);
    pending.current = null;
    return read();
  }, [read]);

  useEffect(() => {
    if (!wait_for_listener) {
      void readNow();
      return;
    }
    pending.current = window.setTimeout(readNow, 0);
    return () => {
      if (pending.current !== null) window.clearTimeout(pending.current);
      pending.current = null;
    };
  }, [readNow, wait_for_listener, refresh_key, is_running]);

  return readNow;
}
