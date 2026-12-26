import { describe, expect, it, vi } from "vitest";
import { recentGroups, WorkGroupReads } from "./workGroupReads";

describe("work group requests", () => {
  it("keeps each batch within the host limit and promotes recently opened groups", async () => {
    const queue = new WorkGroupReads();
    const keys = Array.from({ length: 261 }, (_, i) => `activity:${i}`);
    const batches: string[][] = [];
    let retained: string[] = [];
    const read = async (requested: ReadonlySet<string>) => {
      batches.push([...requested]);
      retained = recentGroups(retained, requested);
      expect(retained.length).toBeLessThanOrEqual(128);
      expect(retained.slice(-requested.size)).toEqual([...requested]);
    };
    await Promise.all(keys.map((key) => queue.load("one", key, read)));
    expect(batches.map((batch) => batch.length)).toEqual([128, 128, 5]);
    expect(batches.flat()).toEqual(keys);
    expect(recentGroups(retained, [retained[0], "other"])).toEqual([...retained.slice(2), retained[0], "other"]);
  });

  it("deduplicates groups, isolates sessions and continues after an unsuccessful open", async () => {
    const queue = new WorkGroupReads();
    const read = vi.fn(async () => {});
    const first = queue.load("one", "a", async () => { throw new Error("interrupted"); });
    expect(queue.load("one", "a", read)).toBe(first);
    const failure = expect(first).rejects.toThrow("interrupted");
    await Promise.resolve();
    const next = queue.load("one", "b", read);
    await Promise.all([failure, next, queue.load("two", "c", read)]);
    expect(read).toHaveBeenCalledTimes(2);
  });
});
