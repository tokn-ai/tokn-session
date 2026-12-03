import { strict as assert } from "node:assert";

const model = "coordinator-fixture";
const workers = new Set<string>();
let releaseWorkers!: () => void;
const bothWorkers = new Promise<void>((resolve) => { releaseWorkers = resolve; });
let requests = 0;
const review = { write_calls: 0, commit_calls: 0, replies: 0, heads: new Set<string>() };
const feedback = "SWARM_REVIEW_FEEDBACK_EXACTLY_ONCE";
const revised = "SWARM_REVIEW_PRIVATE_FEEDBACK_REPLY";
const artifactCanary = "SWARM_REVIEW_ARTIFACT_EXPECTED_BODY";
const artifactAck = "DOCKER_REVIEW_ARTIFACT_READ";
const decisionCanary = "SWARM_REVIEW_ARTIFACT_DECISION_REASON";
const decisionAck = "DOCKER_REVIEW_ARTIFACT_DECISION_READ";
const uuid = "([0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12})";
const writeId = "composed-review-write";
const commitId = "composed-review-commit";
const checkout = "/fixture/workspaces/export-a";
const commitCommand = `git -C '${checkout}' -c user.name='Swarm Fixture' -c user.email=swarm-fixture@example.invalid -c commit.gpgsign=false -c core.hooksPath=/dev/null commit --only -m 'test: Grok corrects the fixture' -- fixture.txt`;

type ToolDefinition = { name: string; parameters?: { properties?: Record<string, { type?: string }> } };

function nativeCall(name: string, id: string, args: Record<string, string>) {
  return { tool_calls: [{ index: 0, id, type: "function", function: { name, arguments: JSON.stringify(args) } }] };
}

type Step = { name: string; args: Record<string, unknown> };
type ExpectedDecision = { id: string; actor: string };

function decodedToolObject(value: unknown, matches: (candidate: Record<string, any>) => boolean, depth = 0): Record<string, any> | undefined {
  if (depth >= 8) return;
  if (typeof value === "string") {
    const from = value.indexOf("{");
    const to = value.lastIndexOf("}");
    for (const candidate of [value, from >= 0 && to > from ? value.slice(from, to + 1) : ""]) {
      try {
        const found = decodedToolObject(JSON.parse(candidate), matches, depth + 1);
        if (found) return found;
      } catch { /* Grok tool results can wrap the broker's JSON in a text block. */ }
    }
  } else if (value && typeof value === "object") {
    const record = value as Record<string, any>;
    if (matches(record)) return record;
    for (const child of Object.values(record)) {
      const found = decodedToolObject(child, matches, depth + 1);
      if (found) return found;
    }
  }
}

function assertTaskArtifacts(result: unknown, id: string, accepted?: ExpectedDecision) {
  const task = decodedToolObject(result, (value) => value.task?.id === "export-a" && Array.isArray(value.artifacts));
  assert(task && Number.isInteger(task.artifact_count), "read_task did not return export-a artifact metadata");
  assert(task.artifact_count >= task.artifacts.length && task.artifacts.length <= 8);
  const selected = task.artifacts.find((entry: any) => entry.id === id && entry.task === "export-a");
  assert(selected, "read_task did not identify the requested artifact");
  for (const summary of task.artifacts) {
    assert(!Object.hasOwn(summary, "body") && !Object.hasOwn(summary, "decisions") && !Object.hasOwn(summary, "reason"));
    if (summary.latest_decision) assert(!Object.hasOwn(summary.latest_decision, "reason"));
  }
  assert(!JSON.stringify(task).includes(artifactCanary), "read_task unexpectedly included the artifact body");
  assert(!JSON.stringify(task).includes(decisionCanary), "read_task unexpectedly included the decision reason");
  if (accepted) {
    assert.equal(selected.revision, 2);
    assertAcceptedDecision(selected.latest_decision, accepted);
  } else {
    assert.equal(selected.revision, 1);
    assert.equal(selected.latest_decision, undefined);
  }
}

function assertAcceptedDecision(decision: any, accepted: ExpectedDecision) {
  assert(decision, "Artifact is missing its exact accepted decision");
  assert.equal(decision.id, accepted.id);
  assert.equal(decision.actor, accepted.actor);
  assert.equal(decision.outcome, "accepted");
  assert.equal(decision.revision, 2);
}

