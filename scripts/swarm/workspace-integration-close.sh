# Exercise the Viewer's retained review selection and saved completion using the Grok SSH fixture.

workspace_integration_call() {
  local client=$1 actor=$2
  shift 2
  docker exec -i "${provider_env[@]}" --env "SWARM_FIXTURE_FORGE_ACTOR=$actor" "$client" timeout 45 \
    /fixture/out/swarm-workspace-integration-close --profile-dir /tmp/swarm-profile "$@"
}

workspace_integration_run() {
  local client=$1 actor=$2 selected_epoch=$3 head=$4 merge=$5 board=$6
  shift 6
  workspace_integration_call "$client" "$actor" run --task export-a --job "$job" --board-revision "$board" \
    --epoch "$selected_epoch" --base-sha "$base" --head-sha "$head" --merge-commit "$merge" "$@"
}

workspace_integration_previewed() {
  jq -e '.request.request_id | strings' "$1" >/dev/null 2>&1
}

verify_workspace_integration_attention() {
  local prefix=$1 selected_epoch=$2 board=$3
  workspace_integration_call "$owner" '' snapshot >"$prefix-workspace-pilot-before.json"
  workspace_integration_call "$reviewer" '' snapshot >"$prefix-workspace-reviewer-before.json"
  jq -es --arg pilot "$pilot_id" --arg reviewer_id "$reviewer_id" --arg job "$job" --arg base "$base" --arg head "$revised" \
    --arg merge "$merged" --argjson epoch "$selected_epoch" --argjson board "$board" '
    .[0] as $owner | .[1] as $reviewer |
    $owner.member_id == $pilot and $reviewer.member_id == $reviewer_id and
    all(.[]; .project_id == $owner.project_id and .board_revision == $board and
      any(.tasks[]; .id == "export-a" and .assignee == "pilot" and .completed == false) and
      all(.integration_completions[]; .task != "export-a")) and
    ([$owner.attention[] | select(.kind == "integration_pending" and .task == "export-a") | .integration] ==
      [{job:$job,epoch:$epoch,base_sha:$base,head_sha:$head,merge_commit:$merge}]) and
    all($reviewer.attention[]; .kind != "integration_pending" or .task != "export-a")
  ' "$prefix-workspace-pilot-before.json" "$prefix-workspace-reviewer-before.json" >/dev/null
}

verify_workspace_integration_guards() {
  local prefix=$1 selected_epoch=$2 board=$3
  local gate="/tmp/swarm-closure-preview-$(new_id)" pending result=0
  forge_json audit >"$prefix-workspace-guard-forge-before.json"
  verify_workspace_integration_attention "$prefix" "$selected_epoch" "$board"
  reject workspace-integration-non-assignee.log '^Error: "integration_not_assignee"$' \
    workspace_integration_run "$reviewer" '' "$selected_epoch" "$revised" "$merged" "$board"
  reject workspace-integration-wrong-pin.log '^Error: "integration_changed"$' \
    workspace_integration_run "$owner" '' "$epoch" "$old" "$merged" "$board"
  forge_json audit >"$prefix-workspace-guard-forge-after.json"
  jq -es 'map({request_count,writes}) | .[0] == .[1]' \
    "$prefix-workspace-guard-forge-before.json" "$prefix-workspace-guard-forge-after.json" >/dev/null

  docker exec "$owner" sh -eu -c 'umask 077; mkdir "$1"' sh "$gate"
  workspace_integration_run "$owner" pilot "$selected_epoch" "$revised" "$merged" "$board" --confirm-file "$gate/confirm" \
    >"$prefix-workspace-stale.jsonl" 2>"$prefix-workspace-stale.log" &
  pending=$!
  wait_for 'the pinned Viewer integration preview' 100 0.25 workspace_integration_previewed "$prefix-workspace-stale.jsonl"
  jq -e --argjson board "$board" '.request.selection.board_revision == $board' "$prefix-workspace-stale.jsonl" >/dev/null
  forge_json audit >"$prefix-workspace-stale-forge-before.json"
  as_pilot add fixture-viewer-board-change --assignee pilot --prompt 'Advance the isolated board during integration confirmation.' >/dev/null
  docker exec "$owner" touch "$gate/confirm"
  wait "$pending" || result=$?
  docker exec "$owner" rm -r -- "$gate"
  test "$result" -eq 1
  grep -Fxq 'Error: "integration_changed"' "$prefix-workspace-stale.log"
  jq -es 'length == 1' "$prefix-workspace-stale.jsonl" >/dev/null
  forge_json audit >"$prefix-workspace-stale-forge-after.json"
  jq -es 'map({request_count,writes}) | .[0] == .[1]' \
    "$prefix-workspace-stale-forge-before.json" "$prefix-workspace-stale-forge-after.json" >/dev/null
  workspace_integration_call "$owner" '' snapshot >"$prefix-workspace-stale-after.json"
  jq -e --argjson board "$((board + 1))" '
    .board_revision == $board and any(.tasks[]; .id == "export-a" and .completed == false) and
    all(.integration_completions[]; .task != "export-a")
  ' "$prefix-workspace-stale-after.json" >/dev/null
  printf '%s\n' 'Only the current assignee could preview the retained integration, and a board change invalidated an open confirmation.'
}

