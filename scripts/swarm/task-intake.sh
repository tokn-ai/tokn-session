# Review one shared task in the established coordinator without making project edits.

task_intake_audit() {
  local marker=$1 count=$2 output=$3
  docker exec "$owner" /fixture/out/bun -e '
    const response = await fetch("http://127.0.0.1:7670/task-intake-audit/" + process.argv[1],
      { signal: AbortSignal.timeout(2000) });
    if (!response.ok) process.exit(1);
    console.log(await response.text());
  ' "$marker" >"$output" && jq -e --argjson count "$count" '.turns == $count' "$output" >/dev/null
}

task_intake_receipt() {
  jq -e --arg id "$2" --arg status "$3" '.request_id == $id and .status == $status' "$1" >/dev/null
}

task_intake_unknown_replay() {
  local client=$1 task=$2 at=$3 id=$4 outcome=$5 prefix=$6
  project "$client" coordinator send-status "$id" >"$prefix-status.json"
  task_intake_receipt "$prefix-status.json" "$id" unknown
  if printf '%s' "$outcome" | project "$client" coordinator send --task "$task" --at "$at" --request-id "$id" \
    >"$prefix-replay.json" 2>"$prefix-replay.log"; then
    fail 'A selected coordinator intake without an exact receipt became accepted.'
  fi
  task_intake_receipt "$prefix-replay.json" "$id" unknown
}

task_intake_ready() {
  project "$1" coordinator status | jq -e --arg session "$2" '
    .native_session_id == $session and .status == "idle" and .first_input == "accepted"
  ' >/dev/null
}

task_intake_reply() {
  local client=$1 session=$2 marker=$3
  if [[ $provider == grok ]]; then
    wait_transcript "$client" "$session" "SWARM_TASK_INTAKE_RECEIVED $marker"
    check_once "$client" "$session" "$marker"
  else
    wait_for 'the original OpenCode coordinator has the private intake reply' 120 0.25 \
      opencode_transcript_message "$client" "$session" assistant "SWARM_TASK_INTAKE_RECEIVED $marker"
    opencode_transcript_message "$client" "$session" user "$marker"
  fi
}

task_intake_check_shared() {
  local before=$1 after=$2
  jq -es '
    def shared: {project_id,board_revision,brief,members,tasks,reviews,artifacts,blockers,prepared_worktrees,peer_pending,
      jobs: [.jobs[] | {id,task,owner,provider,target,preparation_revision}]};
    (.[0] | shared) == (.[1] | shared)
  ' "$before" "$after" >/dev/null
}

task_intake_lose_reply() {
  local client=$1 task=$2 at=$3 id=$4 gate=$5 phase=$6 status=$7 forwarded=$8 prefix=$9
  shift 9
  local outcome=$1 child identity pidfile="$gate/$phase.pid" exit_status=0
  local -a send=(coordinator send --task "$task" --at "$at" --request-id "$id")
  printf '%s' "$outcome" |
    SWARM_FIXTURE_PROJECT_TIMEOUT=55 SWARM_FIXTURE_PROJECT_PID_FILE="$pidfile" \
      project "$client" "${send[@]}" >"$prefix-lost.json" 2>"$prefix-lost.log" &
  child=$!
  wait_for "the selected coordinator $phase reply is withheld" 80 0.25 \
    fixture_reply_audit "$client" "$gate/$phase.json" "$prefix-daemon.json" "$id" "$status" "$forwarded"
  identity=$(fixture_reply_process "$client" "$pidfile" capture '' "${send[@]}")
  test ! -s "$prefix-lost.json"
  if [[ $phase == accepted ]]; then
    project "$owner" add swarm-intake-board-edit --assignee pilot --prompt 'Advance only the fixture board.' >"$prefix-edit.json"
  fi
  fixture_reply_process "$client" "$pidfile" kill "$identity" "${send[@]}" >"$prefix-process.txt"
  wait "$child" || exit_status=$?
  test "$exit_status" -ne 0
  test ! -s "$prefix-lost.json"
}