function assertExactArtifact(result: unknown, id: string, accepted?: ExpectedDecision) {
  const detail = decodedToolObject(result, (value) => value.id === id && value.task === "export-a" && typeof value.body === "string");
  assert(detail, "read_artifact did not return the exact selected export-a artifact");
  const { body, decisions, ...summary } = detail;
  assert(body.includes(artifactCanary), "read_artifact omitted the expected shared content");
  assert(Array.isArray(decisions), "read_artifact omitted its decision history");
  assert(decisions.every((entry: any) => typeof entry.reason === "string" && typeof entry.actor === "string"),
    "The artifact decision history lost its attributed reasons");
  assert(!JSON.stringify({ decisions, ...summary }).includes(artifactCanary), "The body canary appeared outside the exact artifact body");
  assert(!JSON.stringify({ body, ...summary }).includes(decisionCanary), "The decision reason appeared outside decision history");
  if (accepted) {
    assert.equal(summary.revision, 2);
    assertAcceptedDecision(summary.latest_decision, accepted);
    assert(!Object.hasOwn(summary.latest_decision, "reason"));
    assert.equal(decisions.length, 1, "Expected exactly one attributed decision");
    assertAcceptedDecision(decisions[0], accepted);
    assert.equal(decisions[0].reason, decisionCanary);
  } else {
    assert.equal(summary.revision, 1);
    assert.equal(summary.latest_decision, undefined);
    assert.equal(decisions.length, 0, "The initial read happened after a decision was recorded");
  }
}

