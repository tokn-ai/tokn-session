// Matches ViewerService::open_session. Preserve the most recently requested
// interests when a delayed update still names an older group.
const GROUP_LIMIT = 128;

export function recentGroups(previous: readonly string[], requested: readonly string[] | ReadonlySet<string>) {
  const keys = new Set(previous);
  for (const key of requested) {
    keys.delete(key);
    keys.add(key);
  }
  return [...keys].slice(-GROUP_LIMIT);
}

interface Batch {
  keys: Set<string>;
  sent: boolean;
  done: Promise<void>;
}

// All work groups of a session share its Steps subscription. A concurrent
// open supersedes its predecessor. Collect requests from the same React commit
// and serialize subsequent opens so each can resume the acknowledged revision.
export class WorkGroupReads {
  private tails = new Map<string, Batch>();

  load(subscription_id: string, key: string, read: (keys: ReadonlySet<string>) => Promise<void>) {
    const tail = this.tails.get(subscription_id);
    if (tail && !tail.sent && (tail.keys.size < GROUP_LIMIT || tail.keys.has(key))) {
      tail.keys.add(key);
      return tail.done;
    }
    const pending = tail?.done ?? Promise.resolve();
    const batch: Batch = { keys: new Set([key]), sent: false, done: pending };
    const start = () => {
      batch.sent = true;
      return read(batch.keys);
    };
    // A failed read belongs to its callers. Queued groups can still recover.
    batch.done = pending.then(start, start).finally(() => {
      if (this.tails.get(subscription_id) === batch) this.tails.delete(subscription_id);
    });
    this.tails.set(subscription_id, batch);
    return batch.done;
  }
}
