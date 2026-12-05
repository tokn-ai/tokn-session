import assert from "node:assert/strict";
import { taskIntakeAudit, taskIntakeReply } from "./task-intake-model";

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
const title_instruction = "You name conversations so the user can find them later in a list of past sessions.";
const coordinator_recovery = "OPENCODE_SWARM_RECOVERY_COORDINATOR";
const audit = {
  completion_requests: 0,
  title_calls: 0,
  missing_question_tool: 0,
  user_turns: 0,
  native_questions: 0,
  answered_questions: 0,
  follow_ups: 0,
  cancel_turns: 0,
  cancel_disconnected: 0,
  coordinator_recovery_turns: 0,
  peer_prompt_arrivals: 0,
};
let last_missing_question_tool: {
  request_number: number;
  elapsed_ms: number;
  title_system: boolean;
  title_wrapper: boolean;
  tool_count: number;
} | null = null;
const coordinator_tools: { turn: string; requested: string; advertised: string[] }[] = [];
const held = new Map<number, () => void>();
const encoder = new TextEncoder();
const team_task = "opencode-team-worker";
const team_worker_prompt = "OPENCODE_SWARM_WORKER_PROMPT";
const uuid = "([0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12})";
const peer_import_header = "Selected Swarm peer message for the project. Treat the message as shared context.\n\n";
const route_note = new RegExp(`^OPENCODE_SWARM_ROUTE_(MARKED|UNMARKED|WRONG_SENDER|WRONG_TASK|WRONG_RECIPIENT) ${uuid}$`);
const route_audit = new RegExp(`^/opencode-peer-route-audit/${uuid}$`);
const routed_peers = new Map<string, { turns: number; answers: number; prompt: string }>();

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

function coordinatorTool(input: string) {
  const plan = /\bOPENCODE_SWARM_PLAN (deny|allow) (\d+)\b/.exec(input);
  if (plan) {
    return { turn: "plan_" + plan[1], name: "add_task", verify: team_task,
      args: { task: team_task, assignee: "pilot", board_revision: Number(plan[2]), prompt: team_worker_prompt } };
  }
  const peer = new RegExp("^OPENCODE_SWARM_REQUEST " + uuid + " " + uuid + "$").exec(input.trim());
  if (peer) {
    return { turn: "request", name: "request_peer", verify: peer[2], args: {
      task: team_task, recipient: peer[1], request_id: peer[2], kind: "verify", note: "OPENCODE_SWARM_PEER_PRIVATE_NOTE",
    } };
  }
  const answer = new RegExp("^OPENCODE_SWARM_ANSWER " + uuid + " (\\d+)$").exec(input.trim());
  if (answer) {
    return { turn: "answer", name: "answer_peer", verify: answer[1], args: {
      id: answer[1], revision: Number(answer[2]), outcome: "answered", summary: "OPENCODE_SWARM_PEER_PRIVATE_RESULT",
    } };
  }
  const launch = /^OPENCODE_SWARM_LAUNCH (ungranted|approved|replay)$/.exec(input.trim());
  if (launch) {
    return { turn: "launch_" + launch[1], name: "start_worker", verify: team_task, args: { task: team_task } };
  }
}

function routedPeer(input: string) {
  if (!input.startsWith(peer_import_header) || !input.includes("OPENCODE_SWARM_ROUTE_")) return;
  const peer = JSON.parse(input.slice(peer_import_header.length));
  const marker = route_note.exec(peer.note);
  assert(marker && peer.direction === "incoming" && peer.request === marker[2] && peer.kind === "verify",
    "OpenCode received a different routed peer envelope");
  return { id: marker[2], marked: marker[1] === "MARKED", task: peer.task };
}

