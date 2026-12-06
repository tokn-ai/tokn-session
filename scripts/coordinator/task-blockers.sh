# Run before dispatch so activity revisions belong to this fixture.

reject_blocker_action() {
  local label=$1 reason=$2
  shift 2
  if project "$@" >"$evidence_dir/blocker-$label.log" 2>&1; then
    fail "The blocker fixture expected $label to be rejected."
  fi
  grep -Eiq -- "$reason" "$evidence_dir/blocker-$label.log"
}

verify_blocker_attention() {
  local view=$1 record=$2 task=$3
  jq -e --slurpfile blocker "$record" --arg task "$task" '
    [.items[] | select(.kind == "task_blocker" and .blocker.id == $blocker[0].id)] |
    length == 1 and (.[0] | .blocker == $blocker[0] and .job == null and .pull_request == null and
      .next_action == {args:["project","task",$task],runner_only:false})
  ' "$view" >/dev/null
}

replay_blockers_after_observer_outage() {
  local task=$1 prefix="$evidence_dir/ssh-blocker-timeline" cursor id after
  local report_note='The fixture schema is temporarily unavailable again.'
  local resolution_note='The fixture schema is available to the reviewer.'
  source "$scenario_dir/timeline-replay.sh"
  cursor=$(capture_observer_timeline_cursor "$prefix" "$task")
  id=$(new_id)
  local -a report=(blocker report "$task" --id "$id" --note "$report_note")
  local -a resolve=(blocker resolve "$id" --note "$resolution_note")

  disconnect_observer_timeline "$prefix" "$task" "$cursor"
  project "$owner" "${report[@]}" >"$prefix-report.json"
  stop_project
  serve
  project "$reviewer" "${resolve[@]}" >"$prefix-resolution.json"
  project "$owner" "${report[@]}" >"$prefix-report-replay.json"
  project "$reviewer" "${resolve[@]}" >"$prefix-resolution-replay.json"
  cmp "$prefix-resolution.json" "$prefix-report-replay.json"
  cmp "$prefix-resolution.json" "$prefix-resolution-replay.json"
  start_swarm_ssh_tunnel "$observer" project

  wait_for 'the observer replays the blocker timeline' 20 0.25 \
    read_observer_timeline "$prefix-replay.json" "$task" --after "$cursor"
  verify_observer_timeline_window "$prefix-replay.json" "$prefix-before.json" "$task" "$cursor"
  jq -e --slurpfile report "$prefix-report.json" --slurpfile resolution "$prefix-resolution.json" \
    --arg id "$id" --arg pilot "$pilot_id" --arg reviewer "$reviewer_id" '
    $report[0].id == $id and $report[0].reported_by == $pilot and $report[0].resolution == null and
    $resolution[0].id == $id and $resolution[0].resolution.by == $reviewer and
    ([.events[] | {kind, reported_by, blocker}] == [
      {kind:"blocker_reported", reported_by:$pilot, blocker:$id},
      {kind:"blocker_resolved", reported_by:$reviewer, blocker:$id}])
  ' "$prefix-replay.json" >/dev/null
  after=$(jq -er '.through_revision' "$prefix-replay.json")
  wait_for 'the observer continues from the replayed blocker cursor' 20 0.25 \
    read_observer_timeline "$prefix-current.json" "$task" --after "$after"
  verify_observer_timeline_window "$prefix-current.json" "$prefix-before.json" "$task" "$after"
  wait_for 'the observer reads the sibling task timeline' 20 0.25 \
    read_observer_timeline "$prefix-sibling.json" export-b --after "$cursor"
  verify_observer_timeline_window "$prefix-sibling.json" "$prefix-before.json" export-b "$cursor"
  jq -es 'all(.[]; .events == [])' "$prefix-current.json" "$prefix-sibling.json" >/dev/null
  verify_shared_timeline_redaction "$prefix-replay.json" "$prefix-current.json" "$prefix-sibling.json"
  if grep -Fq -e "$report_note" -e "$resolution_note" -- "$prefix-replay.json"; then
    fail 'The blocker timeline exposed the full report or resolution note.'
  fi
  printf '%s\n' 'The SSH observer replayed the exact blocker report and resolution across a host restart.'
}

