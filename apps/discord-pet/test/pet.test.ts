import { afterEach, describe, expect, test } from "bun:test";
import { mkdtemp, readFile, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";

import type { DiscordMessage } from "../src/discord";
import { DiscordPet, splitMessage } from "../src/pet";
import { petEvent } from "./fixtures";

const fixtures: string[] = [];

afterEach(async () => {
  await Promise.all(fixtures.splice(0).map((path) => rm(path, {
    recursive: true,
    force: true
  })));
});

describe("DiscordPet", () => {
  test("keeps threads separate for matching native IDs in different sources across restart", async () => {
    const fixture = await temporaryDirectory();
    const api = new FakeDiscord();
    const path = join(fixture, "state.json");
    const pet = await DiscordPet.create(api, "channel", path);
    const message = { role: "user", phase: "finished", text: "hello" };
    await pet.process(petEvent(message, { session_key: "one" }));
    await pet.process(petEvent(message, { session_key: "two" }));
    const restarted = await DiscordPet.create(api, "channel", path);
    await restarted.process(petEvent(message, { session_key: "two" }));
    await restarted.process(petEvent(message, { session_key: "one" }));
    expect(api.threads).toHaveLength(2);
    expect(api.messages.map((m) => m.channel_id)).toEqual(["channel", "channel", "thread-1", "thread-0"]);
  });

  test("does not publish metadata or extension messages, including hidden user-shaped messages", async () => {
    const fixture = await temporaryDirectory();
    const api = new FakeDiscord();
    const pet = await DiscordPet.create(api, "channel", join(fixture, "state.json"));
    for (const event of [
      { type: "metadata", native_type: "compacted", summary: "summary" },
      { type: "usage", kind: "session_snapshot" },
      { role: "system", text: "extension text", provenance: { display: true } },
      { role: "user", text: "hidden extension", provenance: { display: false } },
      { role: "assistant", delivery: "final", text: "hidden final", provenance: { display: false } }
    ]) {
      await pet.process(petEvent({ phase: "finished", ...event }));
    }
    expect(api.messages).toHaveLength(0);
    expect(api.threads).toHaveLength(0);
  });

  test("publishes only root user and final messages", async () => {
    const fixture = await temporaryDirectory();
    const api = new FakeDiscord();
    const pet = await DiscordPet.create(
      api,
      "channel",
      join(fixture, "state.json")
    );

    await pet.process(petEvent({
      role: "user",
      phase: "finished",
      text: "hello @everyone"
    }));
    await pet.process(petEvent({
      role: "assistant",
      delivery: "commentary",
      phase: "finished",
      text: "working"
    }));
    await pet.process(petEvent({
      role: "assistant",
      delivery: "final",
      phase: "finished",
      text: "done"
    }));
    await pet.process(petEvent({
      role: "assistant",
      delivery: "final",
      phase: "finished",
      text: "child"
    }, {
      session: {
        session_id: "child",
        parent_session_id: "session-12345678"
      }
    }));

    expect(api.threads).toEqual([{
      channel_id: "channel",
      message_id: "message-0",
      name: "tokn-agent · codex/session-"
    }]);
    expect(api.messages.map(({ channel_id }) => channel_id)).toEqual([
      "channel",
      "thread-0"
    ]);
    expect(api.messages[0]?.message.allowed_mentions).toEqual({ parse: [] });
    expect(api.messages[0]?.message.embeds[0]?.description).toBe("hello @everyone");
    expect(api.messages[1]?.message.embeds[0]?.title).toBe("Final");
  });

  test("persists and restores thread mappings", async () => {
    const fixture = await temporaryDirectory();
    const path = join(fixture, "state.json");
    const firstApi = new FakeDiscord();
    const first = await DiscordPet.create(firstApi, "channel", path);
    const user = petEvent({
      role: "user",
      phase: "finished",
      text: "first"
    });
    await first.process(user);

    const secondApi = new FakeDiscord();
    const second = await DiscordPet.create(
      secondApi,
      "channel",
      path
    );
    await second.process(petEvent({
      role: "assistant",
      delivery: "final",
      phase: "finished",
      text: "second"
    }));

    expect(secondApi.threads).toHaveLength(0);
    expect(secondApi.messages[0]?.channel_id).toBe("thread-0");
    expect(JSON.parse(await readFile(path, "utf8"))).toEqual({
      threads: {
        "verified-key": "thread-0"
      }
    });
  });

  test("splits by UTF-16 length without breaking surrogate pairs", () => {
    expect(splitMessage("a😀b", 3)).toEqual(["a😀", "b"]);
  });
});

class FakeDiscord {
  readonly messages: Array<{
    channel_id: string;
    message: DiscordMessage;
  }> = [];
  readonly threads: Array<{
    channel_id: string;
    message_id: string;
    name: string;
  }> = [];

  async createMessage(channelId: string, message: DiscordMessage): Promise<string> {
    const id = `message-${this.messages.length}`;
    this.messages.push({ channel_id: channelId, message });
    return id;
  }

  async createThread(
    channelId: string,
    messageId: string,
    name: string
  ): Promise<string> {
    const id = `thread-${this.threads.length}`;
    this.threads.push({
      channel_id: channelId,
      message_id: messageId,
      name
    });
    return id;
  }
}

async function temporaryDirectory(): Promise<string> {
  const path = await mkdtemp(join(tmpdir(), "tokn-discord-pet-"));
  fixtures.push(path);
  return path;
}
