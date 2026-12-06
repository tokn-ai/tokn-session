# Compose the cross-client handoff with the original export A review.

recipient_worker_pending() {
  local job=$1 detail=$2 permission=$3
  project "$reviewer" job "$job" --local >"$detail" &&
    jq -e '
      [.attention.interactions[]? | select(.kind == "permission" and (.response_pending | not))] |
      select(length == 1) | .[0] | select(.permission_decisions | index("allow_once"))
    ' "$detail" >"$permission"
}

recipient_worker_ready() {
  project "$reviewer" job "$1" --local >"$2" &&
    jq -e '
      .receipt | .provider == "grok" and .status == "idle" and .creation_input_state == "accepted" and
      ([.session_id, .session_key, .request_id] | all(type == "string" and length > 0))
    ' "$2" >/dev/null
}

recipient_pilot_receipts() {
  local id
  for id in "$coord_job_a" "$coord_job_b"; do
    project "$owner" job "$id" --local | jq -ce --arg job "$id" '
      select(.run.managed.request_id == $job and .receipt.request_id == .run.managed.daemon_request_id) |
      .receipt | {request_id, session_id, session_key}
    '
  done
}

run_recipient_import() {
  local client=$1 peer=$2 revision=$3 output=$4
  project "$client" coordinator import "$peer" --at "$revision" | tee "$output"
}

verify_recipient_import_count() {
  local peer=$1 count=$2 output=$3
  docker exec "$owner" /fixture/out/bun -e '
    const response = await fetch("http://127.0.0.1:7670/handoff-import-audit/" + process.argv[1],
      { signal: AbortSignal.timeout(2000) });
    if (!response.ok) process.exit(1);
    console.log(await response.text());
  ' "$peer" >"$output"
  jq -e --argjson count "$count" '.imports == $count' "$output" >/dev/null
}

recipient_interruption_audit() {
  docker exec "${2:-$owner}" /fixture/out/bun -e '
    const response = await fetch("http://127.0.0.1:7670/worker-interruption/" + process.argv[1],
      { signal: AbortSignal.timeout(2000) });
    if (!response.ok) process.exit(1);
    console.log(await response.text());
  ' "$1"
}

recipient_interruption_once() {
  recipient_interruption_audit "$1" "${3:-$owner}" >"$2" && jq -e '.requests == 1' "$2" >/dev/null
}

recipient_interruption_observed() {
  local job=$1 status=$2 base=$3 output=$4
  project "$owner" job "$job" >"$output" && jq -e --arg job "$job" --arg member "$reviewer_id" \
    --arg status "$status" --arg head "$base" '
      .id == $job and .owner == $member and .task == "export-b" and .provider == "grok" and
      (.target | .branch == "export-b-follow-up" and .head == $head and .base_head == $head and (.dirty | not)) and
      (.observation | .status == $status and .has_session and .worktree == "clean" and .head == $head)
    ' "$output" >/dev/null
}

recipient_interruption_active_receipt() {
  local job=$1 original=$2 output=$3
  project "$reviewer" job "$job" --local >"$output" && jq -es '
    (.[0].receipt | {request_id,session_id,session_key}) as $receipt | .[1] |
    (.receipt | {request_id,session_id,session_key}) == $receipt and
    .live.session_key == $receipt.session_key and (.receipt.status == "running" or .live.is_running == true)
  ' "$original" "$output" >/dev/null
}

recipient_interruption_timeline() {
  local output=$1 job=$2 head=$3 interruption=$4
  jq -es --arg job "$job" --arg reviewer "$reviewer_id" --arg head "$head" --arg id "$interruption" '
    all(.[]; .history_gap == false and (tostring | contains($id) | not)) and
    ([.[].events[] | select((.kind == "job_observed" or .kind == "job_report_recovered") and
      .job == $job and .reported_by == $reviewer and
      (.observation | .has_session and .worktree == "clean" and .head == $head)) | .observation.status] as $phases |
      ($phases | index("running")) as $active |
      $active != null and
      ($phases[$active + 1:] | index("unavailable")) as $missing |
      $missing != null and ($phases[$active + $missing + 2:] | index("idle")) != null)
  ' "$output" >/dev/null
}

