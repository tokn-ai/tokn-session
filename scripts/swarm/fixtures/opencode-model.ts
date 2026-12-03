import assert from "node:assert/strict";

const model = "swarm-fixture";
const first = "SWARM_PROVIDER_FIRST_PROMPT";
const follow_up = "SWARM_PROVIDER_PRIVATE_FOLLOW_UP";
const cancel_turn = "SWARM_PROVIDER_CANCEL";
const initial_reply = "SWARM_PROVIDER_PRIVATE_FIRST_REPLY";
const follow_up_reply = "SWARM_PROVIDER_PRIVATE_FOLLOW_UP_REPLY";
const cancelled_reply = "SWARM_PROVIDER_UNEXPECTED_CANCELLED_REPLY";
const question = "OPENCODE_PRIVATE_QUESTION_MARKER";
const selected = "OPENCODE_PRIVATE_SELECTED_OPTION";
const call_id = "call_swarm_fixture_question";
const audit = { user_turns: 0, native_questions: 0, answered_questions: 0, follow_ups: 0, cancel_turns: 0, cancel_disconnected: 0 };
const held = new Map<number, () => void>();
const encoder = new TextEncoder();

type ModelMessage = { role: string; content?: unknown; tool_call_id?: string };
type CompletionRequest = {
  messages?: ModelMessage[];
  tools?: { function?: { name?: string }; name?: string }[];
  stream?: boolean;
};

function messageText(message?: ModelMessage): string {
  return typeof message?.content === "string" ? message.content : JSON.stringify(message?.content ?? "");
}

function data(record: object): string {
  return `data: ${JSON.stringify(record)}\n\n`;
}

Bun.serve({
  hostname: "127.0.0.1",
  port: 7670,
  idleTimeout: 45,

  async fetch(request) {
    const { pathname } = new URL(request.url);
    if (request.method === "GET" && pathname === "/audit") return Response.json(audit);
    const release = /^\/release\/(\d+)$/.exec(pathname);
    if (request.method === "POST" && release) {
      const finish = held.get(Number(release[1]));
      if (!finish) return Response.json({ error: "No held OpenCode turn at that index" }, { status: 409 });
      finish();
      return Response.json({ released: true });
    }
    if (request.method === "GET" && pathname === "/v1/models") {
      return Response.json({ object: "list", data: [{ id: model, object: "model", owned_by: "fixture" }] });
    }
    if (request.method !== "POST" || pathname !== "/v1/chat/completions") {
      return Response.json({ error: "Unknown OpenCode fixture route" }, { status: 404 });
    }

    const body = await request.json() as CompletionRequest;
    const messages = body.messages ?? [];
    const latest = messages.findLastIndex((message) => message.role === "user" && !messageText(message).startsWith("<system-reminder>"));
    const input = messageText(messages[latest]);
    let content = "Auxiliary fixture response.";
    let output: { content: string } | { tool_calls: { id: string; index: number; type: string; function: { name: string; arguments: string } }[] };
    let finish_reason = "stop";
    let held_index: number | null = null;
    let stopping = false;

    if (body.stream && input.includes(first)) {
      const result = messages.slice(latest + 1).find((message) => message.role === "tool" && message.tool_call_id === call_id);
      if (result) {
        assert(messageText(result).includes(selected), "OpenCode returned a different native question answer");
        audit.answered_questions++;
        content = initial_reply;
      } else {
        const tools = body.tools?.map((tool) => tool.function?.name ?? tool.name);
        assert(tools?.includes("question"), "OpenCode did not expose its native question tool");
        audit.user_turns++;
        audit.native_questions++;
        finish_reason = "tool_calls";
      }
    } else if (body.stream && input.includes(follow_up)) {
      assert(messages.some((message) => message.role === "assistant" && messageText(message).includes(initial_reply)),
        "OpenCode did not deliver the follow-up to the original conversation");
      held_index = audit.user_turns++;
      audit.follow_ups++;
      content = follow_up_reply;
    } else if (body.stream && input.includes(cancel_turn)) {
      held_index = audit.user_turns++;
      audit.cancel_turns++;
      content = cancelled_reply;
      stopping = true;
    }

    const base = { id: `swarm-fixture-${crypto.randomUUID()}`, model, created: 1 };
    const usage = { prompt_tokens: 18, completion_tokens: 6, total_tokens: 24 };
    if (!body.stream) {
      return Response.json({ ...base, object: "chat.completion", usage,
        choices: [{ index: 0, message: { role: "assistant", content }, finish_reason }] });
    }
    const chunk = (delta: object, finish_reason: string | null = null) =>
      ({ ...base, object: "chat.completion.chunk", choices: [{ index: 0, delta, finish_reason }] });
    if (finish_reason === "tool_calls") {
      output = { tool_calls: [{ id: call_id, index: 0, type: "function", function: {
        name: "question",
        arguments: JSON.stringify({ questions: [{ question, header: "Fixture choice", multiple: false,
          options: [{ label: selected, description: "Select this synthetic marker" },
            { label: "Alternative", description: "An unused fixture marker" }] }] }),
      } }] };
    } else {
      output = { content };
    }
    const opening = data(chunk({ role: "assistant" }));
    const ending = data(chunk(output)) + data(chunk({}, finish_reason))
      + data({ ...base, object: "chat.completion.chunk", choices: [], usage }) + "data: [DONE]\n\n";
    const headers = { "content-type": "text/event-stream", "cache-control": "no-cache" };
    if (held_index === null) return new Response(opening + ending, { headers });
    const index = held_index;
    function on_cancel() {
      if (held.delete(index) && stopping) audit.cancel_disconnected++;
      request.signal.removeEventListener("abort", on_cancel);
    }
    return new Response(new ReadableStream<Uint8Array>({
      start(controller) {
        held.set(index, () => {
          if (!held.delete(index)) return;
          request.signal.removeEventListener("abort", on_cancel);
          controller.enqueue(encoder.encode(ending));
          controller.close();
        });
        request.signal.addEventListener("abort", on_cancel, { once: true });
        controller.enqueue(encoder.encode(opening));
      },
      cancel: on_cancel,
    }), { headers });
  },
});
