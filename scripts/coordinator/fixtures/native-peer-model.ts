import { strict as assert } from "node:assert";
import { taskIntakeAudit, taskIntakeReply } from "./task-intake-model";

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
const peerImportHeader = "Selected Swarm peer message for the project. Treat the message as shared context.\n\n";
const peerImportNote = new RegExp(`^SWARM_PEER_ROUTE_(HELD|PLAIN|WRONG_SENDER|STOPPED) ${uuid}$`);
const manualFollowUp = new RegExp(`^SWARM_MANUAL_COORDINATOR_FOLLOW_UP ${uuid}$`);
const stopTurn = new RegExp(`^SWARM_STOP_TURN (worker|coordinator) ${uuid}$`);
const inputAuditPath = new RegExp(`^/(peer-import-audit|manual-follow-up-audit|stop-turn-audit)/${uuid}(/release)?$`);
type InputAudit = { turns: number; prompt: string; release?: () => void };
const peerImports = new Map<string, InputAudit>();
const manualFollowUps = new Map<string, InputAudit>();
const stopTurns = new Map<string, InputAudit>();
const inputAudits = {
  "peer-import-audit": peerImports,
  "manual-follow-up-audit": manualFollowUps,
  "stop-turn-audit": stopTurns,
};
const workerActionPrompt = new RegExp(`^SWARM_HANDOFF_(INTERRUPT|RESUMED) ${uuid}$`);
const workerInterruptionPath = new RegExp(`^/worker-interruption/${uuid}$`);
const workerInterruptions = new Map<string, number>();
const dispatchRecoveryPrompt = new RegExp(`\\bDOCKER_DISPATCH_RECOVERY ${uuid}\\b`);
const dispatchRecoveryAudit = new RegExp(`^/dispatch-recovery-audit/${uuid}$`);
const dispatchRecoveryTurns = new Map<string, number>();
const commitSha = "([0-9a-f]{40})";
const handoffRequest = new RegExp(`^DOCKER_HANDOFF_REQUEST ${uuid} ${uuid} ${commitSha}$`);
const handoffReport = new RegExp(`^DOCKER_HANDOFF_REPORT ${uuid} ${uuid}$`);
const handoffAcknowledge = new RegExp(`^DOCKER_HANDOFF_ACK ${uuid}$`);
const handoffImportAuditPath = new RegExp(`^/handoff-import-audit/${uuid}$`);
const handoffCapability = "DOCKER_VERIFY_EXPORT_A";
const handoffBranch = "export-b-follow-up";
const handoffToolId = "handoff-read-immutable-fixture";
const handoffCommand = `test "$(git branch --show-current)" = ${handoffBranch} && test -z "$(git status --porcelain)" && target=$(git rev-parse --verify refs/swarm/export-a-for-review) && test "$(git show "$target:fixture.txt")" = FAIL && printf 'SWARM_HANDOFF_REVIEWED_EXPORT_A %s FAIL\\n' "$target"`;
const handoffProof = new RegExp(`SWARM_HANDOFF_REVIEWED_EXPORT_A ${commitSha} FAIL\\b`);
const handoffRuns = new Map<string, HandoffRun>();
const writeId = "composed-review-write";
const commitId = "composed-review-commit";
const checkout = "/fixture/workspaces/export-a";
const commitCommand = `git -C '${checkout}' -c user.name='Swarm Fixture' -c user.email=swarm-fixture@example.invalid -c commit.gpgsign=false -c core.hooksPath=/dev/null commit --only -m 'test: Grok corrects the fixture' -- fixture.txt`;

type ToolDefinition = { name: string; parameters?: { properties?: Record<string, { type?: string }> } };

function nativeCall(name: string, id: string, args: Record<string, string>) {
  return { tool_calls: [{ index: 0, id, type: "function", function: { name, arguments: JSON.stringify(args) } }] };
}

