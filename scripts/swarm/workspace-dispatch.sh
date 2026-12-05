# Exercise dispatch through the desktop workspace API on separate SSH clients.

workspace_dispatch_call() {
  local client=$1
  shift
  local -a args=(/fixture/out/swarm-workspace-dispatch --profile-dir /tmp/swarm-profile --state-dir /tmp/swarm-service)
  if [[ -n ${SWARM_FIXTURE_WORKSPACE_DISPATCH_PID_FILE:-} ]]; then
    args=(sh -eu -c 'printf "%s\n" "$$" >"$1"; shift; exec "$@"' sh "$SWARM_FIXTURE_WORKSPACE_DISPATCH_PID_FILE" "${args[@]}")
  fi
  docker exec -i "${provider_env[@]}" "$client" "${args[@]}" "$@"
}

workspace_dispatch_audit() {
  docker exec "$owner" /fixture/out/bun -e '
    const response = await fetch("http://127.0.0.1:7670/dispatch-recovery-audit/" + process.argv[1]);
    if (!response.ok) process.exit(1);
    console.log(await response.text());
  ' "$marker"
}

workspace_dispatch_unlaunched() {
  workspace_dispatch_call "$observer" snapshot | jq -e --arg task "$task" 'all(.jobs[]; .task != $task)' >/dev/null
  workspace_dispatch_audit | jq -e '.turns == 0' >/dev/null
}

workspace_dispatch_preview_ready() {
  jq -e --arg task "$task" 'select(.task == $task) | .request_id | strings' "$1" >/dev/null 2>&1
}

workspace_dispatch_rejected() {
  local call=$1 label=$2 gate=$3 expected=$4 result=0
  docker exec "$reviewer" touch "$gate"
  wait "$call" || result=$?
  if (( result == 0 )); then
    fail "The workspace accepted $label."
  fi
  grep -Eq -- "$expected" "$prefix-$label.log"
  test "$(jq -s 'length' "$prefix-$label.jsonl")" -eq 1
  workspace_dispatch_unlaunched
}

workspace_dispatch_worker_status() {
  workspace_dispatch_call "$reviewer" status "$task" --request-id "$request" >"$prefix-status.json" &&
    jq -e --arg task "$task" --arg request "$request" '
      .task == $task and .request_id == $request and .job == $request and .project == "admitted" and
      .worker == "confirmed" and .approval_saved == true
    ' "$prefix-status.json" >/dev/null
}

workspace_dispatch_observed() {
  local state=$1 output=$2
  workspace_dispatch_call "$observer" snapshot >"$output" &&
    jq -e --arg task "$task" --arg request "$request" --arg owner "$reviewer_id" --arg base "$base" --arg state "$state" '
      [.jobs[] | select(.task == $task)] as $jobs |
      ($jobs | length) == 1 and
      ($jobs[0] | .id == $request and .owner == $owner and .provider == "grok" and
        (.observation | .status == "idle" and .has_session and .worktree == $state and .head == $base))
    ' "$output" >/dev/null
}