recipient_witness_watch_process() {
  local pid_file=$1 task=$2 cursor=$3 operation=$4 expected=${5:-}
  docker exec "$observer" sh -eu -c '
    read -r pid <"$1"
    case "$pid" in ""|*[!0-9]*|0|1) exit 1 ;; esac
    test "$(readlink "/proc/$pid/exe")" = /fixture/out/tokn-coordinator
    test "$(tr "\000" "\n" <"/proc/$pid/cmdline" | tail -n 5)" = "$(printf "%s\n" timeline "$2" --after "$3" --watch)"
    start_ticks=$(sed "s/^.*) //" "/proc/$pid/stat" | cut -d " " -f 20)
    case "$start_ticks" in ""|*[!0-9]*) exit 1 ;; esac
    identity="$pid:$start_ticks"
    test -z "$5" || test "$identity" = "$5"
    if [ "$4" = terminate ]; then kill "$pid"; fi
    printf "%s\n" "$identity"
  ' sh "$pid_file" "$task" "$cursor" "$operation" "$expected"
}

run_recipient_handoff() {
  local task=export-b branch=export-b-follow-up repository=fixture-owner/swarm-reviews
  local primary=/fixture/reviewer-private/source checkout=/fixture/reviewer-private/export-b-follow-up
  local target_ref=refs/swarm/export-a-for-review source=/fixture/workspaces/swarm-remote.git
  local prefix="$evidence_dir/recipient-handoff"
  local base target_head checkpoint request fingerprint worker_job worker_native interaction
  local peer peer_revision worker_reply artifact reply_marker command actor client original restored response
  local reviewer_creation import_action started_marker
  local interruption= interruption_request= interruption_prompt= send_pid cursor
  local witness_watch_pid= witness_watch_status=0 witness_pid_file witness_prefix witness_process unavailable_task
  local -a interruption_send
  local worker_message='Create synthetic export B.'

  base=$(docker exec "$owner" git --git-dir="$source" rev-parse refs/heads/dev)
  target_head=$(docker exec "$owner" git -C /fixture/workspaces/export-a rev-parse HEAD)
  test "$target_head" != "$base"
  recipient_pilot_receipts >"$prefix-pilot-before.jsonl"

  docker exec "$owner" git -C /fixture/workspaces/swarm-git bundle create - refs/heads/dev refs/heads/export-a |
    docker exec -i "$reviewer" sh -eu -c '
      umask 077
      mkdir -p "$(dirname "$1")"
      bundle=$(mktemp)
      trap '\''rm -f "$bundle"'\'' EXIT
      cat >"$bundle"
      git clone -q --no-tags --single-branch --branch dev "$bundle" "$1"
      git -C "$1" fetch -q --no-tags "$bundle" "refs/heads/export-a:$2"
      git -C "$1" remote set-url origin "ssh://git@github.com/$3.git"
    ' sh "$primary" "$target_ref" "$repository"
  test "$(docker exec "$reviewer" git -C "$primary" rev-parse refs/heads/dev)" = "$base"
  test "$(docker exec "$reviewer" git -C "$primary" rev-parse "$target_ref")" = "$target_head"

  local -a plan=(prepare-worktree "$task" --from "$primary" --destination "$checkout" --base dev
    --branch "$branch" --remote origin)
  project "$reviewer" "${plan[@]}" --preview >"$prefix-preview.json"
  jq -e --arg task "$task" --arg source "$primary" --arg checkout "$checkout" --arg branch "$branch" \
    --arg base "$base" --arg repo "$repository" '
      .task == $task and .assignee == "reviewer" and
      (.target | .source == $source and .destination == $checkout and .git_common_dir == ($source + "/.git") and
        .base_ref == "refs/heads/dev" and .base_head == $base and .remote == "origin" and
        .repository == $repo and .branch == $branch)
    ' "$prefix-preview.json" >/dev/null
  docker exec "$reviewer" test ! -e "$checkout"
  checkpoint=$(jq -er '.board_revision | numbers' "$prefix-preview.json")
  request=$(jq -er .request_id "$prefix-preview.json")
  fingerprint=$(jq -er .target_fingerprint "$prefix-preview.json")
  project "$reviewer" "${plan[@]}" --at "$checkpoint" --request-id "$request" --expect-target "$fingerprint" \
    >"$prefix-prepared.json"
  jq -e --arg task "$task" --arg checkout "$checkout" --arg request "$request" --arg base "$base" --arg branch "$branch" '
    .task == $task and .request_id == $request and .remote == "origin" and
    (.target | .worktree == $checkout and .head == $base and .base_ref == "refs/heads/dev" and
      .base_head == $base and .branch == $branch and .dirty == false)
  ' "$prefix-prepared.json" >/dev/null
  test "$(docker exec "$reviewer" git -C "$checkout" rev-parse --path-format=absolute --git-common-dir)" = "$primary/.git"

  project "$reviewer" coordinator allow-worker --task "$task" --source grok --cwd "$checkout" --base dev --remote origin \
    >"$prefix-grant.json"
  worker_job=$(jq -er --arg task "$task" --arg checkout "$checkout" --arg base "$base" --arg branch "$branch" \
    --arg repo "$repository" '
      select(.grant.task == $task and .grant.provider == "grok" and .grant.repository == $repo and
        .grant.branch == $branch and .grant.head == $base and .grant.base_ref == "refs/heads/dev" and
        .grant.base_head == $base and .target.worktree == $checkout and (.target.dirty | not)) | .grant.job_id
    ' "$prefix-grant.json")
  test "$worker_job" != "$coord_job_a"
  test "$worker_job" != "$coord_job_b"
  project "$observer" status | jq -e --arg job "$worker_job" 'all(.jobs[]; .id != $job)' >/dev/null

  peer=$(new_id)
  drive "$owner" "$pilot_native" "DOCKER_HANDOFF_REQUEST $reviewer_id $peer $target_head" DOCKER_HANDOFF_REQUESTED
  project "$reviewer" peer inbox >"$prefix-inbox.json"
  jq -ce --arg peer "$peer" '
    [.requests[] | select(.id == $peer)] | select(length == 1) | .[0]
  ' "$prefix-inbox.json" >"$prefix-request.json"
  peer_revision=$(jq -er --arg peer "$peer" --arg owner "$pilot_id" --arg reviewer "$reviewer_id" \
    --arg task "$task" --arg head "$target_head" '
      select(.id == $peer and .sender == $owner and .recipient == $reviewer and .task == $task and
        .kind == "verify" and .note == ("SWARM_HANDOFF_VERIFY_EXPORT_A " + $head) and .state.status == "pending") |
        .revision | numbers
    ' "$prefix-request.json")
  peer_fixture_reject recipient-handoff-witness-request.log 'No peer request with that ID' \
    project "$observer" peer show "$peer"
  peer_fixture_reject recipient-handoff-witness-import.log 'No peer request with that ID' \
    project "$observer" coordinator import "$peer" --at "$peer_revision"
  peer_fixture_reject recipient-handoff-stale-import.log 'peer request changed' \
    project "$reviewer" coordinator import "$peer" --at "$((peer_revision + 1))"
  reviewer_creation=$(project "$reviewer" coordinator status | jq -er --arg native "$reviewer_native" '
    select(.native_session_id == $native and .tool_access == "enabled") | .request_id
  ')
  verify_recipient_import_count "$peer" 0 "$prefix-import-model-before.json"

  started_marker="DOCKER_HANDOFF_STARTED $worker_job"
  drive "$reviewer" "$reviewer_native" DOCKER_HANDOFF_IMPORT "$started_marker" 1 '' \
    run_recipient_import "$reviewer" "$peer" "$peer_revision" "$prefix-import.json"
  import_action=$(jq -er --arg peer "$peer" --argjson revision "$peer_revision" --arg coordinator "$reviewer_creation" '
    select(.peer_request == $peer and .peer_revision == $revision and .coordinator == $coordinator and .status == "delivered") |
    .action_id | select(test("^[a-f0-9-]{36}$"))
  ' "$prefix-import.json")
  verify_recipient_import_count "$peer" 1 "$prefix-import-model-delivered.json"
  wait_for 'the handed-off worker’s native read-only command permission' 140 0.25 \
    recipient_worker_pending "$worker_job" "$prefix-active.json" "$prefix-permission.json"
  command=$(cat <<'COMMAND'
test "$(git branch --show-current)" = export-b-follow-up && test -z "$(git status --porcelain)" && target=$(git rev-parse --verify refs/swarm/export-a-for-review) && test "$(git show "$target:fixture.txt")" = FAIL && printf 'SWARM_HANDOFF_REVIEWED_EXPORT_A %s FAIL\n' "$target"
COMMAND
  )
  interaction=$(jq -er --arg command "$command" '
    select(.details | fromjson | .input |
      .variant == "Bash" and .is_background == false and (.command // .cmd) == $command and
        .description == "Verify the handed-off export fixture") | .interaction_id
  ' "$prefix-permission.json")
  recipient_shared_needs_input() {
    project "$observer" job "$worker_job" | jq -e --arg id "$reviewer_id" '
      .owner == $id and .observation.has_session and .observation.needs_input
    ' >/dev/null
  }
  wait_for 'the witness sees that the reviewer’s worker needs input' 100 0.25 recipient_shared_needs_input
  response=$(jq -ce --arg action "$(new_id)" --arg request "$interaction" '
    .attention | {type:"rpc",request_id:$action,runtime_id,instance_id,interaction_id:$request,
      response:{type:"permission",decision:"allow_once"}}
  ' "$prefix-active.json")
  if [[ ${SWARM_FIXTURE_ANSWER_RECEIPTS:-0} == 1 ]]; then
    exercise_answer_receipts "$reviewer" "$observer" "$worker_job" "$response" "$prefix-permission"
  else
    project "$reviewer" answer "$worker_job" <<<"$response" >"$prefix-permission-receipt.json"
  fi
  jq -e '.status == "accepted" or .status == "pending"' "$prefix-permission-receipt.json" >/dev/null
  wait_for 'the reviewer owns an accepted native worker on the handoff' 150 0.25 \
    recipient_worker_ready "$worker_job" "$prefix-worker.json"
  worker_native=$(jq -er --arg job "$worker_job" --arg path "$checkout" '
    select(.run.managed.request_id == $job and .run.managed.daemon_request_id == .receipt.request_id and
      .run.managed.target.worktree == $path and .worktree.worktree == $path) | .receipt.session_id
  ' "$prefix-worker.json")
  for original in "$coord_worker_a" "$coord_worker_b" "$pilot_native" "$reviewer_native"; do
    test "$worker_native" != "$original"
  done
  reply_marker="DOCKER_HANDOFF_WORKER_VERIFIED $target_head FAIL"
  wait_transcript "$reviewer" "$worker_native" "$reply_marker"
  check_once "$reviewer" "$worker_native" "$worker_message"

  if [[ $interrupt_active_worker == 1 || ${SWARM_FIXTURE_FOLLOW_UP_RECEIPTS:-0} == 1 ]]; then
    source "$scenario_dir/outage-attention.sh"
    interruption=$(new_id)
    interruption_prompt="SWARM_HANDOFF_INTERRUPT $interruption"
    interruption_send=(send "$worker_job" --prompt "$interruption_prompt")
    if [[ ${SWARM_FIXTURE_FOLLOW_UP_RECEIPTS:-0} == 1 ]]; then
      interruption_request=$(new_id)
      interruption_send+=(--request-id "$interruption_request")
    fi
    if [[ ${transport_mode:-loopback} == ssh && $interrupt_active_worker == 1 ]]; then
      source "$scenario_dir/timeline-replay.sh"
      witness_prefix="$prefix-interrupt-witness"
      witness_pid_file="/tmp/swarm-handoff-witness-$interruption.pid"
      cursor=$(capture_observer_timeline_cursor "$witness_prefix" "$task")
      SWARM_FIXTURE_FORGE_ACTOR= SWARM_FIXTURE_PROJECT_TIMEOUT=180 SWARM_FIXTURE_PROJECT_PID_FILE="$witness_pid_file" \
        project "$observer" timeline "$task" --after "$cursor" --watch </dev/null \
        >"$witness_prefix-watch.jsonl" 2>"$witness_prefix-watch.log" &
      witness_watch_pid=$!
    else
      cursor=$(project "$owner" timeline "$task" | jq -er '.through_revision | numbers')
    fi
    SWARM_FIXTURE_PROJECT_TIMEOUT=55 project "$reviewer" "${interruption_send[@]}" </dev/null \
      >"$prefix-interrupt-send.json" 2>"$prefix-interrupt-send.log" &
    send_pid=$!
    wait_for 'the exact Grok worker reaches the held model turn' 80 0.25 \
      recipient_interruption_once "$interruption" "$prefix-interrupt-model-running.json"
    wait_for 'the pilot sees the reviewer worker active' 60 0.25 \
      recipient_interruption_observed "$worker_job" running "$base" "$prefix-interrupt-running.json"
    if [[ -n $witness_watch_pid ]]; then
      wait_for 'the SSH witness sees the original worker running' 40 0.25 private_watch_event "$witness_prefix-watch.jsonl" '
        any(.events[]; (.kind == "job_observed" or .kind == "job_report_recovered") and
          .job == $job and .reported_by == $reviewer and .observation.status == "running")
      ' --arg job "$worker_job" --arg reviewer "$reviewer_id"
      wait_for 'the owner reads the active worker’s original native receipt' 40 0.25 \
        recipient_interruption_active_receipt "$worker_job" "$prefix-worker.json" "$prefix-interrupt-native-active.json"
      witness_process=$(recipient_witness_watch_process "$witness_pid_file" "$task" "$cursor" inspect)
      printf '%s\n' "$witness_process" >"$witness_prefix-process.txt"
      disconnect_observer_timeline "$witness_prefix" "$task" "$cursor"
      wait_for 'the witness still reaches the held turn’s model audit over its fixture forward' 12 0.25 \
        recipient_interruption_once "$interruption" "$witness_prefix-offline-model.json" "$observer"
      recipient_witness_watch_process "$witness_pid_file" "$task" "$cursor" inspect "$witness_process" >/dev/null
    fi
    docker exec --env HOME=/tmp/native-home --env USERPROFILE=/tmp/native-home \
      "$reviewer" timeout 25 /fixture/out/tokn-session daemon stop >"$prefix-interrupt-stop.log"
    wait_for 'the pilot sees the same reviewer worker unavailable' 80 0.25 \
      recipient_interruption_observed "$worker_job" unavailable "$base" "$prefix-interrupt-unavailable.json"
    project "$reviewer" attention >"$prefix-interrupt-owner-attention.json"
    if [[ -n $witness_watch_pid ]]; then
      unavailable_task="$prefix-interrupt-pilot-task.json"
      project "$owner" task "$task" >"$unavailable_task"
    else
      unavailable_task="$prefix-interrupt-observer-task.json"
      project "$observer" task "$task" >"$unavailable_task"
    fi
    verify_outage_attention "$prefix-interrupt-owner-attention.json" "$worker_job" "$task" "$reviewer_id" job_unavailable true
    verify_outage_attention "$unavailable_task" "$worker_job" "$task" "$reviewer_id" job_unavailable false
    wait "$send_pid" || true
    jq -e '.status == "unknown"' "$prefix-interrupt-send.json" >/dev/null
  else
    docker exec --env HOME=/tmp/native-home --env USERPROFILE=/tmp/native-home \
      "$reviewer" /fixture/out/tokn-session daemon stop >/dev/null
  fi
  restored=$(start_coordinator "$reviewer" DOCKER_REVIEWER_LOCAL_INITIAL DOCKER_REVIEWER_NATIVE_READY)
  test "$restored" = "$reviewer_native"
  run_recipient_import "$reviewer" "$peer" "$peer_revision" "$prefix-import-replay.json" >/dev/null
  project "$reviewer" coordinator import-status "$peer" >"$prefix-import-status.json"
  jq -es 'length == 3 and .[0] == .[1] and .[0] == .[2]' \
    "$prefix-import.json" "$prefix-import-replay.json" "$prefix-import-status.json" >/dev/null
  verify_recipient_import_count "$peer" 1 "$prefix-import-model-replayed.json"
  check_once "$reviewer" "$reviewer_native" "SWARM_HANDOFF_VERIFY_EXPORT_A $target_head"
  test "$(transcript "$reviewer" "$reviewer_native" | assistant_count "$started_marker")" -eq 1
  project "$reviewer" recover-watchers >"$prefix-restored-watchers.json"
  jq -e --arg job "$worker_job" '
    any(.job_observers[]; .job == $job and (.disposition == "restored" or .disposition == "already_running"))
  ' "$prefix-restored-watchers.json" >/dev/null
  wait_for 'the replay keeps the accepted reviewer worker' 150 0.25 \
    recipient_worker_ready "$worker_job" "$prefix-worker-replay.json"
  jq -es 'map(.receipt | {request_id,session_id,session_key}) | length == 2 and .[0] == .[1]' \
    "$prefix-worker.json" "$prefix-worker-replay.json" >/dev/null
  check_once "$reviewer" "$worker_native" "$worker_message"
  if [[ -n $interruption_request ]]; then
    local coordinator_follow_up
    coordinator_follow_up=$(jq -er .request_id "$evidence_dir/manual-coordinator-recovered.json")
    project "$reviewer" coordinator send-status "$coordinator_follow_up" >"$prefix-coordinator-status-restarted.json"
    jq -es 'length == 2 and .[0] == .[1]' "$evidence_dir/manual-coordinator-recovered.json" \
      "$prefix-coordinator-status-restarted.json" >/dev/null
    jq -e --arg request "$interruption_request" '.request_id == $request and .status == "unknown"' \
      "$prefix-interrupt-send.json" >/dev/null
    project "$reviewer" send-status "$worker_job" "$interruption_request" >"$prefix-interrupt-status.json"
    jq -e --arg request "$interruption_request" '.request_id == $request and .status == "unknown"' \
      "$prefix-interrupt-status.json" >/dev/null
    if printf '%s' "$interruption_prompt" | project "$reviewer" send "$worker_job" --stdin \
      --request-id "$interruption_request" >"$prefix-interrupt-replay.json" 2>"$prefix-interrupt-replay.log"; then
      fail 'A durable interrupted worker send became accepted after the daemon restarted.'
    fi
    jq -e --arg request "$interruption_request" '.request_id == $request and .status == "unknown"' \
      "$prefix-interrupt-replay.json" >/dev/null
    peer_fixture_reject recipient-handoff-interrupt-coordinator-status.log 'No private follow-up matches this request and target' \
      project "$reviewer" coordinator send-status "$interruption_request"
    peer_fixture_reject recipient-handoff-interrupt-teammate-status.log 'No private follow-up matches this request and target' \
      project "$owner" send-status "$worker_job" "$interruption_request"
    recipient_interruption_once "$interruption" "$prefix-interrupt-model-replayed.json"
  fi
  if [[ -n $interruption ]]; then
    SWARM_FIXTURE_PROJECT_TIMEOUT=45 project "$reviewer" send "$worker_job" \
      --prompt "SWARM_HANDOFF_RESUMED $interruption" </dev/null \
      >"$prefix-reconnect-send.json" 2>"$prefix-reconnect-send.log"
    jq -e '.status == "accepted"' "$prefix-reconnect-send.json" >/dev/null
    wait_transcript "$reviewer" "$worker_native" "DOCKER_HANDOFF_RECONNECTED $interruption"
    check_once "$reviewer" "$worker_native" "SWARM_HANDOFF_RESUMED $interruption"
    wait_for 'the pilot sees the original reviewer worker idle after the new turn' 80 0.25 \
      recipient_interruption_observed "$worker_job" idle "$base" "$prefix-interrupt-recovered.json"
    if [[ -n $witness_watch_pid ]]; then
      if private_watch_event "$witness_prefix-watch.jsonl" '
        any(.events[]; (.kind == "job_observed" or .kind == "job_report_recovered") and
          .job == $job and .observation.status == "unavailable")
      ' --arg job "$worker_job"; then
        fail 'The SSH witness learned about the unavailable worker while its project forward was down.'
      fi
      recipient_witness_watch_process "$witness_pid_file" "$task" "$cursor" inspect "$witness_process" >/dev/null
      start_swarm_ssh_tunnel "$observer" project
      wait_for 'the same SSH witness watch recovers the original worker’s full transition' 80 0.25 \
        recipient_interruption_timeline "$witness_prefix-watch.jsonl" "$worker_job" "$base" "$interruption"
      recipient_witness_watch_process "$witness_pid_file" "$task" "$cursor" terminate "$witness_process" >/dev/null
      wait "$witness_watch_pid" || witness_watch_status=$?
      test "$witness_watch_status" -eq 0 || test "$witness_watch_status" -eq 143
      docker exec "$observer" rm -- "$witness_pid_file"
    fi
    project "$reviewer" attention >"$prefix-interrupt-cleared-attention.json"
    project "$observer" task "$task" >"$prefix-interrupt-cleared-task.json"
    verify_outage_attention "$prefix-interrupt-cleared-attention.json" "$worker_job" "$task" "$reviewer_id" '' true
    verify_outage_attention "$prefix-interrupt-cleared-task.json" "$worker_job" "$task" "$reviewer_id" '' false
    if [[ -n $witness_watch_pid ]]; then
      wait_for 'the reconnected witness reads from its saved cursor' 20 0.25 \
        read_observer_timeline "$prefix-interrupt-timeline.json" "$task" --after "$cursor"
      verify_observer_timeline_window "$prefix-interrupt-timeline.json" "$witness_prefix-before.json" "$task" "$cursor"
      jq -es --arg job "$worker_job" --arg reviewer "$reviewer_id" --arg task "$task" --argjson cursor "$cursor" \
        --slurpfile before "$witness_prefix-before.json" --slurpfile replay "$prefix-interrupt-timeline.json" '
        .[-1].through_revision as $through | [.[].events[]] as $watched |
        all(.[]; .task == $task and .project_id == $before[0].project_id and (.history_gap | not)) and
        ([$watched[].revision] | . == (unique | sort) and all(.[]; . > $cursor)) and
        ($watched == ($replay[0].events | map(select(.revision <= $through)))) and
        ($before[0].events + $replay[0].events |
          map(select(.reported_by == $reviewer and .kind == "job_admitted") | .job)) == [$job]
      ' "$witness_prefix-watch.jsonl" >/dev/null
      jq -e --arg job "$worker_job" --arg reviewer "$reviewer_id" --arg base "$base" '
        any(.jobs[]; .id == $job and .owner == $reviewer and
          (.observation | .has_session and .status == "idle" and .head == $base and .worktree == "clean"))
      ' "$prefix-interrupt-cleared-task.json" >/dev/null
      verify_shared_timeline_redaction "$witness_prefix-before.json" "$witness_prefix-watch.jsonl" \
        "$prefix-interrupt-timeline.json" "$prefix-interrupt-cleared-task.json"
      if grep -Fq -e "$peer" -e "$interaction" -e "$worker_native" -e "$interruption" \
        -e "$(jq -er .receipt.session_key "$prefix-worker.json")" \
        -e "$(jq -er .receipt.request_id "$prefix-worker.json")" -- \
        "$witness_prefix-before.json" "$witness_prefix-watch.jsonl" "$prefix-interrupt-timeline.json" \
        "$prefix-interrupt-cleared-task.json"; then
        fail 'The reconnected witness saw private worker or handoff data.'
      fi
      printf '%s\n' 'The same SSH witness watch recovered the running, unavailable, and idle reports from its saved cursor.'
    else
      project "$observer" timeline "$task" --after "$cursor" >"$prefix-interrupt-timeline.json"
    fi
    recipient_interruption_timeline "$prefix-interrupt-timeline.json" "$worker_job" "$base" "$interruption"
    recipient_interruption_once "$interruption" "$prefix-interrupt-model-recovered.json"
    if [[ -n $interruption_request ]]; then
      manual_follow_up_hidden "$observer" "$task" "$prefix-interrupt" "$interruption_request" "$interruption" "$worker_native"
    fi
    printf '%s\n' 'The pilot observed the reviewer worker become unavailable. After the daemon restarted, the same Grok session answered a fresh prompt.'
  fi
  transcript "$reviewer" "$worker_native" >"$prefix-native.jsonl"
  worker_reply=$(jq -ers --arg reply "$reply_marker" --arg stdout "SWARM_HANDOFF_REVIEWED_EXPORT_A $target_head FAIL" '
    select(([.[] | select(.type == "tool_call" and .record_kind == "result" and .is_error == false and
      (.output | tostring | contains($stdout)))] | length) == 1) |
    [.[] | select(.type == "message" and .role == "assistant" and .text == $reply) | .text] |
      select(length == 1) | .[0]
  ' "$prefix-native.jsonl")
  printf '%s\n' "$worker_reply" | project "$reviewer" artifact publish "$task" --title 'Export A verification' \
    >"$prefix-artifact.json"
  artifact=$(jq -er --arg task "$task" --arg reviewer "$reviewer_id" '
    select(.task == $task and .author == $reviewer and .title == "Export A verification") | .id
  ' "$prefix-artifact.json")

  recipient_shared_ready() {
    project "$observer" status >"$prefix-shared.json" &&
      jq -e --arg job "$worker_job" --arg reviewer "$reviewer_id" --arg pilot "$pilot_id" --arg old "$coord_job_b" \
        --arg task "$task" --arg branch "$branch" --arg repo "$repository" --arg base "$base" '
        (.jobs | length == 3) and ([.jobs[] | select(.task == $task)] | length == 2 and
          any(.[]; .id == $old and .owner == $pilot) and
          any(.[]; .id == $job and .owner == $reviewer and .provider == "grok" and .target.branch == $branch and
            .target.repository == $repo and .target.head == $base and .target.base_head == $base and
            .observation.status == "idle" and .observation.has_session and .observation.worktree == "clean"))
      ' "$prefix-shared.json" >/dev/null
  }
  wait_for 'the witness sees both exact B workers and the reviewer checkout' 100 0.25 recipient_shared_ready
  drive "$reviewer" "$reviewer_native" "DOCKER_HANDOFF_REPORT $peer $artifact" "DOCKER_HANDOFF_REPORTED $worker_job"
  project "$owner" peer show "$peer" >"$prefix-result.json"
  jq -e --arg peer "$peer" --arg job "$worker_job" --arg owner "$pilot_id" --arg reviewer "$reviewer_id" \
    --arg task "$task" --arg head "$target_head" --argjson before "$peer_revision" '
      .id == $peer and .sender == $owner and .recipient == $reviewer and .task == $task and .revision == ($before + 1) and
      .state.status == "answered" and .state.result.shared_job == $job and
      .state.result.summary == ("SWARM_HANDOFF_VERIFIED_EXPORT_A " + $head + " FAIL")
    ' "$prefix-result.json" >/dev/null
  project "$reviewer" coordinator import-status "$peer" >"$prefix-import-after-answer.json"
  cmp "$prefix-import-status.json" "$prefix-import-after-answer.json"
  drive "$owner" "$pilot_native" "DOCKER_HANDOFF_ACK $peer" "DOCKER_HANDOFF_ACCEPTED $worker_job $target_head"
  project "$observer" status >"$prefix-shared.json"
  project "$reviewer" worktree "$worker_job" >"$prefix-worktree.json"
  jq -e --arg job "$worker_job" --arg path "$checkout" --arg branch "$branch" --arg id "$reviewer_id" '
    .job == $job and .owner == $id and .status == "ready" and
      .checkout.worktree == $path and .checkout.branch == $branch and (.checkout.dirty | not)
  ' "$prefix-worktree.json" >/dev/null
  for actor in pilot witness; do
    client=$owner
    if [[ $actor == witness ]]; then client=$observer; fi
    private_watch_denied "recipient-handoff-$actor-private-watch" 'not available|not authorized|forbidden' \
      "$client" job "$worker_job" --local --watch
    docker exec "$client" test ! -e "$checkout"
    if transcript "$client" "$worker_native" >/dev/null 2>&1; then
      fail "Another teammate read the handed-off worker’s private transcript."
    fi
  done
  peer_fixture_reject recipient-handoff-witness-reply.log 'No peer request with that ID' \
    project "$observer" peer show "$peer"
  jq -e --arg path "$checkout" --arg native "$worker_native" --arg peer "$peer" --arg permission "$interaction" \
    --arg import "$import_action" --arg coordinator "$reviewer_creation" \
    --arg key "$(jq -er .receipt.session_key "$prefix-worker.json")" --arg action "$(jq -er .receipt.request_id "$prefix-worker.json")" '
      tostring | [contains($path), contains($native), contains($peer), contains($permission), contains($key), contains($action),
        contains($import), contains($coordinator),
        test("SWARM_HANDOFF_|DOCKER_HANDOFF_")] | any | not
    ' "$prefix-shared.json" >/dev/null
  recipient_pilot_receipts >"$prefix-pilot-after.jsonl"
  cmp "$prefix-pilot-before.jsonl" "$prefix-pilot-after.jsonl"
  jq -n --arg target_head "$target_head" --arg job "$worker_job" --arg task "$task" --arg base "$base" \
    --arg owner "$reviewer_id" --arg peer "$peer" --arg artifact "$artifact" '
      {target_head:$target_head, job:$job, task:$task, owner:$owner, base:$base, peer:$peer, artifact:$artifact,
        observed_value:"FAIL"}
    ' >"$prefix-verification.json"
  printf '%s\n' 'The reviewer imported the exact inbox request and launched one Grok worker. Replay after restart returned the original import receipt.'
  printf '%s\n' 'The pilot received the exact export A failure, worker link, and shared verification artifact.'
}