run_task_blockers() {
  local task=fixture-blocker id phase
  local report_note='Waiting for the fixture export schema.'
  local resolution_note='Verified the fixture export schema.'
  local prefix="$evidence_dir/task-blocker"
  id=$(new_id)
  local -a report=(blocker report "$task" --id "$id" --note "$report_note")
  local -a resolve=(blocker resolve "$id" --note "$resolution_note")

  project "$owner" add "$task" --assignee pilot --prompt 'Check the fixture export schema.' >/dev/null
  project "$observer" status >"$prefix-before.json"
  jq -e --arg task "$task" '
    .jobs == [] and any(.tasks[]; .id == $task and .assignee == "pilot")
  ' "$prefix-before.json" >/dev/null
  project "$owner" "${report[@]}" >"$prefix-reported.json"
  jq -e --arg id "$id" --arg task "$task" --arg author "$pilot_id" --arg note "$report_note" '
    .id == $id and .task == $task and .note == $note and .reported_by == $author and .reporter == "pilot" and
      (.reported_at | type == "number") and .resolution == null
  ' "$prefix-reported.json" >/dev/null
  project "$observer" status >"$prefix-active.json"
  jq -es --slurpfile blocker "$prefix-reported.json" '
    .[0] as $before | .[1] |
    .project_id == $before.project_id and .board_revision == $before.board_revision and
      .revision == $before.revision + 1 and .jobs == [] and .blockers == $blocker
  ' "$prefix-before.json" "$prefix-active.json" >/dev/null

  project "$reviewer" attention >"$prefix-reviewer-attention.json"
  project "$observer" attention >"$prefix-observer-attention.json"
  for phase in reviewer observer; do
    verify_blocker_attention "$prefix-$phase-attention.json" "$prefix-reported.json" "$task"
  done
  project "$reviewer" task "$task" >"$prefix-active-task.json"
  jq -e --arg task "$task" --arg member "$reviewer_id" --slurpfile blocker "$prefix-reported.json" '
    .member_id == $member and (.task | .id == $task and .assignee == "pilot") and .jobs == [] and .blockers == $blocker
  ' "$prefix-active-task.json" >/dev/null
  jq '.attention' "$prefix-active-task.json" >"$prefix-active-task-attention.json"
  verify_blocker_attention "$prefix-active-task-attention.json" "$prefix-reported.json" "$task"

  project "$owner" "${report[@]}" >"$prefix-replay.json"
  jq -es 'length == 2 and .[0] == .[1]' "$prefix-reported.json" "$prefix-replay.json" >/dev/null
  reject_blocker_action changed-intent 'already|different|conflict' "$owner" blocker report "$task" --id "$id" \
    --note 'A different fixture obstacle.'
  reject_blocker_action pre-handoff-resolution 'not available to this member|forbidden' "$reviewer" "${resolve[@]}"
  project "$observer" status >"$prefix-after-rejected.json"
  cmp "$prefix-active.json" "$prefix-after-rejected.json"

  project "$owner" handoff "$task" --to reviewer --note 'Continue the fixture schema check.' >/dev/null
  stop_project
  serve
  project "$reviewer" task "$task" >"$prefix-after-restart.json"
  jq -es --arg task "$task" --arg member "$reviewer_id" --slurpfile blocker "$prefix-reported.json" '
    .[0] as $before | .[1] |
    .project_id == $before.project_id and .member_id == $member and
      .revision == $before.revision + 1 and .board_revision == $before.board_revision + 1 and
      (.task | .id == $task and .assignee == "reviewer" and any(.handoffs[]; .from == "pilot" and .to == "reviewer")) and
      .jobs == [] and .blockers == $blocker
  ' "$prefix-active-task.json" "$prefix-after-restart.json" >/dev/null
  jq '.attention' "$prefix-after-restart.json" >"$prefix-restarted-attention.json"
  verify_blocker_attention "$prefix-restarted-attention.json" "$prefix-reported.json" "$task"
  reject_blocker_action witness-resolution 'not available to this member|forbidden' "$observer" "${resolve[@]}"

  project "$reviewer" "${resolve[@]}" >"$prefix-resolved.json"
  jq -e --arg member "$reviewer_id" --arg note "$resolution_note" --slurpfile blocker "$prefix-reported.json" '
    (del(.resolution) == ($blocker[0] | del(.resolution))) and
      (.reported_at as $report | .resolution |
        .by == $member and .resolver == "reviewer" and .note == $note and .resolved_at >= $report)
  ' "$prefix-resolved.json" >/dev/null
  project "$observer" task "$task" >"$prefix-history.json"
  project "$owner" status >"$prefix-after.json"
  project "$observer" attention >"$prefix-cleared-attention.json"
  jq -es --arg task "$task" --arg id "$id" --slurpfile blocker "$prefix-resolved.json" '
    .[0] as $before | .[1] |
    .revision == $before.revision + 1 and .board_revision == $before.board_revision and
      .task.id == $task and .jobs == [] and .blockers == $blocker and
      all(.attention.items[]; .blocker.id != $id)
  ' "$prefix-after-restart.json" "$prefix-history.json" >/dev/null
  jq -e --slurpfile blocker "$prefix-resolved.json" '.jobs == [] and .blockers == $blocker' "$prefix-after.json" >/dev/null
  jq -e --arg id "$id" 'all(.items[]; .blocker.id != $id)' "$prefix-cleared-attention.json" >/dev/null
  printf '%s\n' 'Teammates saw a blocker with no worker. It survived handoff and host restart, and the new assignee resolved it.'
  if [[ $transport_mode == ssh ]]; then
    replay_blockers_after_observer_outage "$task"
  fi
}