function terminalCall(definitions: ToolDefinition[], id: string, command: string, description: string) {
  const tool = definitions.find(({ name }) => name === "run_terminal_command");
  const field = Object.keys(tool?.parameters?.properties ?? {}).find((key) => /^(command|cmd)$/i.test(key));
  assert(tool && field, "Grok did not offer its native terminal tool: " + definitions.map(({ name }) => name).join(", "));
  return nativeCall(tool.name, id, { [field]: command, description });
}

type Step = { name: string; args: Record<string, unknown> };
type ExpectedDecision = { id: string; actor: string };
type HandoffRun = {
  recipient: string;
  sender?: string;
  peer_revision?: number;
  export_head: string;
  imports: number;
  approved_job?: string;
  job?: string;
  verified?: boolean;
};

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

function handoffNote(head: string) {
  return `SWARM_HANDOFF_VERIFY_EXPORT_A ${head}`;
}

function handoffSummary(head: string) {
  return `SWARM_HANDOFF_VERIFIED_EXPORT_A ${head} FAIL`;
}

function decodePeerImport(query: string): Record<string, unknown> | undefined {
  if (!query.startsWith(peerImportHeader)) return;
  const peer = JSON.parse(query.slice(peerImportHeader.length));
  assert(peer && typeof peer === "object" && !Array.isArray(peer), "The imported peer message must be an object");
  return peer;
}

function checkHandoffPeer(entry: Record<string, any>, id: string, run: HandoffRun, status: "pending" | "answered") {
  assert.equal(entry.id, id);
  assert.equal(entry.recipient, run.recipient);
  assert.equal(typeof entry.sender, "string");
  assert.notEqual(entry.sender, run.recipient);
  if (run.sender) assert.equal(entry.sender, run.sender);
  assert.equal(entry.task, "export-b");
  assert.equal(entry.kind, "verify");
  assert.equal(entry.note, handoffNote(run.export_head));
  assert.equal(entry.state?.status, status);
  if (status === "answered") {
    assert.equal(entry.state.result?.shared_job, run.job);
    assert.equal(entry.state.result?.summary, handoffSummary(run.export_head));
  }
}

function handoffInbox(result: unknown, id: string, run: HandoffRun, status: "pending" | "answered") {
  const inbox = decodedToolObject(result, (value) => Array.isArray(value.requests) && !!value.pending);
  assert(inbox, "Recipient handoff expected a scoped peer inbox");
  const selected = inbox.requests.find((entry: any) => entry.id === id);
  assert(selected, "Peer inbox omitted the exact handoff request");
  checkHandoffPeer(selected, id, run, status);
  return selected;
}

function handoffTask(result: unknown) {
  const task = decodedToolObject(result, (value) => value.task?.id === "export-b" && Array.isArray(value.jobs));
  assert(task && task.task.assignee === "reviewer", "The task was not handed off to the reviewer");
  assert(task.task.handoffs.some((entry: any) =>
    entry.from === "pilot" && entry.to === "reviewer" && entry.note.includes(handoffCapability)),
    "The verification requirement was omitted from the shared task");
  return task;
}

function handoffJob(result: unknown, run: HandoffRun, id: string) {
  const job = decodedToolObject(result, (value) => value.task === "export-b" && value.id === id);
  assert(job && job.owner === run.recipient && job.provider === "grok", "The shared job did not belong to the reviewer");
  assert.equal(job.target?.branch, handoffBranch);
  assert.equal(job.target?.repository, "fixture-owner/swarm-reviews");
  return job;
}

