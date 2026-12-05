# Run the exact direct dispatch through three interrupted boundaries over the fixture SSH network.

dispatch_recovery_audit() {
  local client=$1 path=$2 output=$3 state_field=$4 state=$5 requests=$6 forwarded=$7
  docker exec "$client" cat "$path" >"$output" 2>/dev/null &&
    jq -e --arg request "$request" --arg field "$state_field" --arg state "$state" \
      --argjson requests "$requests" --argjson forwarded "$forwarded" '
      .request_id == $request and .[$field] == $state and .requests == $requests and .forwarded == $forwarded
    ' "$output" >/dev/null
}

dispatch_recovery_cut() {
  local label=$1 port=$2 client=$3 audit=$4 field=$5 state=$6 requests=$7 forwarded=$8
  local pid_file="/tmp/swarm-dispatch-$request-$label.pid" pid identity exit_status=0
  SWARM_FIXTURE_PROJECT_PORT=$port SWARM_FIXTURE_PROJECT_PID_FILE=$pid_file \
    project "$reviewer" "${confirmed[@]}" </dev/null >"$prefix-$label.json" 2>"$prefix-$label.log" &
  pid=$!
  wait_for "the exact fixture dispatch reaches $label" 160 0.25 \
    dispatch_recovery_audit "$client" "$audit" "$prefix-$label-audit.json" "$field" "$state" "$requests" "$forwarded"
  test ! -s "$prefix-$label.json"
  identity=$(fixture_reply_process "$reviewer" "$pid_file" capture '' "${confirmed[@]}")
  fixture_reply_process "$reviewer" "$pid_file" kill "$identity" "${confirmed[@]}" >"$prefix-$label-process.txt"
  wait "$pid" || exit_status=$?
  test "$exit_status" -eq 137
  test ! -s "$prefix-$label.json"
}

dispatch_recovery_status() {
  local label=$1 port=$2 project_state=$3 worker_state=$4
  SWARM_FIXTURE_PROJECT_PORT=$port project "$reviewer" "${status_command[@]}" >"$prefix-$label.json" &&
    jq -e --arg task "$task" --arg request "$request" --arg project "$project_state" --arg worker "$worker_state" \
      --arg checkout "$checkout" --arg base "$base" --arg branch "$branch" --arg repository "$repository" '
      .task == $task and .request_id == $request and .provider == "grok" and
      .project == $project and .worker.state == $worker and
      (.target | .worktree == $checkout and .head == $base and .base_head == $base and .branch == $branch and
        .base_ref == "refs/heads/dev" and .dirty == false and
        .repository == (if $project == "admitted" then $repository else null end))
    ' "$prefix-$label.json" >/dev/null
}

dispatch_recovery_model() {
  docker exec "$owner" /fixture/out/bun -e '
    const response = await fetch("http://127.0.0.1:7670/dispatch-recovery-audit/" + process.argv[1]);
    if (!response.ok) process.exit(1);
    console.log(await response.text());
  ' "$request"
}

dispatch_recovery_worker_finished() {
  dispatch_recovery_status confirmed '' admitted confirmed &&
    jq -e '.worker | .session_status == "idle" and .creation_input_state == "accepted" and
      (.session_id | type == "string" and length > 0)' "$prefix-confirmed.json" >/dev/null
}

