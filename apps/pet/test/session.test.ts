import { describe, expect, test } from "bun:test";
import { join } from "node:path";
import { PetClient, readFrames } from "@tokn/pet-client";
import { parseFrame, type InputReceipt } from "@tokn/pet-client/protocol";

function fixture(): PetClient {
  return new PetClient({
    client_bin: process.execPath, session_bin: join(import.meta.dir, "fixtures/client.ts")
  });
}

async function decode(...chunks: Uint8Array[]) {
  const stream = new ReadableStream<Uint8Array>({
    start(controller) {
      for (const chunk of chunks) controller.enqueue(chunk);
      controller.close();
    }
  });
  const frames = [];
  for await (const frame of readFrames(stream)) frames.push(frame);
  return frames;
}

describe("SDK client", () => {
  test("decodes split UTF-8 and rejects incomplete, oversized or misaddressed activity", async () => {
    const frame = {
      type: "activity" as const, session_key: "key",
      session: { provider: "pi", session_id: "one", parent_session_id: null },
      event: { type: "message", text: "家" }
    };
    const bytes = new TextEncoder().encode(JSON.stringify(frame) + "\n");
    const split = bytes.indexOf(0xe5) + 1;
    expect(await decode(bytes.slice(0, split), bytes.slice(split))).toEqual([{ ...frame, topic: "pi.one" }]);
    await expect(decode(bytes.slice(0, -1))).rejects.toThrow("Incomplete");
    await expect(decode(new Uint8Array([0xff]))).rejects.toThrow();
    await expect(decode(new Uint8Array(4 * 1024 * 1024 + 1))).rejects.toThrow("Oversized");
    for (const invalid of [
      { session_key: "" },
      { event: { ...frame.event, session_id: "different" } },
      { event: { ...frame.event, provider: "other" } },
      { session: { ...frame.session, project: { repository_name: 42 } } }
    ]) expect(() => parseFrame({ ...frame, ...invalid })).toThrow("Invalid");
  });

  test("an independent receipt unblocks a busy handler before its acknowledgement", async () => {
    const client = fixture();
    const shutdown = new AbortController();
    const statuses: boolean[] = [];
    let receipt: InputReceipt | undefined;
    await client.follow(async (event) => {
      expect(event.topic).toBe("codex.one");
      expect(event.session_key).toBe("opaque:/one");
      const sent = client.submit(event.session_key, "hello\nworld");
      await expect(client.submit(event.session_key, "too soon")).rejects.toThrow("pending");
      receipt = await sent;
    }, {
      interactive: true, signal: shutdown.signal,
      on_status(connected) {
        statuses.push(connected);
        if (!connected) shutdown.abort();
      }
    });
    expect(statuses).toEqual([true, false]);
    expect(receipt).toMatchObject({ status: "accepted", message: "hello\nworld" });
    await expect(client.submit("opaque:/one", "later")).rejects.toThrow("unavailable");
  });

  test("a passive worker cannot send", async () => {
    const client = fixture();
    const shutdown = new AbortController();
    let activities = 0;
    await client.follow(async (event) => {
      activities++;
      await expect(client.submit(event.session_key, "hello")).rejects.toThrow("unavailable");
    }, { signal: shutdown.signal, on_status(connected) { if (!connected) shutdown.abort(); } });
    expect(activities).toBe(1);
  });

  test("a lost helper never leaves a send pending or claims success", async () => {
    const client = fixture();
    let receipt: InputReceipt | undefined;
    await expect(client.follow(async (event) => {
      receipt = await client.submit(event.session_key, "crash");
    }, { signal: new AbortController().signal, interactive: true, diagnostics: "ignore" }))
      .rejects.toThrow("test connection lost");
    expect(receipt?.status).toBe("unknown");
  });
});