run_workspace_dispatch() {
  local task=workspace-dispatch repository=fixture-owner/swarm-desktop-dispatch
  local checkout=/tmp/swarm-workspace-dispatch-checkout primary=/tmp/swarm-workspace-dispatch-source
  local prefix="$evidence_dir/workspace-dispatch" executable=/fixture/out/swarm-workspace-dispatch
  local marker gate project_id witness_id base tree moved prepare_request fingerprint preparation board old_brief
  local call request daemon_gate record pid_file identity result cursor native daemon_id session_key
  marker=$(new_id)
  gate="/tmp/swarm-workspace-dispatch-$marker"
  docker exec "$reviewer" sh -eu -c '
    umask 077
    mkdir "$1"
    git init -q -b dev "$2"
    git -C "$2" -c user.name="Swarm Fixture" -c user.email=swarm-fixture@example.invalid \
      -c commit.gpgsign=false -c core.hooksPath=/dev/null commit -q --allow-empty -m "Seed workspace dispatch"
    git -C "$2" remote add origin "https://github.com/$3.git"
  ' sh "$gate" "$primary" "$repository"
  base=$(docker exec "$reviewer" git -C "$primary" rev-parse HEAD)
  project "$owner" add "$task" --assignee reviewer --prompt "DOCKER_DISPATCH_RECOVERY $marker" >/dev/null
  local -a prepare=(prepare-worktree "$task" --from "$primary" --destination "$checkout" --base dev --branch "$task" --remote origin)
  project "$reviewer" "${prepare[@]}" --preview >"$prefix-prepare.json"
  prepare_request=$(jq -er .request_id "$prefix-prepare.json")
  board=$(jq -er .board_revision "$prefix-prepare.json")
  fingerprint=$(jq -er .target_fingerprint "$prefix-prepare.json")
  project "$reviewer" "${prepare[@]}" --at "$board" --request-id "$prepare_request" --expect-target "$fingerprint" >/dev/null
  project "$reviewer" share-prepared-worktree "$task" --request-id "$prepare_request" >"$prefix-published.json"
  preparation=$(jq -er .revision "$prefix-published.json")
  workspace_dispatch_call "$observer" snapshot >"$prefix-witness-before.json"
  project_id=$(jq -er .project_id "$prefix-witness-before.json")
  witness_id=$(jq -er .member_id "$prefix-witness-before.json")
  test "$witness_id" != "$reviewer_id"
  jq -e --arg task "$task" --arg owner "$reviewer_id" --argjson revision "$preparation" '
    any(.prepared_worktrees[]; .task == $task and .owner == $owner and .revision == $revision and .linked_job == null) and
    all(.jobs[]; .task != $task)
  ' "$prefix-witness-before.json" >/dev/null
  local -a selected=("$task" --board-revision "$board" --worktree "$checkout" --base dev --remote origin)
  if workspace_dispatch_call "$observer" preview "${selected[@]}" >"$prefix-witness-preview.json" 2>"$prefix-witness-preview.log"; then
    fail 'A teammate previewed a launch for a task assigned to somebody else.'
  fi
  test ! -s "$prefix-witness-preview.json"
  grep -Fxq 'Error: "dispatch_unassigned"' "$prefix-witness-preview.log"

  workspace_dispatch_call "$reviewer" launch "${selected[@]}" --confirm-file "$gate/stale-base" </dev/null \
    >"$prefix-stale-base.jsonl" 2>"$prefix-stale-base.log" &
  call=$!
  wait_for 'the local workspace dispatch preview' 80 0.25 workspace_dispatch_preview_ready "$prefix-stale-base.jsonl"
  tree=$(docker exec "$reviewer" git -C "$checkout" rev-parse 'HEAD^{tree}')
  moved=$(docker exec "$reviewer" git -C "$checkout" -c user.name="Swarm Fixture" -c user.email=swarm-fixture@example.invalid \
    -c commit.gpgsign=false commit-tree "$tree" -p "$base" -m "Move only the previewed base")
  docker exec "$reviewer" git -C "$checkout" update-ref refs/heads/dev "$moved" "$base"
  workspace_dispatch_rejected "$call" stale-base "$gate/stale-base" '^Error: "dispatch_changed"$'
  docker exec "$reviewer" git -C "$checkout" update-ref refs/heads/dev "$base" "$moved"

  workspace_dispatch_call "$reviewer" launch "${selected[@]}" --confirm-file "$gate/stale-board" </dev/null \
    >"$prefix-stale-board.jsonl" 2>"$prefix-stale-board.log" &
  call=$!
  wait_for 'the second workspace dispatch preview' 80 0.25 workspace_dispatch_preview_ready "$prefix-stale-board.jsonl"
  old_brief=$(jq -er .brief "$prefix-witness-before.json")
  project "$owner" brief --text 'Change the board after the workspace preview' >/dev/null
  workspace_dispatch_rejected "$call" stale-board "$gate/stale-board" '^Error: "dispatch_changed"$'
  project "$owner" brief --text "$old_brief" >/dev/null
  board=$(workspace_dispatch_call "$reviewer" snapshot | jq -er .board_revision)

  local -a launch=(launch "$task" --board-revision "$board" --prepared-revision "$preparation" --confirm-file "$gate/confirm")
  pid_file="$gate/fixture.pid"
  SWARM_FIXTURE_WORKSPACE_DISPATCH_PID_FILE=$pid_file workspace_dispatch_call "$reviewer" "${launch[@]}" </dev/null \
    >"$prefix-launch.jsonl" 2>"$prefix-launch.log" &
  call=$!
  wait_for 'the exact prepared workspace dispatch preview' 80 0.25 workspace_dispatch_preview_ready "$prefix-launch.jsonl"
  request=$(jq -er .request_id "$prefix-launch.jsonl")
  jq -e --arg task "$task" --arg checkout "$checkout" --arg base "$base" --arg repo "$repository" \
    --argjson preparation "$preparation" --argjson board "$board" '
      .task == $task and .assignee == "reviewer" and .provider == "grok" and
      .board_revision == $board and .preparation_revision == $preparation and .repository == $repo and
      .checkout_path == $checkout and .branch == $task and .head == $base and
      .base_ref == "refs/heads/dev" and .base_head == $base and .dirty == false
    ' "$prefix-launch.jsonl" >/dev/null
  workspace_dispatch_call "$reviewer" status "$task" --request-id "$request" >"$prefix-unconfirmed-status.json"
  jq -e --arg task "$task" --arg request "$request" '
    .task == $task and .request_id == $request and has("job") and .job == null and .project == "not_admitted" and
    .worker == "not_checked" and .approval_saved == false
  ' "$prefix-unconfirmed-status.json" >/dev/null
  workspace_dispatch_unlaunched

  daemon_gate="/tmp/swarm-dispatch-$request"
  record="/tmp/swarm-service/project-workers/$project_id/$reviewer_id/$task/1.json"
  start_fixture_reply_relay "$reviewer" "$daemon_gate" dispatch "$request" "$record" "$marker"
  docker exec "$reviewer" touch "$gate/confirm"
  wait_for 'the held workspace native acknowledgement' 160 0.25 \
    fixture_reply_audit "$reviewer" "$daemon_gate/dispatch.json" "$prefix-acknowledgement.json" "$request" accepted 1
  test "$(jq -s 'length' "$prefix-launch.jsonl")" -eq 1
  identity=$(fixture_reply_process_for "$reviewer" "$pid_file" capture '' "$executable" "${launch[@]}")
  fixture_reply_process_for "$reviewer" "$pid_file" kill "$identity" "$executable" "${launch[@]}" >"$prefix-closed-process.txt"
  result=0
  wait "$call" || result=$?
  test "$result" -eq 137
  test "$(jq -s 'length' "$prefix-launch.jsonl")" -eq 1

  # The witness follows new worktree progress before the original member reads or retries the attempt.
  wait_for 'the closed workspace worker is visible and clean' 36 1 \
    workspace_dispatch_observed clean "$prefix-witness-clean.json"
  cursor=$(jq -er .revision "$prefix-witness-clean.json")
  jq -e --slurpfile published "$prefix-published.json" --arg task "$task" --arg request "$request" --argjson preparation "$preparation" '
    any(.prepared_worktrees[]; .task == $task and .revision == $preparation and .linked_job == $request and
      .target == $published[0].target) and
    any(.jobs[]; .id == $request and .preparation_revision == $preparation and .target == $published[0].target)
  ' "$prefix-witness-clean.json" >/dev/null
  stop_swarm_ssh_tunnel "$observer" project
  docker exec "$reviewer" sh -eu -c 'test ! -e "$1"; : >"$1"' sh "$checkout/fixture-dirty"
  start_swarm_ssh_tunnel "$observer" project
  wait_for 'the detached workspace observer publishes a new worktree state' 45 1 \
    workspace_dispatch_observed dirty "$prefix-witness-dirty.json"
  workspace_dispatch_call "$observer" watch --after "$cursor" >"$prefix-witness-resumed.json"
  jq -e --arg member "$witness_id" --arg project "$project_id" --arg request "$request" --argjson cursor "$cursor" '
    .project_id == $project and .member_id == $member and .revision > $cursor and
    any(.jobs[]; .id == $request and .observation.worktree == "dirty")
  ' "$prefix-witness-resumed.json" >/dev/null
  wait_for 'the original workspace dispatch status' 120 0.25 workspace_dispatch_worker_status
  fixture_reply_audit "$reviewer" "$daemon_gate/dispatch.json" "$prefix-after-status.json" "$request" accepted 1

  project "$reviewer" job "$request" --local >"$prefix-private-before-replay.json"
  native=$(jq -er .receipt.session_id "$prefix-private-before-replay.json")
  daemon_id=$(jq -er .receipt.request_id "$prefix-private-before-replay.json")
  session_key=$(jq -er .receipt.session_key "$prefix-private-before-replay.json")
  test "$daemon_id" = "$(jq -er .native_request_id "$prefix-after-status.json")"
  workspace_dispatch_call "$reviewer" replay "$task" --request-id "$request" >"$prefix-replayed.json"
  jq -e --arg task "$task" --arg request "$request" '
    .task == $task and .request_id == $request and .job == $request and .project == "admitted" and
    .worker == "confirmed" and .approval_saved == true
  ' "$prefix-replayed.json" >/dev/null
  project "$reviewer" job "$request" --local >"$prefix-private-after-replay.json"
  jq -es '
    (.[0].receipt | {session_id, session_key, request_id}) == (.[1].receipt | {session_id, session_key, request_id})
  ' "$prefix-private-before-replay.json" "$prefix-private-after-replay.json" >/dev/null
  fixture_reply_audit "$reviewer" "$daemon_gate/dispatch.json" "$prefix-after-replay.json" "$request" accepted 1
  workspace_dispatch_audit >"$prefix-model.json"
  jq -e '.turns == 1' "$prefix-model.json" >/dev/null
  transcript "$reviewer" "$native" | jq -es --arg reply "DOCKER_DISPATCH_RECOVERY_DONE $marker" '
    [.[] | select(.type == "message" and .role == "assistant" and (.text // "" | contains($reply)))] | length == 1
  ' >/dev/null

  if workspace_dispatch_call "$observer" status "$task" --request-id "$request" \
    >"$prefix-witness-status.json" 2>"$prefix-witness-status.log"; then
    fail 'A witness read the dispatch attempt from a different runner.'
  fi
  test ! -s "$prefix-witness-status.json"
  grep -Eq '^Error: "(dispatch_request_unavailable|not_local_runner)"$' "$prefix-witness-status.log"
  project "$observer" timeline "$task" >"$prefix-witness-timeline.json"
  jq -e --arg request "$request" '[.events[] | select(.kind == "job_admitted") | .job] == [$request]' \
    "$prefix-witness-timeline.json" >/dev/null
  if grep -Fq -e "$primary" -e "$checkout" -e "$native" -e "$session_key" -e "$daemon_id" \
    -e "$fingerprint" -e "$prepare_request" -e '"target_fingerprint"' -e '"session_key"' -e '"daemon_request_id"' \
    -- "$prefix-witness-"*.json "$prefix-witness-"*.log; then
    fail 'Workspace dispatch disclosed private local data to the witness.'
  fi
  docker exec "$reviewer" rm -- "$checkout/fixture-dirty"
  stop_fixture_reply_relay "$reviewer" "$daemon_gate"
  printf '%s\n' 'The workspace rejected stale previews, recovered one admitted Grok worker, and preserved observation and receipt privacy after its launch client closed.'
}