complete_workspace_integration() {
  local prefix=$1 selected_epoch=$2 board=$3
  test "$(worker_git rev-list --parents -n 1 "$old")" = "$old $base"
  test "$(worker_git rev-list --parents -n 1 "$revised")" = "$revised $old"
  workspace_integration_run "$owner" pilot "$selected_epoch" "$revised" "$merged" "$board" \
    >"$prefix-workspace-run.jsonl"
  jq -es --arg pilot "$pilot_id" --arg job "$job" --arg base "$base" --arg old "$old" --arg head "$revised" --arg merge "$merged" \
    --argjson board "$board" --argjson epoch "$selected_epoch" '
    .[0] as $preview | .[1] as $completion |
    $preview.request.selection as $selection |
    length == 2 and ($preview.request.request_id | test("^[0-9a-f-]{36}$")) and
    $selection == {task:"export-a",board_revision:$board,
      pin:{job:$job,epoch:$epoch,base_sha:$base,head_sha:$head,merge_commit:$merge},
      link:{repository:"fixture-owner/swarm-reviews",number:7,base_branch:"dev",head_branch:"export-a"}} and
    ($preview.worktree | .owner == $pilot and .provider == "grok" and .observed_head == $head and .status == "clean" and
      (.target | .repository == $selection.link.repository and .branch == $selection.link.head_branch and
        .head == $old and .base_ref == "refs/heads/dev" and .base_head == $base and .dirty == false)) and
    $completion == {task:"export-a",completed_by:$pilot,completed_by_name:"pilot",link:$selection.link,integration:$selection.pin}
  ' "$prefix-workspace-run.jsonl" >/dev/null
  verify_task_view_redaction "$prefix-workspace-run.jsonl"
  jq -ces '.[0].request' "$prefix-workspace-run.jsonl" >"$prefix-workspace-request.json"
  jq -ces '.[1]' "$prefix-workspace-run.jsonl" >"$prefix-workspace-result.json"
  as_shared_observer task export-a | jq -ce .integration_completion >"$prefix.json"
  jq -es '(.[0] | del(.link.repository_id)) == .[1]' "$prefix.json" "$prefix-workspace-result.json" >/dev/null
}

record_workspace_integration_completion() {
  local prefix=$1 phase=$2 board=$3 name client member request
  request=$(jq -er .request_id "$prefix-workspace-request.json")
  for name in pilot reviewer; do
    if [[ $name == pilot ]]; then client=$owner; member=$pilot_id; else client=$reviewer; member=$reviewer_id; fi
    workspace_integration_call "$client" '' snapshot >"$prefix-workspace-$phase-$name.json"
    workspace_integration_call "$client" '' status <"$prefix-workspace-request.json" >"$prefix-workspace-$phase-$name-status.json"
    jq -es --arg member "$member" --arg job "$job" --arg head "$revised" --arg base "$base" --arg old "$old" \
      --arg pilot "$pilot_id" --argjson board "$((board + 1))" '
      .[0] as $snapshot | .[1] as $completion |
      .[2] == $completion and $snapshot.member_id == $member and $snapshot.board_revision == $board and
      [$snapshot.integration_completions[] | select(.task == "export-a")] == [$completion] and
      any($snapshot.tasks[]; .id == "export-a" and .assignee == "pilot" and .completed) and
      all($snapshot.attention[]; .kind != "integration_pending" or .task != "export-a") and
      any($snapshot.jobs[]; .id == $job and .task == "export-a" and .owner == $pilot and
        (.target | .branch == "export-a" and .head == $old and .base_head == $base) and .observation.has_session and
        .observation.head == $head)
    ' "$prefix-workspace-$phase-$name.json" "$prefix-workspace-result.json" "$prefix-workspace-$phase-$name-status.json" >/dev/null
    verify_task_view_redaction "$prefix-workspace-$phase-$name.json"
    if grep -Fq -- "$request" "$prefix-workspace-$phase-$name.json"; then
      fail 'Shared Viewer state exposed the private integration confirmation request.'
    fi
  done
}

replay_workspace_integration() {
  local prefix=$1
  reject workspace-integration-non-assignee-replay.log '^Error: "integration_not_assignee"$' \
    workspace_integration_call "$reviewer" '' replay <"$prefix-workspace-request.json"
  workspace_integration_call "$owner" '' replay <"$prefix-workspace-request.json" >"$prefix-workspace-replay.json"
  jq -es '.[0] == .[1]' "$prefix-workspace-result.json" "$prefix-workspace-replay.json" >/dev/null
}
