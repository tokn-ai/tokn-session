const model = "swarm-pi-fixture";
const sequence = [
  { prompt: "SWARM_PROVIDER_FIRST_PROMPT", reply: "SWARM_PROVIDER_PRIVATE_FIRST_REPLY" },
  { prompt: "SWARM_PROVIDER_PRIVATE_FOLLOW_UP", reply: "SWARM_PROVIDER_PRIVATE_FOLLOW_UP_REPLY" },
  { prompt: "SWARM_PI_ASK_DIALOG", reply: "SWARM_PI_PRIVATE_DIALOG_REPLY", answer: "SWARM_PI_PRIVATE_DIALOG_ANSWER" },
  { prompt: "SWARM_PROVIDER_CANCEL", reply: "SWARM_PROVIDER_UNEXPECTED_CANCELLED_REPLY" },
];

type Turn = { marker: string; answered: boolean; release: () => void; cancelled: boolean };
type ChatInput = { messages?: { role: string; content?: unknown }[] };
const turns: Turn[] = [];
const encoder = new TextEncoder();

Bun.serve({
  hostname: "127.0.0.1",
  port: 7673,
  idleTimeout: 120,
  async fetch(request) {
    const { pathname } = new URL(request.url);
    if (request.method === "GET" && pathname === "/turns") {
      return Response.json(turns.map(({ marker, answered, cancelled }) => ({ marker, answered, cancelled })));
    }
    const release_index = /^\/release\/(0|[1-9][0-9]*)$/.exec(pathname)?.[1];
    if (request.method === "POST" && release_index !== undefined) {
      const turn = turns[Number(release_index)];
      if (!turn) return new Response("No matching held Pi turn", { status: 404 });
      turn.release();
      return new Response("Released");
    }
    if (request.method !== "POST" || pathname !== "/v1/chat/completions") {
      return new Response("Unexpected Pi fixture route", { status: 404 });
    }

    const input = await request.json() as ChatInput;
    const last_user = Array.isArray(input.messages) ? input.messages.findLast(({ role }) => role === "user") : undefined;
    const text = JSON.stringify(last_user?.content ?? "");
    const expected = sequence[turns.length];
    const answered = Boolean(expected?.answer && text.includes(expected.answer));
    if (!expected || !text.includes(expected.prompt) || (expected.answer && !answered)) {
      return new Response("Unexpected Pi fixture input", { status: 400 });
    }

    const gate = Promise.withResolvers<void>();
    const turn: Turn = { marker: expected.prompt, answered, release: gate.resolve, cancelled: false };
    turns.push(turn);
    const base = { id: "pi-fixture-turn-" + turns.length, object: "chat.completion.chunk", created: 0, model };
    const chunk = (delta: object, finish_reason: string | null = null) =>
      ({ ...base, choices: [{ index: 0, delta, finish_reason }] });
    return new Response(new ReadableStream<Uint8Array>({
      async start(controller) {
        const send = (value: object) => controller.enqueue(encoder.encode("data: " + JSON.stringify(value) + "\n\n"));
        send(chunk({ role: "assistant" }));
        await gate.promise;
        if (turn.cancelled) return;
        send(chunk({ content: expected.reply }));
        send(chunk({}, "stop"));
        send({ ...base, choices: [], usage: { prompt_tokens: 25, completion_tokens: 5, total_tokens: 30 } });
        controller.enqueue(encoder.encode("data: [DONE]\n\n"));
        controller.close();
      },
      cancel() {
        turn.cancelled = true;
        gate.resolve();
      },
    }), { headers: { "content-type": "text/event-stream", "cache-control": "no-cache" } });
  },
});