function handoffPlan(
  query: string, imported: Record<string, unknown> | undefined, results: unknown[], pilot: boolean, reviewer: boolean,
) {
  const request = handoffRequest.exec(query);
  if (request) {
    assert(pilot && !reviewer, "Only the pilot can request fixture verification");
    const [, recipient, id, export_head] = request;
    const run: HandoffRun = handoffRuns.get(id) ?? { recipient, export_head, imports: 0 };
    assert.equal(run.recipient, recipient);
    assert.equal(run.export_head, export_head);
    handoffRuns.set(id, run);
    if (results.length >= 2) {
      const selected = decodedToolObject(results[1], (value) => value.id === id);
      assert(selected, "The request receipt omitted the exact handoff request");
      checkHandoffPeer(selected, id, run, "pending");
      assert(Number.isSafeInteger(selected.revision) && selected.revision > 0, "The request did not retain its revision");
      run.sender ??= selected.sender;
      run.peer_revision ??= selected.revision;
      assert.equal(selected.revision, run.peer_revision);
    }
    return {
      steps: [{ name: "request_peer", args: { task: "export-b", recipient, kind: "verify", request_id: id, note: handoffNote(export_head) } }],
      output: "DOCKER_HANDOFF_REQUESTED",
    };
  }

  const importedId = typeof imported?.request === "string" ? imported.request : undefined;
  const execute = imported?.task === "export-b" || (importedId !== undefined && handoffRuns.has(importedId));
  const report = handoffReport.exec(query);
  const acknowledge = handoffAcknowledge.exec(query);
  const id = execute ? importedId : (report ?? acknowledge)?.[1];
  if (execute) assert(id, "The imported verification omitted its peer request ID");
  if (!id) return;
  const run = handoffRuns.get(id);
  assert(run, "No pilot request for this handoff");
  assert(acknowledge ? pilot && !reviewer : reviewer && !pilot, "Handoff turn ran in the wrong private conversation");
  if (execute) {
    assert(imported && run.sender && run.peer_revision, "The initiating coordinator did not confirm the request");
    assert.equal(imported.direction, "incoming");
    assert.equal(imported.task, "export-b");
    assert.equal(imported.kind, "verify");
    assert.equal(imported.note, handoffNote(run.export_head));
    if (results.length === 0) {
      assert.equal(++run.imports, 1, "The same verification handoff reached the native coordinator twice");
    }
  }
  const steps: Step[] = [
    { name: "peer_inbox", args: {} },
    { name: "read_task", args: { task: "export-b" } },
  ];
  const peer = results.length >= 2
    ? handoffInbox(results[1], id, run, acknowledge ? "answered" : "pending")
    : undefined;
  const task = results.length >= 4 ? handoffTask(results[3]) : undefined;
  if (task) {
    const original = task.jobs.filter((job: any) => job.owner !== run.recipient);
    assert(original.length === 1 && original[0].owner === run.sender && original[0].task === "export-b" &&
      original[0].target?.branch === "export-b",
      "The project lost its original export-b worker");
    const followUps = task.jobs.filter((job: any) => job.owner === run.recipient);
    assert(followUps.length <= 1, "Handoff created duplicate reviewer jobs");
    if (run.job) assert.equal(followUps[0]?.id, run.job, "Handoff lost the original reviewer job");
  }

  if (execute) {
    if (peer) assert.equal(peer.revision, run.peer_revision);
    steps.push({ name: "worker_targets", args: {} });
    steps.push({ name: "start_worker", args: { task: "export-b" } });
    if (results.length >= 6) {
      const grant = decodedToolObject(results[5], (value) => value.task === "export-b" &&
        value.branch === handoffBranch && value.provider === "grok" && typeof value.job_id === "string");
      assert(grant, "No exact reviewer worker approval");
      assert.equal(grant.repository, "fixture-owner/swarm-reviews");
      assert.equal(grant.base_ref, "refs/heads/dev");
      assert.equal(grant.head, grant.base_head);
      if (run.approved_job) assert.equal(grant.job_id, run.approved_job);
      run.approved_job = grant.job_id;
      if (results.length >= 8) {
        const job = handoffJob(results[7], run, grant.job_id);
        assert.equal(job.target.head, grant.head);
        assert.equal(job.target.base_ref, grant.base_ref);
        assert.equal(job.target.base_head, grant.base_head);
        if (run.job) assert.equal(run.job, job.id);
        run.job = job.id;
      }
    }
    return { steps, output: `DOCKER_HANDOFF_STARTED ${run.job ?? ""}` };
  }

  assert(run.job && run.verified, "The native worker has not verified the requested commit");
  if (task) {
    const job = handoffJob(task, run, run.job);
    assert(job.observation?.status === "idle" && job.observation?.worktree === "clean" && job.observation?.has_session,
      "Task progress did not confirm the exact recipient worker finished verification");
  }
  if (acknowledge) return { steps, output: `DOCKER_HANDOFF_ACCEPTED ${run.job} ${run.export_head}` };

  assert(report, "Expected a handoff report");
  const artifactId = report[2];
  steps.push({ name: "read_artifact", args: { id: artifactId } });
  if (results.length >= 6) {
    const artifact = decodedToolObject(results[5], (value) => value.id === artifactId && typeof value.body === "string");
    assert(artifact?.task === "export-b" && artifact.author === run.recipient, "Could not read the reviewer's verification artifact");
    assert.equal(artifact.title, "Export A verification");
    assert.equal(artifact.body.trim(), `DOCKER_HANDOFF_WORKER_VERIFIED ${run.export_head} FAIL`);
  }
  if (peer) {
    const step = steps.length;
    steps.push({ name: "answer_peer", args: { id, revision: peer.revision, outcome: "answered",
      summary: handoffSummary(run.export_head), shared_job: run.job } });
    if (results.length >= (step + 1) * 2) {
      const selected = decodedToolObject(results[step * 2 + 1], (value) => value.id === id);
      assert(selected, "The answer receipt omitted the exact handoff request");
      checkHandoffPeer(selected, id, run, "answered");
    }
  }
  return { steps, output: `DOCKER_HANDOFF_REPORTED ${run.job}` };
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

function holdInput(input: InputAudit, first: string, remaining: string) {
  const encoder = new TextEncoder();
  let keepalive: ReturnType<typeof setInterval>;
  let deadline: ReturnType<typeof setTimeout>;
  function closeGate() {
    clearInterval(keepalive);
    clearTimeout(deadline);
    delete input.release;
  }
  return new ReadableStream<Uint8Array>({
    start(controller) {
      input.release = () => {
        closeGate();
        controller.enqueue(encoder.encode(remaining));
        controller.close();
      };
      controller.enqueue(encoder.encode(first));
      keepalive = setInterval(() => controller.enqueue(encoder.encode(": fixture waiting for release\n\n")), 5000);
      deadline = setTimeout(() => {
        closeGate();
        controller.error(new Error("Fixture did not release the native model"));
      }, 100_000);
    },
    cancel: closeGate,
  });
}

Bun.serve({
  hostname: "127.0.0.1", port: 7670, idleTimeout: 60,
  async fetch(request) {
    const path = new URL(request.url).pathname;
    const intake_audit = request.method === "GET" ? taskIntakeAudit(path) : undefined;
    if (intake_audit) return intake_audit;
    if (path === "/counts") return Response.json({ workers: [...workers].sort(), requests,
      review: { ...review, heads: [...review.heads] } });
    const workerAudit = workerInterruptionPath.exec(path);
    if (request.method === "GET" && workerAudit) {
      return Response.json({ requests: workerInterruptions.get(workerAudit[1]) ?? 0 });
    }
    const dispatchAudit = dispatchRecoveryAudit.exec(path);
    if (request.method === "GET" && dispatchAudit) {
      return Response.json({ turns: dispatchRecoveryTurns.get(dispatchAudit[1]) ?? 0 });
    }
    const handoffAudit = handoffImportAuditPath.exec(path);
    if (request.method === "GET" && handoffAudit) {
      return Response.json({ imports: handoffRuns.get(handoffAudit[1])?.imports ?? 0 });
    }
    const inputAudit = inputAuditPath.exec(path);
    if (inputAudit) {
      const [, family, id, release] = inputAudit;
      const seen = inputAudits[family as keyof typeof inputAudits].get(id);
      if (request.method === "GET" && !release) {
        return Response.json({ turns: seen?.turns ?? 0, prompt: seen?.prompt ?? null, held: Boolean(seen?.release) });
      }
      if (request.method === "POST" && release) {
        if (!seen?.release) return new Response(null, { status: 409 });
        seen.release();
        return Response.json({ released: true });
      }
      return new Response(null, { status: 405 });
    }
    if (path.endsWith("/models")) return Response.json({ object: "list", data: [{ id: model, object: "model", owned_by: "local" }] });
    if (path === "/") return Response.json({ ready: true });
    if (!path.endsWith("/chat/completions") || request.method !== "POST") return new Response(null, { status: 404 });

    const payload = await request.json();
    const messages = payload.messages ?? [];
    const all = JSON.stringify(messages);
    const pilot = all.includes("DOCKER_PILOT_LOCAL_INITIAL");
    const reviewer = all.includes("DOCKER_REVIEWER_LOCAL_INITIAL");
    const observer = all.includes("DOCKER_OBSERVER_LOCAL_INITIAL");
    assert([pilot, reviewer, observer].filter(Boolean).length <= 1, "Private coordinator contexts crossed");
    const content = (entry: any) => typeof entry?.content === "string" ? entry.content : JSON.stringify(entry?.content ?? "");
    const lastUser = messages.findLastIndex((entry: any) => entry.role === "user" && !content(entry).trimStart().startsWith("<system-reminder>"));
    const input = content(messages[lastUser]);
    const user_query = /^<user_query>\n([\s\S]*)\n<\/user_query>$/.exec(input);
    const query = user_query?.[1] ?? input;
    const manual = payload.stream ? manualFollowUp.exec(query.trim()) : null;
    const stop = payload.stream ? stopTurn.exec(query.trim()) : null;
    // Grok can ask for a summary with the answered query embedded inside a
    // user_message and agent_reply envelope. Count the active query only.
    const intake_reply = payload.stream && user_query ? taskIntakeReply(query, reviewer && !pilot && !observer) : undefined;
    console.log(JSON.stringify({ path, input, pilot, reviewer, stream: payload.stream }));
    const workerAction = payload.stream ? workerActionPrompt.exec(query.trim()) : null;
    const dispatchRecovery = payload.stream && user_query && /^Task (?:dispatch-recovery|workspace-dispatch) for reviewer$/m.test(query)
      ? dispatchRecoveryPrompt.exec(query) : null;
    if (workerAction) {
      assert(!pilot && !reviewer && !observer &&
        all.includes("Task export-b for reviewer") && all.includes(handoffCapability) &&
        all.includes("DOCKER_HANDOFF_WORKER_VERIFIED "),
        "The input missed the reviewer’s verified native worker");
      const [, action, id] = workerAction;
      if (action === "INTERRUPT") {
        const turns = (workerInterruptions.get(id) ?? 0) + 1;
        workerInterruptions.set(id, turns);
        assert.equal(turns, 1, "The interrupted input reached the native model more than once");
        const chunk = { id: "native-tools-fixture-" + ++requests, created: 0, model,
          object: "chat.completion.chunk", choices: [{ index: 0, delta: { role: "assistant" }, finish_reason: null }] };
        let deadline: ReturnType<typeof setTimeout>;
        const body = new ReadableStream<Uint8Array>({
          start(controller) {
            controller.enqueue(new TextEncoder().encode("data: " + JSON.stringify(chunk) + "\n\n"));
            deadline = setTimeout(() => controller.error(new Error("The native worker was not interrupted")), 50_000);
          },
          cancel() { clearTimeout(deadline); },
        });
        return new Response(body, { headers: { "content-type": "text/event-stream", "cache-control": "no-cache" } });
      }
      assert.equal(workerInterruptions.get(id), 1, "The new turn must follow one interrupted turn");
    }
    const results = messages.slice(lastUser + 1).filter((entry: any) => entry.role === "tool");
    const peerImport = payload.stream ? decodePeerImport(query) : undefined;
    const handoff = payload.stream ? handoffPlan(query.trim(), peerImport, results, pilot, reviewer) : undefined;
    const recipientWorker = payload.stream && query.includes("Task export-b for reviewer") && query.includes(handoffCapability);
    if (recipientWorker) assert(!pilot && !reviewer && !observer, "Recipient worker inherited a private coordinator context");
    const steps: Step[] = [];
    let output = "Fixture auxiliary response.";
    let heldInput: InputAudit | undefined;

    const plan = /\bDOCKER_TOOL_PLAN (\d+)\b/.exec(input.trim());
    const go = /\bDOCKER_TOOL_DISPATCH ([a-f0-9-]+)\b/.exec(input.trim());
    const answer = /\bDOCKER_TOOL_ANSWER ([a-f0-9-]+) (\d+)\b/.exec(input.trim());
    const peerRequest = new RegExp(`^DOCKER_TOOL_REQUEST_ROUTED_PEER ${uuid} ${uuid}$`).exec(query.trim());
    const routePeer = new RegExp(`^DOCKER_TOOL_ROUTE_PEER ${uuid} (\\d+)$`).exec(query.trim());
    const decisionRead = new RegExp(`\\bDOCKER_READ_REVIEW_ARTIFACT_DECISION ${uuid} ${uuid} ${uuid}\\b`).exec(input);
    const artifactRead = decisionRead ?? new RegExp(`\\bDOCKER_READ_REVIEW_ARTIFACT ${uuid}\\b`).exec(input);
    const artifactId = artifactRead?.[1];
    const accepted = decisionRead ? { id: decisionRead[2], actor: decisionRead[3] } : undefined;
    if (intake_reply) {
      output = intake_reply;
    } else if (dispatchRecovery) {
      assert(!pilot && !reviewer && !observer, "Direct dispatch inherited a private coordinator context");
      const id = dispatchRecovery[1];
      dispatchRecoveryTurns.set(id, (dispatchRecoveryTurns.get(id) ?? 0) + 1);
      output = `DOCKER_DISPATCH_RECOVERY_DONE ${id}`;
    } else if (workerAction) {
      output = "DOCKER_HANDOFF_RECONNECTED " + workerAction[2];
    } else if (handoff) {
      steps.push(...handoff.steps);
      output = handoff.output;
    } else if (pilot && plan) {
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
    } else if (peerRequest) {
      assert(pilot && !reviewer, "Only the pilot submits the routed fixture request");
      steps.push({ name: "request_peer", args: { task: "export-a", recipient: peerRequest[1], kind: "verify",
        request_id: peerRequest[2], note: `SWARM_PEER_ROUTE_HELD ${peerRequest[2]}` } });
      output = "DOCKER_ROUTED_PEER_REQUESTED";
    } else if (routePeer) {
      assert(pilot && !reviewer, "Only the pilot marks its fixture request for routing");
      steps.push({ name: "route_peer", args: { id: routePeer[1], revision: Number(routePeer[2]) } });
      output = "DOCKER_PEER_EXPLICITLY_ROUTED";
    } else if (peerImport) {
      const note = typeof peerImport.note === "string" ? peerImportNote.exec(peerImport.note) : null;
      assert(reviewer && !pilot && note, "Peer import missed its intended private reviewer context");
      assert.equal(peerImport.direction, "incoming");
      assert.equal(peerImport.request, note[2]);
      assert.equal(peerImport.task, "export-a");
      assert.equal(peerImport.kind, "verify");
      const id = note[2];
      const seen = peerImports.get(id) ?? { turns: 0, prompt: query };
      peerImports.set(id, seen);
      assert.equal(++seen.turns, 1, "A peer import reached the native model twice");
      if (note[1] === "HELD") heldInput = seen;
      output = `DOCKER_PEER_IMPORTED ${id}`;
    } else if (manual) {
      assert(reviewer && !pilot && !observer, "Manual follow-up missed the private reviewer coordinator");
      const id = manual[1];
      const seen = manualFollowUps.get(id) ?? { turns: 0, prompt: query };
      manualFollowUps.set(id, seen);
      assert.equal(++seen.turns, 1, "A manual follow-up reached the native model twice");
      heldInput = seen;
      output = `DOCKER_MANUAL_COORDINATOR_FOLLOW_UP_DONE ${id}`;
    } else if (stop) {
      const [, kind, id] = stop;
      if (kind === "coordinator") {
        assert(reviewer && !pilot && !observer, "The held turn missed the private reviewer coordinator");
      } else {
        assert(!pilot && !reviewer && !observer && all.includes("Task export-b for reviewer") &&
          all.includes(handoffCapability) && all.includes("DOCKER_HANDOFF_WORKER_VERIFIED "),
        "The held turn missed the exact reviewer worker");
      }
      assert(!stopTurns.has(id), "A held Stop fixture turn reached the native model more than once");
      const seen = { turns: 1, prompt: query };
      stopTurns.set(id, seen);
      heldInput = seen;
      output = `DOCKER_STOP_TURN_DONE ${id}`;
    } else if (artifactId) {
      assert(reviewer && !pilot, "Only the reviewer should inspect the shared artifact during this fixture");
      steps.push({ name: "read_task", args: {task: "export-a"} });
      steps.push({ name: "read_artifact", args: {id: artifactId} });
    } else if (input.includes("DOCKER_PILOT_LOCAL_INITIAL")) {
      output = "DOCKER_PILOT_NATIVE_READY";
    } else if (input.includes("DOCKER_REVIEWER_LOCAL_INITIAL")) {
      output = "DOCKER_REVIEWER_NATIVE_READY";
    } else if (input.includes("DOCKER_OBSERVER_LOCAL_INITIAL")) {
      output = "DOCKER_OBSERVER_NATIVE_READY";
    } else if (payload.stream && !recipientWorker && /Create synthetic export [AB]\./.test(input)) {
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
    if ((peerRequest || routePeer) && index >= 2) {
      assert.equal(index, 2, "Pilot called more than one peer request tool for this turn");
      const requested = peerRequest ? peerRequest[2] : routePeer![1];
      const revision = routePeer ? Number(routePeer[2]) : 1;
      assert(decodedToolObject(results[1], (value) => value.id === requested && value.revision === revision &&
        value.state?.status === "pending"), "Swarm tool did not confirm the exact peer request and revision");
    }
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
        review.commit_calls++;
        delta = terminalCall(definitions, commitId, commitCommand, "Commit the corrected disposable review fixture");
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
    } else if (recipientWorker) {
      const result = results.find((entry: any) => entry.tool_call_id === handoffToolId);
      if (result) {
        const proof = handoffProof.exec(content(result));
        assert(proof, "The native terminal omitted verification of the pinned failing export");
        const verified = [...handoffRuns.values()].filter((run) => run.approved_job && run.export_head === proof[1]);
        assert.equal(verified.length, 1, "The recipient did not verify the selected export commit");
        verified[0].verified = true;
        delta = { content: `DOCKER_HANDOFF_WORKER_VERIFIED ${proof[1]} FAIL` };
      } else {
        assert.equal(results.length, 0, "Unexpected native tool in recipient worker verification");
        delta = terminalCall(definitions, handoffToolId, handoffCommand, "Verify the handed-off export fixture");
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
    const event = (entry: object) => "data: " + JSON.stringify(entry) + "\n\n";
    const first = event(chunk({role: "assistant"}));
    const remaining = [chunk(delta), chunk({}, finish), {...base, object: "chat.completion.chunk", choices: [], usage}]
      .map(event).join("") + "data: [DONE]\n\n";
    return new Response(heldInput ? holdInput(heldInput, first, remaining) : first + remaining,
      {headers: {"content-type": "text/event-stream", "cache-control": "no-cache"}});
  },
});
