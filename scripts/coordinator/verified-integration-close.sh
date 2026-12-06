# Continue from a real reviewed export-a squash in the isolated Grok SSH scenario.

verify_open_integration_task() {
  local before=$1 after=$2
  jq -es '
    (.[0].board_revision == .[1].board_revision) and
    all(.[]; .task.id == "export-a" and .task.completion == null and .integration_completion == null)
  ' "$before" "$after" >/dev/null
}

no_integration_attention() {
  jq -es '
    all(.[]; all((.attention // .).items[]; .kind != "integration_pending" or .job.task != "export-a"))
  ' "$@" >/dev/null
}

integration_attention_item() {
  local selected_epoch=$1 board=$2
  shift 2
  jq -ce --arg pilot "$pilot_id" --arg job "$job" --arg base "$base" --arg head "$revised" \
    --arg merge "$merged" --argjson epoch "$selected_epoch" --argjson board "$board" '
    (.attention // .) | select(.member_id == $pilot) |
    [.items[] | select(.kind == "integration_pending" and .job.task == "export-a")] |
    select(length == 1) | .[0] | select(.job.job_id == $job and
      .integration == {job:$job,epoch:$epoch,base_sha:$base,head_sha:$head,merge_commit:$merge} and
      .next_action == {args:["project","complete-integrated","export-a","--job",$job,"--epoch",($epoch | tostring),
        "--expect-base",$base,"--expect-head",$head,"--expect-merge",$merge,"--at",($board | tostring)],runner_only:false}) |
    {integration,next_action}
  ' "$@"
}

capture_integration_attention() {
  local prefix=$1 selected_epoch=$2 board command
  forge_json audit >"$prefix-attention-forge-before.json"
  SWARM_FIXTURE_FORGE_ACTOR= project "$owner" task export-a >"$prefix-before.json"
  board=$(jq -er '.board_revision | numbers' "$prefix-before.json")
  SWARM_FIXTURE_FORGE_ACTOR= project "$owner" attention >"$prefix-attention.json"
  SWARM_FIXTURE_FORGE_ACTOR= project "$reviewer" attention >"$prefix-reviewer-attention.json"
  no_integration_attention "$prefix-reviewer-attention.json"
  integration_attention_item "$selected_epoch" "$board" "$prefix-before.json" >"$prefix-task-action.json"
  integration_attention_item "$selected_epoch" "$board" "$prefix-attention.json" >"$prefix-action.json"
  cmp "$prefix-task-action.json" "$prefix-action.json"
  jq -er '.next_action.args[1:][]' "$prefix-action.json" >"$prefix-action-args.txt"
  command=$(jq -er '.next_action.args | join(" ")' "$prefix-action.json")
  SWARM_FIXTURE_FORGE_ACTOR= SWARM_FIXTURE_PROJECT_TEXT=1 project "$owner" attention >"$prefix-attention.txt"
  grep -Fq -- "Use \`tokn-coordinator $command\`" "$prefix-attention.txt"
  forge_json audit >"$prefix-attention-forge-after.json"
  jq -es '.[0].request_count == .[1].request_count and .[0].writes == .[1].writes' \
    "$prefix-attention-forge-before.json" "$prefix-attention-forge-after.json" >/dev/null
}

reject_open_task_integration() {
  local prefix="$evidence_dir/integration-close-open" board selected_epoch
  selected_epoch=$(jq -er .shared.epoch "$evidence_dir/passing-review.json")
  SWARM_FIXTURE_FORGE_ACTOR= project "$owner" task export-a >"$prefix-before.json"
  SWARM_FIXTURE_FORGE_ACTOR= project "$owner" attention >"$prefix-attention.json"
  no_integration_attention "$prefix-before.json" "$prefix-attention.json"
  board=$(jq -er .board_revision "$prefix-before.json")
  if [[ $workspace_integration_close == 1 ]]; then
    workspace_integration_call "$owner" '' snapshot >"$prefix-workspace.json"
    jq -e 'all(.attention[]; .kind != "integration_pending" or .task != "export-a")' "$prefix-workspace.json" >/dev/null
    reject integration-close-open.log '^Error: "integration_changed"$' \
      workspace_integration_run "$owner" '' "$selected_epoch" "$revised" "$revised" "$board"
  else
    reject integration-close-open.log 'The shared PR has yet to confirm this merge commit and head' \
      as_pilot complete-integrated export-a \
      --job "$job" --epoch "$selected_epoch" --expect-base "$base" --expect-head "$revised" \
      --expect-merge "$revised" --at "$board"
  fi
  as_shared_observer task export-a >"$prefix-after.json"
  verify_open_integration_task "$prefix-before.json" "$prefix-after.json"
}

reject_wrong_integration_parent() {
  local prefix="$evidence_dir/integration-close-wrong-parent" board selected_epoch arg
  local -a selected=()
  selected_epoch=$(jq -er .shared.epoch "$evidence_dir/passing-review.json")
  as_reviewer review "$job" --expect-head "$revised" >"$prefix-merged.json"
  jq -e --arg merge "$merged" '.shared.evidence | .merged and (.open | not) and .merge_commit == $merge' \
    "$prefix-merged.json" >/dev/null
  capture_integration_attention "$prefix" "$selected_epoch"
  board=$(jq -er .board_revision "$prefix-before.json")
  while IFS= read -r arg; do selected+=("$arg"); done <"$prefix-action-args.txt"
  forge_json audit >"$prefix-forge-before.json"
  if [[ $workspace_integration_close == 1 ]]; then
    verify_workspace_integration_attention "$prefix" "$selected_epoch" "$board"
    reject integration-close-wrong-parent.log '^Error: "integration_wrong_parent"$' \
      workspace_integration_run "$owner" pilot "$selected_epoch" "$revised" "$merged" "$board"
    verify_workspace_integration_attention "$prefix-after-rejection" "$selected_epoch" "$board"
  else
    reject integration-close-wrong-parent.log 'reviewed base' as_pilot "${selected[@]}"
    grep -Fq "GitHub merged as $merged on parent $moved_base; the reviewed base was $base" "$prefix.log"
  fi
  SWARM_FIXTURE_FORGE_ACTOR= project "$owner" task export-a >"$prefix-after.json"
  verify_open_integration_task "$prefix-before.json" "$prefix-after.json"
  integration_attention_item "$selected_epoch" "$board" "$prefix-after.json" >"$prefix-action-after.json"
  cmp "$prefix-action.json" "$prefix-action-after.json"
  forge_json audit >"$prefix-forge-after.json"
  jq -es --arg merge "$merged" '
    .[0] as $before | .[1] | .writes == $before.writes and
    .git_commit_reads[($before.git_commit_reads | length):] == [{actor:"pilot",sha:$merge,status:200}]
  ' "$prefix-forge-before.json" "$prefix-forge-after.json" >/dev/null
  printf '%s\n' 'The assignee followed the attention action for the wrong-parent squash. Verification failed and the action stayed visible through SSH.'
}

record_integration_close_views() {
  local phase=$1 cursor=$2 board=$3 prefix="$evidence_dir/integration-close"
  as_shared_observer task export-a >"$prefix-$phase-task.json"
  as_shared_observer timeline export-a --after "$cursor" >"$prefix-$phase-timeline.json"
  jq -es --arg job "$job" --arg head "$revised" --arg merge "$merged" --argjson board "$board" '
    .[0] as $completion | .[1] as $task | .[2] as $timeline |
    $task.board_revision == ($board + 1) and $task.task.completion.by == "pilot" and
    $task.integration_completion == $completion and
    any($task.jobs[]; .id == $job and .target.branch == "export-a" and .observation.head == $head) and
    any($task.reviews[]; .job == $job and .link == $completion.link and
      (.evidence | .merged and .head_sha == $head and .merge_commit == $merge)) and
    $timeline.history_gap == false and
    [$timeline.events[] | select(.kind == "task_integration_completed") | .completion] == [$completion]
  ' "$prefix.json" "$prefix-$phase-task.json" "$prefix-$phase-timeline.json" >/dev/null
  verify_task_view_redaction "$prefix-$phase-task.json"
  verify_task_view_redaction "$prefix-$phase-timeline.json"
  SWARM_FIXTURE_FORGE_ACTOR= project "$owner" attention >"$prefix-$phase-attention.json"
  no_integration_attention "$prefix-$phase-attention.json"
}

complete_verified_integration() {
  local prefix="$evidence_dir/integration-close" selected_epoch board cursor advanced arg git_reads=1
  local -a selected=()
  selected_epoch=$(jq -er .shared.epoch "$evidence_dir/passing-review.json")
  capture_integration_attention "$prefix" "$selected_epoch"
  board=$(jq -er .board_revision "$prefix-before.json")
  cursor=$(as_shared_observer timeline export-a | jq -er .through_revision)
  while IFS= read -r arg; do selected+=("$arg"); done <"$prefix-action-args.txt"
  reject integration-close-wrong-member.log 'Only the current task assignee can record verified integration' \
    as_reviewer "${selected[@]}"
  reject integration-close-wrong-job.log 'The selected job does not belong to this task' \
    as_pilot complete-integrated export-a \
    --job "$other_job" --epoch "$selected_epoch" --expect-base "$base" --expect-head "$revised" \
    --expect-merge "$merged" --at "$board"
  reject integration-close-wrong-pin.log 'The shared PR has yet to confirm this merge commit and head' \
    as_pilot complete-integrated export-a \
    --job "$job" --epoch "$epoch" --expect-base "$base" --expect-head "$old" \
    --expect-merge "$merged" --at "$board"
  reject integration-close-wrong-merge.log 'The shared PR has yet to confirm this merge commit and head' \
    as_pilot complete-integrated export-a \
    --job "$job" --epoch "$selected_epoch" --expect-base "$base" --expect-head "$revised" \
    --expect-merge "$revised" --at "$board"
  as_shared_observer task export-a >"$prefix-after-denial.json"
  verify_open_integration_task "$prefix-before.json" "$prefix-after-denial.json"
  if [[ $workspace_integration_close == 1 ]]; then
    verify_workspace_integration_guards "$prefix" "$selected_epoch" "$board"
    capture_integration_attention "$prefix" "$selected_epoch"
    board=$(jq -er .board_revision "$prefix-before.json")
    git_reads=2
  fi

  # Simulate another contributor advancing the bare remote. The pilot keeps the verified local base.
  advanced=$(bare_git -c user.name='Swarm Fixture' -c user.email=swarm-fixture@example.invalid \
    -c commit.gpgsign=false commit-tree "$merged^{tree}" -p "$merged" -m 'Advance the remote base after squash')
  bare_git update-ref refs/heads/dev "$advanced" "$merged"
  test "$(bare_git rev-list --parents -n 1 refs/heads/dev)" = "$advanced $merged"
  test "$(bare_git rev-list --parents -n 1 "$merged")" = "$merged $base"
  test "$(worker_git rev-parse refs/heads/dev)" = "$merged"
  jq -n --arg live "$advanced" --arg merge "$merged" --arg parent "$base" \
    '{remote_base:$live, merge_commit:$merge, merge_parent:$parent}' >"$prefix-git.json"

  forge_json audit >"$prefix-forge-before.json"
  if [[ $workspace_integration_close == 1 ]]; then
    complete_workspace_integration "$prefix" "$selected_epoch" "$board"
    record_workspace_integration_completion "$prefix" published "$board"
  else
    as_pilot "${selected[@]}" >"$prefix.json"
  fi
  jq -e --arg pilot "$pilot_id" --arg job "$job" --arg base "$base" --arg head "$revised" --arg merge "$merged" \
    --argjson epoch "$selected_epoch" '
    . == {task:"export-a",completed_by:$pilot,completed_by_name:"pilot",
      link:{repository_id:8675309,repository:"fixture-owner/swarm-reviews",number:7,base_branch:"dev",head_branch:"export-a"},
      integration:{job:$job,epoch:$epoch,base_sha:$base,head_sha:$head,merge_commit:$merge}}
  ' "$prefix.json" >/dev/null
  record_integration_close_views published "$cursor" "$board"
  forge_json audit >"$prefix-forge-after.json"
  jq -es --arg merge "$merged" --argjson git_reads "$git_reads" '
    .[0] as $before | .[1] | .writes == $before.writes and
    any(.reads[($before.reads | length):][]; .actor == "pilot" and .endpoint == "repos/fixture-owner/swarm-reviews/pulls/7") and
    .git_commit_reads[($before.git_commit_reads | length):] == [range($git_reads) | {actor:"pilot",sha:$merge,status:200}]
  ' "$prefix-forge-before.json" "$prefix-forge-after.json" >/dev/null

  if [[ $workspace_integration_close == 1 ]]; then
    stop_swarm_ssh_tunnel "$reviewer" project
  fi
  stop_project
  serve
  if [[ $workspace_integration_close == 1 ]]; then
    start_swarm_ssh_tunnel "$reviewer" project
    record_workspace_integration_completion "$prefix" restarted "$board"
  fi
  record_integration_close_views restarted "$cursor" "$board"
  if [[ $workspace_integration_close == 1 ]]; then
    replay_workspace_integration "$prefix"
  else
    SWARM_FIXTURE_FORGE_ACTOR= project "$owner" "${selected[@]}" >"$prefix-replay.json"
    jq -es '.[0] == .[1]' "$prefix.json" "$prefix-replay.json" >/dev/null
  fi
  record_integration_close_views replayed "$cursor" "$board"
  docker exec "$owner" test ! -e /tmp/swarm-forge-without-actor
  docker exec "$observer" test ! -e /tmp/swarm-forge-without-actor
  forge_json audit >"$prefix-forge-replay.json"
  jq -es '.[0].request_count == .[1].request_count and .[0].writes == .[1].writes' \
    "$prefix-forge-after.json" "$prefix-forge-replay.json" >/dev/null
  printf '%s\n' 'The assignee closed the exact squash from attention after remote dev advanced. Replay over SSH kept one completion and used no forge calls.'
}