Bun.serve({
  hostname: "127.0.0.1", port: 7670, idleTimeout: 60,
  async fetch(request) {
    const path = new URL(request.url).pathname;
    if (path === "/counts") return Response.json({ workers: [...workers].sort(), requests,
      review: { ...review, heads: [...review.heads] } });
    if (path.endsWith("/models")) return Response.json({ object: "list", data: [{ id: model, object: "model", owned_by: "local" }] });
    if (path === "/") return Response.json({ ready: true });
    if (!path.endsWith("/chat/completions") || request.method !== "POST") return new Response(null, { status: 404 });

    const payload = await request.json();
    const messages = payload.messages ?? [];
    const all = JSON.stringify(messages);
    const pilot = all.includes("DOCKER_PILOT_LOCAL_INITIAL");
    const reviewer = all.includes("DOCKER_REVIEWER_LOCAL_INITIAL");
    assert(!(pilot && reviewer), "Private coordinator contexts crossed");
    const content = (entry: any) => typeof entry?.content === "string" ? entry.content : JSON.stringify(entry?.content ?? "");
    const lastUser = messages.findLastIndex((entry: any) => entry.role === "user" && !content(entry).trimStart().startsWith("<system-reminder>"));
    const input = content(messages[lastUser]);
    console.log(JSON.stringify({ path, input, pilot, reviewer, stream: payload.stream }));
    const results = messages.slice(lastUser + 1).filter((entry: any) => entry.role === "tool");
    const steps: Step[] = [];
    let output = "Fixture auxiliary response.";

    const plan = /\bDOCKER_TOOL_PLAN (\d+)\b/.exec(input.trim());
    const go = /\bDOCKER_TOOL_DISPATCH ([a-f0-9-]+)\b/.exec(input.trim());
    const answer = /\bDOCKER_TOOL_ANSWER ([a-f0-9-]+) (\d+)\b/.exec(input.trim());
    const decisionRead = new RegExp(`\\bDOCKER_READ_REVIEW_ARTIFACT_DECISION ${uuid} ${uuid} ${uuid}\\b`).exec(input);
    const artifactRead = decisionRead ?? new RegExp(`\\bDOCKER_READ_REVIEW_ARTIFACT ${uuid}\\b`).exec(input);
    const artifactId = artifactRead?.[1];
    const accepted = decisionRead ? { id: decisionRead[2], actor: decisionRead[3] } : undefined;
    if (pilot && plan) {
      steps.push({ name: "project_overview", args: {} });
      steps.push({ name: "add_task", args: {task: "export-a", assignee: "pilot", prompt: "Create synthetic export A.", board_revision: Number(plan[1])} });
      steps.push({ name: "add_task", args: {task: "export-b", assignee: "pilot", prompt: "Create synthetic export B.", board_revision: Number(plan[1]) + 1} });
      output = "DOCKER_PLAN_COMPLETE";
    } else if (pilot && go) {
      steps.push({ name: "worker_targets", args: {} });
      steps.push({ name: "start_worker", args: {task: "export-a"} });
      steps.push({ name: "start_worker", args: {task: "export-b"} });
      steps.push({ name: "request_peer", args: {task: "export-a", recipient: go[1], kind: "verify", note: "DOCKER_NATIVE_REQUEST"} });
      output = "DOCKER_DISPATCH_COMPLETE";
    } else if (reviewer && answer) {
      steps.push({ name: "peer_inbox", args: {} });
      steps.push({ name: "answer_peer", args: {id: answer[1], revision: Number(answer[2]), outcome: "answered", summary: "DOCKER_NATIVE_REPLY"} });
      output = "DOCKER_REVIEWER_RESPONSE_COMPLETE";
    } else if (artifactId) {
      assert(reviewer && !pilot, "Only the reviewer should inspect the shared artifact during this fixture");
      steps.push({ name: "read_task", args: {task: "export-a"} });
      steps.push({ name: "read_artifact", args: {id: artifactId} });
    } else if (input.includes("DOCKER_PILOT_LOCAL_INITIAL")) {
      output = "DOCKER_PILOT_NATIVE_READY";
    } else if (input.includes("DOCKER_REVIEWER_LOCAL_INITIAL")) {
      output = "DOCKER_REVIEWER_NATIVE_READY";
    } else if (payload.stream && /Create synthetic export [AB]\./.test(input)) {
      const letter = /Create synthetic export ([AB])\./.exec(input)![1];
      workers.add(letter);
      if (workers.size === 2) releaseWorkers();
      await Promise.race([bothWorkers, Bun.sleep(25000).then(() => { throw new Error("Both workers did not overlap"); })]);
      output = `DOCKER_WORKER_${letter}_DONE`;
    }

    const base = { id: "native-tools-fixture-" + ++requests, created: 0, model };
    const usage = { prompt_tokens: 16, completion_tokens: 10, total_tokens: 26 };
    if (!payload.stream) return Response.json({ ...base, object: "chat.completion", usage,
      choices: [{ index: 0, message: { role: "assistant", content: output }, finish_reason: "stop" }] });

    const definitions: ToolDefinition[] = (payload.tools ?? []).map((tool: any) => tool.function ?? tool);
    const names = definitions.map((tool) => tool.name);
    const index = results.length;
    if (artifactId && index >= 2) assertTaskArtifacts(results[1], artifactId, accepted);
    if (artifactId && index >= 4) {
      assert.equal(index, 4, "Reviewer read more than one task and one selected artifact");
      assertExactArtifact(results[3], artifactId, accepted);
      output = accepted ? decisionAck : artifactAck;
    }
    if (steps.length) console.log(JSON.stringify({model_step:index, last_result:JSON.stringify(results.at(-1) ?? null).slice(0,500)}));
    const step = steps[Math.floor(index / 2)];
    let delta: any = { content: output };
    let finish = "stop";
    if (input.includes(feedback)) {
      assert(!pilot && !reviewer, "Private review feedback went to a coordinator instead of its worker");
      assert(all.includes("Create synthetic export A.") && !all.includes("Create synthetic export B."),
        "Private review feedback missed its original native worker");
      const head = /Teammate feedback on PR #7 at commit ([0-9a-f]{40})\b/.exec(input)?.[1];
      assert(head, "Swarm feedback omitted its exact reviewed head");
      review.heads.add(head);
      const hasResult = (id: string) => results.some((result: any) => result.tool_call_id === id);
      if (hasResult(commitId)) {
        review.replies++;
        delta = { content: revised };
      } else if (hasResult(writeId)) {
        const shell = definitions.find(({ name }) => name === "run_terminal_command");
        const command = Object.keys(shell?.parameters?.properties ?? {}).find((key) => /^(command|cmd)$/i.test(key));
        assert(shell && command, "Grok did not offer its native terminal tool: " + names.join(", "));
        review.commit_calls++;
        delta = nativeCall(shell.name, commitId, { [command]: commitCommand, description: "Commit the corrected disposable review fixture" });
        finish = "tool_calls";
      } else {
        const write = definitions.find(({ name }) => /^(write|write_file)$/i.test(name));
        const fields = Object.keys(write?.parameters?.properties ?? {});
        const path = fields.find((field) => /path|file/i.test(field));
        const contents = fields.find((field) => /content|text/i.test(field));
        assert(write && path && contents, "Grok did not offer its native file tool: " + names.join(", "));
        review.write_calls++;
        delta = nativeCall(write.name, writeId, { [path]: `${checkout}/fixture.txt`, [contents]: "PASS\n" });
        finish = "tool_calls";
      }
    } else if (step) {
      const qualified = "swarm__" + step.name;
      if (index % 2 === 0) {
        assert(names.includes("search_tool"), "Grok Swarm discovery is unavailable");
        delta = {tool_calls: [{index: 0, id: `call_find_${requests}_${index}`, type: "function", function: {name: "search_tool", arguments: JSON.stringify({query: qualified})}}]};
      } else {
        assert(names.includes("use_tool") && JSON.stringify(results.at(-1)).includes(qualified), "Grok could not discover " + qualified);
        delta = {tool_calls: [{index: 0, id: `call_action_${requests}_${index}`, type: "function", function: {name: "use_tool", arguments: JSON.stringify({tool_name: qualified, tool_input: step.args})}}]};
      }
      finish = "tool_calls";
    }
    const chunk = (part: object, finish_reason: string | null = null) =>
      ({ ...base, object: "chat.completion.chunk", choices: [{ index: 0, delta: part, finish_reason }] });
    const stream = [chunk({role: "assistant"}), chunk(delta), chunk({}, finish),
      {...base, object: "chat.completion.chunk", choices: [], usage}];
    return new Response(stream.map((entry) => "data: " + JSON.stringify(entry) + "\n\n").join("") + "data: [DONE]\n\n",
      {headers: {"content-type": "text/event-stream", "cache-control": "no-cache"}});
  },
});