run_dispatch_recovery() {
  local task=dispatch-recovery branch=dispatch-recovery repository=fixture-owner/swarm-dispatch
  local checkout=/tmp/swarm-dispatch-recovery-worktree primary=/tmp/swarm-dispatch-recovery-source
  local prefix="$evidence_dir/dispatch-recovery" port=7669
  local request project_id revision base fingerprint project_gate daemon_gate record native daemon_request session_key
  local -a confirmed status_command
  request=$(new_id)
  project_id=$(project "$reviewer" status | jq -er .project_id)
  project_gate="/tmp/swarm-project-dispatch-$request"
  daemon_gate="/tmp/swarm-dispatch-$request"
  record="/tmp/swarm-service/project-workers/$project_id/$reviewer_id/$task/1.json"

  docker exec "$reviewer" sh -eu -c '
    git init -q -b dev "$1"
    git -C "$1" -c user.name="Swarm Fixture" -c user.email=swarm-fixture@example.invalid \
      -c commit.gpgsign=false -c core.hooksPath=/dev/null commit -q --allow-empty -m "Seed dispatch recovery"
    git -C "$1" remote add origin "https://github.com/$4.git"
    git -C "$1" worktree add -q -b "$3" "$2" dev
  ' sh "$primary" "$checkout" "$branch" "$repository"
  base=$(docker exec "$reviewer" git -C "$checkout" rev-parse HEAD)
  project "$owner" add "$task" --assignee reviewer --prompt "DOCKER_DISPATCH_RECOVERY $request" >/dev/null
  local -a dispatch=(dispatch "$task" --source grok --cwd "$checkout" --base dev --request-id "$request")
  project "$reviewer" "${dispatch[@]}" --preview >"$prefix-preview.json"
  jq -e --arg request "$request" --arg checkout "$checkout" --arg base "$base" '
    .request_id == $request and .target.worktree == $checkout and .target.base_head == $base
  ' "$prefix-preview.json" >/dev/null
  revision=$(jq -er .board_revision "$prefix-preview.json")
  fingerprint=$(jq -er .target_fingerprint "$prefix-preview.json")
  confirmed=("${dispatch[@]}" --at "$revision" --expect-target "$fingerprint")
  status_command=(dispatch-status "$task" --request-id "$request")

  docker exec "$owner" sh -eu -c 'umask 077; mkdir "$1"' sh "$project_gate"
  docker exec -d "$owner" /fixture/out/bun /fixture/out/project-dispatch-relay.ts \
    "$project_gate" "$project_id" "$reviewer_id" "$request"
  wait_for 'the isolated dispatch relay' 40 0.25 docker exec "$owner" test -f "$project_gate/ready"
  start_swarm_ssh_tunnel "$reviewer" dispatch
  SWARM_FIXTURE_PROJECT_PORT=$port project "$reviewer" status >/dev/null
  start_fixture_reply_relay "$reviewer" "$daemon_gate" dispatch "$request" "$record"

  dispatch_recovery_cut before-admission "$port" "$owner" "$project_gate/audit.json" state withheld 1 0
  dispatch_recovery_status not-admitted "$port" not_admitted not_checked
  project "$observer" task "$task" | jq -e '.jobs == []' >/dev/null
  dispatch_recovery_model | jq -e '.turns == 0' >/dev/null
  docker exec "$reviewer" sha256sum "$record" >"$prefix-intent-before-status.txt"
  docker exec "$reviewer" cat "$daemon_gate/dispatch.json" >"$prefix-daemon-before-offline.json"
  stop_swarm_ssh_tunnel "$reviewer" dispatch
  dispatch_recovery_status offline "$port" unavailable not_checked
  docker exec "$reviewer" cat "$daemon_gate/dispatch.json" >"$prefix-daemon-after-offline.json"
  cmp "$prefix-daemon-before-offline.json" "$prefix-daemon-after-offline.json"
  docker exec "$reviewer" sha256sum "$record" >"$prefix-intent-after-status.txt"
  cmp "$prefix-intent-before-status.txt" "$prefix-intent-after-status.txt"
  start_swarm_ssh_tunnel "$reviewer" dispatch

  dispatch_recovery_cut admitted-without-reply "$port" "$owner" "$project_gate/audit.json" state committed 2 1
  dispatch_recovery_status admitted-no-worker "$port" admitted not_found
  dispatch_recovery_audit "$reviewer" "$daemon_gate/dispatch.json" "$prefix-daemon-before-create.json" status waiting 0 0
  dispatch_recovery_model | jq -e '.turns == 0' >/dev/null
  stop_swarm_ssh_tunnel "$reviewer" dispatch
  docker exec "$owner" touch "$project_gate/stop"
  wait_for 'the isolated dispatch relay stops' 40 0.25 docker exec "$owner" test -f "$project_gate/stopped"

  # The detached job observer starts on the regular project port and outlives both cuts.
  dispatch_recovery_cut native-without-reply '' "$reviewer" "$daemon_gate/dispatch.json" status accepted 1 1
  wait_for 'the original native worker reaches idle and confirms first input' 120 0.25 dispatch_recovery_worker_finished
  native=$(jq -er .worker.session_id "$prefix-confirmed.json")
  project "$reviewer" "${confirmed[@]}" >"$prefix-replay.json"
  jq -e --arg request "$request" --arg base "$base" '
    .id == $request and .provider == "grok" and .target.head == $base
  ' "$prefix-replay.json" >/dev/null
  dispatch_recovery_worker_finished
  test "$(jq -er .worker.session_id "$prefix-confirmed.json")" = "$native"
  dispatch_recovery_audit "$reviewer" "$daemon_gate/dispatch.json" "$prefix-daemon-after-replay.json" status accepted 1 1
  daemon_request=$(jq -er .native_request_id "$prefix-daemon-after-replay.json")
  project "$reviewer" job "$request" --local >"$prefix-private-job.json"
  jq -e --arg native "$native" --arg request "$daemon_request" '
    .receipt.session_id == $native and .receipt.request_id == $request and .receipt.creation_input_state == "accepted"
  ' "$prefix-private-job.json" >/dev/null
  session_key=$(jq -er .receipt.session_key "$prefix-private-job.json")
  dispatch_recovery_model | tee "$prefix-model.json" | jq -e '.turns == 1' >/dev/null
  transcript "$reviewer" "$native" | jq -es --arg reply "DOCKER_DISPATCH_RECOVERY_DONE $request" '
    [.[] | select(.type == "message" and .role == "assistant" and (.text // "" | contains($reply)))] | length == 1
  ' >/dev/null

  if project "$observer" "${status_command[@]}" >"$prefix-witness-private.json" 2>"$prefix-witness-private.log"; then
    fail 'A witness read another runner’s dispatch status.'
  fi
  test ! -s "$prefix-witness-private.json"
  grep -Eiq 'another local runner|not available|not authorized|forbidden|no saved dispatch' "$prefix-witness-private.log"
  project "$observer" job "$request" >"$prefix-witness-job.json"
  project "$observer" task "$task" >"$prefix-witness-task.json"
  jq -e --arg request "$request" --arg reviewer "$reviewer_id" '
    [.jobs[] | {id,owner}] == [{id:$request,owner:$reviewer}]
  ' "$prefix-witness-task.json" >/dev/null
  project "$observer" timeline "$task" >"$prefix-witness-timeline.json"
  jq -e --arg request "$request" '
    [.events[] | select(.kind == "job_admitted") | .job] == [$request]
  ' "$prefix-witness-timeline.json" >/dev/null
  if grep -Fq -e "$checkout" -e "$native" -e "$session_key" -e "$daemon_request" -e "$fingerprint" \
    "$prefix-witness-"*.json "$prefix-witness-private.log"; then
    fail 'Dispatch recovery disclosed private runner details to the witness.'
  fi
  stop_fixture_reply_relay "$reviewer" "$daemon_gate"
  printf '%s\n' 'The reviewer recovered one direct worker through interrupted admission and native creation. The witness saw one shared admission.'
}