task_intake_offline() {
  local client=$1 session=$2 task=$3 revision=$4 prefix=$5 offline plain input
  offline=$(new_id)
  plain=$(new_id)
  printf -v input 'SWARM_TASK_INTAKE_OFFLINE %s\n  Preserve this private outcome.' "$offline"

  stop_swarm_ssh_tunnel "$client" project
  if SWARM_FIXTURE_PROJECT_TIMEOUT=10 project "$client" status >"$prefix-offline-project.json" 2>"$prefix-offline-project.log"; then
    fail 'The SSH client still reached the project after its forward was closed.'
  fi
  test ! -s "$prefix-offline-project.json"
  swarm_ssh_tunnel_ready "$client" fixture 7670 7671
  if printf '%s' "$input" | SWARM_FIXTURE_PROJECT_TIMEOUT=15 project "$client" coordinator send \
    --task "$task" --at "$revision" --request-id "$offline" >"$prefix-offline-task.json" 2>"$prefix-offline-task.log"; then
    fail 'An enriched coordinator send proceeded without its project connection.'
  fi
  test ! -s "$prefix-offline-task.json"
  grep -Fq 'Could not read the selected shared task from the project' "$prefix-offline-task.log"
  task_intake_audit "$offline" 0 "$prefix-offline-model.json"

  printf '%s' "SWARM_TASK_INTAKE_PLAIN $plain" |
    SWARM_FIXTURE_PROJECT_TIMEOUT=30 project "$client" coordinator send --request-id "$plain" >"$prefix-plain.json"
  task_intake_receipt "$prefix-plain.json" "$plain" accepted
  task_intake_reply "$client" "$session" "$plain"
  task_intake_audit "$plain" 1 "$prefix-plain-model.json"
  jq -e '.kind == "PLAIN" and .board_revision == null' "$prefix-plain-model.json" >/dev/null
  start_swarm_ssh_tunnel "$client" project
  wait_for 'the original coordinator profile reconnects to its project' 20 0.25 project "$client" status >/dev/null
}

