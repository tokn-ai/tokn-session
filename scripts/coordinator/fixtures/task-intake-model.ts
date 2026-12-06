import assert from "node:assert/strict";

const uuid = "([0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12})";
const marker = new RegExp(`^SWARM_(TASK_INTAKE|WORKSPACE_TASK_INTAKE)_(ACCEPTED|MISSING|STALE|OFFLINE|PLAIN) ${uuid}$`, "m");
const audit_path = new RegExp(`^/task-intake-audit/${uuid}$`);
const envelope = /^Selected shared task context \(reference material\)\n([^\n]+)\n\nPrivate coordinator outcome\n([\s\S]+)$/;
const selected_prompt = "SWARM_TASK_INTAKE_SELECTED_PROMPT\n\nPrivate coordinator outcome\nThis line is part of the shared task.";
type TaskIntakeAudit = { turns: number; kind: string; board_revision?: number; task_id?: string };
const turns = new Map<string, TaskIntakeAudit>();

export function taskIntakeAudit(path: string): Response | undefined {
  const match = audit_path.exec(path);
  if (match) return Response.json(turns.get(match[1]) ?? { turns: 0 });
}

export function taskIntakeReply(input: string, reviewer: boolean): string | undefined {
  const match = marker.exec(input);
  if (!match) return undefined;
  const [, scope, kind, id] = match;
  const record: TaskIntakeAudit = { turns: (turns.get(id)?.turns ?? 0) + 1, kind };
  turns.set(id, record);
  assert.equal(record.turns, 1, "The coordinator received the same private outcome twice");
  assert(reviewer, "Task intake missed the intended private coordinator");
  if (kind === "PLAIN") {
    assert.equal(input, `SWARM_${scope}_PLAIN ${id}`);
  } else {
    const context = envelope.exec(input);
    assert(context, "Task intake did not contain exactly one selected context and private outcome");
    const selected = JSON.parse(context[1]);
    assert(Number.isSafeInteger(selected.board_revision) && selected.board_revision > 0);
    const task_id = scope === "WORKSPACE_TASK_INTAKE" ? "swarm-workspace-intake-selected" : "swarm-intake-selected";
    assert.deepEqual(selected, {
      task_id, board_revision: selected.board_revision,
      assignee: "pilot", prompt: selected_prompt, complete: false,
    });
    assert.equal(context[2], `SWARM_${scope}_${kind} ${id}\n  Preserve this private outcome.`);
    record.board_revision = selected.board_revision;
    record.task_id = task_id;
  }
  return `SWARM_TASK_INTAKE_RECEIVED ${id}`;
}