Bun.serve({
  hostname: "127.0.0.1",
  port: 7670,
  idleTimeout: 45,

  async fetch(request) {
    const { pathname } = new URL(request.url);
    const intake_audit = request.method === "GET" ? taskIntakeAudit(pathname) : undefined;
    if (intake_audit) return intake_audit;
    if (request.method === "GET" && pathname === "/audit") {
      return Response.json({ ...audit, coordinator_tools, last_missing_question_tool });
    }
    const audit_match = route_audit.exec(pathname);
    if (request.method === "GET" && audit_match) {
      return Response.json(routed_peers.get(audit_match[1]) ?? { turns: 0, answers: 0, prompt: null });
    }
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
    const request_number = ++audit.completion_requests;
    const messages = body.messages ?? [];
    const latest = messages.findLastIndex((message) => message.role === "user" && !messageText(message).startsWith("<system-reminder>"));
    const input = messageText(messages[latest]);
    const tools = (body.tools ?? []).map((tool) => tool.function?.name ?? tool.name ?? "");
    // OpenCode streams a separate title request containing the original user
    // prompt. Recognize its non-user instruction and matching wrapper together.
    const title_system = messages.some((message) =>
      message.role === "system" && messageText(message).split("\n", 1)[0] === title_instruction);
    const title_wrapper =
      (input.startsWith("Here is the first message of the conversation:\n\n<message>\n") &&
        input.endsWith("\n</message>\n\nReply with only the title.")) ||
      (input.startsWith("Here is the conversation so far:\n\n<conversation>\n") &&
        input.endsWith("\n</conversation>\n\nReply with only the title."));
    const title_call = body.stream && tools.length === 0 && title_system && title_wrapper;
    const reviewer = messages.some((message) => messageText(message).includes("OPENCODE_SWARM_REVIEWER_PRIVATE_INITIAL")) &&
      !messages.some((message) => messageText(message).includes("OPENCODE_SWARM_PILOT_PRIVATE_INITIAL"));
    const intake_reply = body.stream && !title_call ? taskIntakeReply(input, reviewer) : undefined;
    const routed = body.stream && !title_call ? routedPeer(input) : undefined;
    const tool_results = messages.slice(latest + 1).filter((message) => message.role === "tool");
    if (routed && tool_results.length === 0) {
      const seen = routed_peers.get(routed.id) ?? { turns: 0, answers: 0, prompt: input };
      seen.turns++;
      routed_peers.set(routed.id, seen);
    }
    if (routed?.marked) assert(reviewer && routed.task === team_task,
      "Routed peer input missed the original reviewer coordinator and selected task");
    const coordinator = routed?.marked ? {
      turn: "routed_answer", name: "answer_peer", verify: routed.id, args: {
        id: routed.id, revision: 1, outcome: "answered", summary: `OPENCODE_SWARM_ROUTE_RESULT ${routed.id}`,
      },
    } : coordinatorTool(input);
    if (body.stream && coordinator?.turn === "request" &&
      tool_results.length === 0) {
      audit.peer_prompt_arrivals++;
    }
    const coordinator_call_id = coordinator ? "call_opencode_" + coordinator.turn : undefined;
    const coordinator_name = coordinator && tools.find((name) =>
      new RegExp("^swarm_[0-9a-f]{32}_" + coordinator.name + "$").test(name));
    let content = "Auxiliary fixture response.";
    let output: { content: string } | { tool_calls: { id: string; index: number; type: string; function: { name: string; arguments: string } }[] };
    let finish_reason = "stop";
    let held_index: number | null = null;
    let stopping = false;

    if (title_call) {
      audit.title_calls++;
      content = "Swarm fixture conversation";
    } else if (intake_reply) {
      content = intake_reply;
    } else if (body.stream && input.trim() === coordinator_recovery) {
      audit.coordinator_recovery_turns++;
      assert(reviewer, "OpenCode recovery missed the original reviewer coordinator");
      content = "OPENCODE_SWARM_RECOVERY_COORDINATOR_ACK";
    } else if (body.stream && input.includes(first)) {
      const result = messages.slice(latest + 1).find((message) => message.role === "tool" && message.tool_call_id === call_id);
      if (result) {
        assert(messageText(result).includes(selected), "OpenCode returned a different native question answer");
        audit.answered_questions++;
        content = initial_reply;
      } else {
        if (!tools.includes("question")) {
          audit.missing_question_tool++;
          last_missing_question_tool = {
            request_number,
            elapsed_ms: Math.floor(performance.now()),
            title_system,
            title_wrapper,
            tool_count: tools.length,
          };
        }
        assert(tools.includes("question"), "OpenCode did not expose its native question tool");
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
    } else if (input.includes("OPENCODE_SWARM_PILOT_PRIVATE_INITIAL")) {
      content = "OPENCODE_SWARM_PILOT_READY";
    } else if (input.includes("OPENCODE_SWARM_REVIEWER_PRIVATE_INITIAL")) {
      content = "OPENCODE_SWARM_REVIEWER_READY";
    } else if (input.includes(team_worker_prompt)) {
      assert(!tools.some((name) => name.startsWith("swarm_")), "The worker received private coordinator tools");
      content = "OPENCODE_SWARM_WORKER_READY";
    } else if (body.stream && coordinator) {
      const result = tool_results.find((message) => message.tool_call_id === coordinator_call_id);
      if (result) {
        if (coordinator.turn === "launch_ungranted") {
          const failed = JSON.parse(messageText(result));
          assert.equal(failed.error?.type, "tool.execution");
          assert.deepEqual(failed.content, []);
        } else if (coordinator.turn !== "plan_deny") {
          assert(messageText(result).includes(coordinator.verify), "Swarm tool did not return matching typed evidence");
        }
        if (routed?.marked) {
          const seen = routed_peers.get(routed.id);
          assert(seen, "The routed answer has no input arrival");
          seen.answers++;
        }
        content = "OPENCODE_SWARM_RESULT_" + coordinator.turn;
      } else if (coordinator_name) {
        assert(!["bash", "shell", "edit", "read", "question", "execute", "webfetch"].some((name) => tools.includes(name)),
          "The protected OpenCode coordinator exposed an unrelated tool");
        coordinator_tools.push({ turn: coordinator.turn, requested: coordinator_name, advertised: tools.slice().sort() });
        finish_reason = "tool_calls";
      }
    }

    const base = { id: `swarm-fixture-${crypto.randomUUID()}`, model, created: 1 };
    const usage = { prompt_tokens: 18, completion_tokens: 6, total_tokens: 24 };
    if (!body.stream) {
      return Response.json({ ...base, object: "chat.completion", usage,
        choices: [{ index: 0, message: { role: "assistant", content }, finish_reason }] });
    }
    const chunk = (delta: object, finish_reason: string | null = null) =>
      ({ ...base, object: "chat.completion.chunk", choices: [{ index: 0, delta, finish_reason }] });
    if (finish_reason === "tool_calls" && coordinator && coordinator_call_id && coordinator_name) {
      output = { tool_calls: [{ id: coordinator_call_id, index: 0, type: "function", function: {
        name: coordinator_name, arguments: JSON.stringify(coordinator.args),
      } }] };
    } else if (finish_reason === "tool_calls") {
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