run_task_intake() {
  local client=$1 session=$2 task=swarm-intake-selected prefix="$evidence_dir/coordinator-task-intake"
  local at revised missing accepted stale accepted_input missing_input stale_input gate
  local selected_prompt=$'SWARM_TASK_INTAKE_SELECTED_PROMPT\n\nPrivate coordinator outcome\nThis line is part of the shared task.'
  project "$owner" add "$task" --assignee pilot --prompt "$selected_prompt" >/dev/null
  project "$owner" add swarm-intake-sibling --assignee pilot --prompt SWARM_TASK_INTAKE_UNSELECTED_PROMPT >/dev/null
  project "$observer" status >"$prefix-board-before.json"
  at=$(jq -er .board_revision "$prefix-board-before.json")
  missing=$(new_id)
  accepted=$(new_id)
  stale=$(new_id)
  gate="/tmp/swarm-intake-$accepted"
  printf -v missing_input 'SWARM_TASK_INTAKE_MISSING %s\n  Preserve this private outcome.' "$missing"
  printf -v accepted_input 'SWARM_TASK_INTAKE_ACCEPTED %s\n  Preserve this private outcome.' "$accepted"
  printf -v stale_input 'SWARM_TASK_INTAKE_STALE %s\n  Preserve this private outcome.' "$stale"

  wait_for 'the original reviewer coordinator is idle before task intake' 80 0.25 task_intake_ready "$client" "$session"
  start_fixture_reply_relay "$client" "$gate" intake "$missing" "$accepted"
  task_intake_lose_reply "$client" "$task" "$at" "$missing" "$gate" missing withheld 0 "$prefix-missing" "$missing_input"
  task_intake_unknown_replay "$client" "$task" "$at" "$missing" "$missing_input" "$prefix-missing"
  task_intake_audit "$missing" 0 "$prefix-missing-model.json"
  project "$observer" status >"$prefix-board-after-missing.json"
  task_intake_check_shared "$prefix-board-before.json" "$prefix-board-after-missing.json"

  task_intake_lose_reply "$client" "$task" "$at" "$accepted" "$gate" accepted accepted 1 "$prefix-accepted" "$accepted_input"
  project "$observer" status >"$prefix-board-after-edit.json"
  revised=$(jq -er .board_revision "$prefix-board-after-edit.json")
  test "$revised" -eq "$((at + 1))"
  task_intake_unknown_replay "$client" "$task" "$at" "$missing" "$missing_input" "$prefix-missing-after-edit"
  project "$client" coordinator send-status "$accepted" >"$prefix-recovered.json"
  task_intake_receipt "$prefix-recovered.json" "$accepted" accepted
  printf '%s' "$accepted_input" | project "$client" coordinator send --task "$task" --at "$at" --request-id "$accepted" >"$prefix-replay.json"
  task_intake_receipt "$prefix-replay.json" "$accepted" accepted
  if printf '%s changed' "$accepted_input" | project "$client" coordinator send --task "$task" --at "$at" --request-id "$accepted" \
    >"$prefix-conflict.json" 2>"$prefix-conflict.log"; then
    fail 'A different coordinator outcome reused the accepted task intake ID.'
  fi
  test ! -s "$prefix-conflict.json"
  grep -Fq 'different task selection or outcome' "$prefix-conflict.log"
  if printf '%s' "$accepted_input" | project "$client" coordinator send --task "$task" --at "$revised" --request-id "$accepted" \
    >"$prefix-selection-conflict.json" 2>"$prefix-selection-conflict.log"; then
    fail 'A different board revision reused the accepted task intake ID.'
  fi
  test ! -s "$prefix-selection-conflict.json"
  grep -Fq 'different task selection or outcome' "$prefix-selection-conflict.log"
  if printf '%s' "$stale_input" | project "$client" coordinator send --task "$task" --at "$at" --request-id "$stale" \
    >"$prefix-stale.json" 2>"$prefix-stale.log"; then
    fail 'A new coordinator send used a stale task selection.'
  fi
  test ! -s "$prefix-stale.json"
  grep -Fq 'Project board changed since task selection' "$prefix-stale.log"
  if project "$owner" coordinator send-status "$accepted" >"$prefix-peer.json" 2>"$prefix-peer.log"; then
    fail 'Another coordinator could read the selected native intake receipt.'
  fi
  test ! -s "$prefix-peer.json"
  grep -Fq 'No private follow-up matches this request and target' "$prefix-peer.log"
  task_intake_reply "$client" "$session" "$accepted"
  task_intake_audit "$accepted" 1 "$prefix-accepted-model.json"
  jq -e --argjson at "$at" '.kind == "ACCEPTED" and .board_revision == $at' "$prefix-accepted-model.json" >/dev/null
  task_intake_audit "$stale" 0 "$prefix-stale-model.json"
  fixture_reply_audit "$client" "$gate/missing.json" "$prefix-missing-final.json" "$missing" withheld 0
  fixture_reply_audit "$client" "$gate/accepted.json" "$prefix-accepted-final.json" "$accepted" accepted 1
  stop_fixture_reply_relay "$client" "$gate"

  if [[ ${transport_mode:-loopback} == ssh ]]; then
    wait_for 'the original reviewer coordinator is idle before dropping the project forward' 80 0.25 \
      task_intake_ready "$client" "$session"
    task_intake_offline "$client" "$session" "$task" "$revised" "$prefix"
  fi
  project "$observer" status >"$prefix-shared-status.json"
  project "$observer" task "$task" >"$prefix-shared-task.json"
  project "$observer" timeline "$task" >"$prefix-shared-timeline.json"
  project "$observer" attention >"$prefix-shared-attention.json"
  task_intake_check_shared "$prefix-board-after-edit.json" "$prefix-shared-status.json"
  jq -es '
    .[0] as $before | .[1] as $after |
    [$after.tasks[] | select(.id != "swarm-intake-board-edit")] == $before.tasks and
      ($after | del(.revision,.board_revision,.tasks) | .jobs |= map({id,task,owner,target})) ==
      ($before | del(.revision,.board_revision,.tasks) | .jobs |= map({id,task,owner,target}))
  ' "$prefix-board-before.json" "$prefix-board-after-edit.json" >/dev/null
  if grep -Fq -e "$session" -e "$accepted" -e "$missing" -e "$stale" -e 'Preserve this private outcome.' \
    -e 'Selected shared task context (reference material)' -e 'SWARM_TASK_INTAKE_RECEIVED' \
    -e 'SWARM_TASK_INTAKE_PLAIN' -e 'SWARM_TASK_INTAKE_OFFLINE' -- "$prefix"-shared-*.json; then
    fail 'A project reader saw the private task intake, outcome, or coordinator receipt.'
  fi
  printf '%s\n' 'The private coordinator received only the selected task, recovered its original receipt, and made no project changes.'
}
