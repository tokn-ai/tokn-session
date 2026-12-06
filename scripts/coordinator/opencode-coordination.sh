# The direct OpenCode scenario has already started the shared project and model.

opencode_transcript() {
  local client=$1 session=$2
  docker exec "${provider_env[@]}" "$client" /fixture/out/tokn-session show --source opencode --format jsonl "$session"
}

opencode_transcript_message() {
  opencode_transcript "$1" "$2" | jq -es --arg role "$3" --arg marker "$4" '
    [.[] | select(.type == "message" and .role == $role and (.text // "" | contains($marker)))] |
    length == 1
  ' >/dev/null
}

opencode_coordinator_ready() {
  project "$1" coordinator status >"$2"
  jq -e '
    .source == "opencode" and .status == "idle" and .first_input == "accepted" and .tool_access == "enabled" and
    (.native_session_id | startswith("ses_"))
  ' "$2" >/dev/null
}

opencode_start_coordinator() {
  local client=$1 name=$2 cwd=$3 record=$4 teammate=${5:-}
  local initial="OPENCODE_SWARM_${name}_PRIVATE_INITIAL"$'\n'
  if [[ ${workspace_coordinator_start_enabled:-0} == 1 && -n $teammate ]]; then
    workspace_coordinator_start "$client" "$cwd" "$initial" "$teammate"
    project "$client" coordinator status >"$record.start"
  else
    printf '%s' "$initial" | project "$client" coordinator start --source opencode --tools --cwd "$cwd" >"$record.start"
  fi
  wait_for 'the same private OpenCode coordinator' 160 0.25 opencode_coordinator_ready "$client" "$record"
  local session
  session=$(jq -er .native_session_id "$record")
  wait_for 'the private OpenCode coordinator reply' 120 0.25 \
    opencode_transcript_message "$client" "$session" assistant "OPENCODE_SWARM_$name"_READY
  opencode_transcript_message "$client" "$session" user "OPENCODE_SWARM_$name"_PRIVATE_INITIAL
}

opencode_coordinator_asks() {
  local client=$1 suffix=$2 record=$3
  project "$client" coordinator requests >"$record" 2>/dev/null &&
    jq -e --arg action "^swarm_[0-9a-f]{32}_$suffix\$" '
      [.interactions[] | select(.kind == "permission" and (.response_pending | not) and
        (.title | test($action)) and (.permission_decisions | sort) == ["allow_once","deny"])] |
      length == 1
    ' "$record" >/dev/null
}

opencode_coordinator_lacks_task() {
  project "$observer" status | jq -e --arg task "$1" 'all(.tasks[]; .id != $task)' >/dev/null
}

opencode_peer_runtime() {
  docker exec "${provider_env[@]}" "$1" /fixture/out/tokn-session runtime status "$2" 2>/dev/null
}

opencode_peer_permission_or_not_sent() {
  jq -e '.status == "not_sent"' "$4" >/dev/null 2>&1 ||
    opencode_coordinator_asks "$1" "$2" "$3"
}

record_opencode_peer_send() {
  local client=$1 native=$2 record=$3 instance=$4 request=$5 before=$6 before_count=$7 outcome=$8
  local after hint coordinator receipt send observed model_count
  after=$(opencode_peer_runtime "$client" "$instance") || after='{}'
  hint=$(project "$client" coordinator requests 2>/dev/null) || hint='{}'
  coordinator=$(project "$client" coordinator status 2>/dev/null) || coordinator='{}'
  receipt=$(project "$client" coordinator send-status "$request" 2>/dev/null) || receipt='{}'
  send=$(jq -ce 'objects' "$record-send.json" 2>/dev/null) || send='{}'
  observed=$(jq -ce 'objects' "$record-permission.json" 2>/dev/null) || observed=$hint
  model_count=$(opencode_model_audit | jq -er '.peer_prompt_arrivals | numbers') || model_count=null
  printf '%s\n' "$before" "$after" "$hint" "$coordinator" "$receipt" "$send" "$observed" |
    jq -s --arg native "$native" --arg instance "$instance" --arg outcome "$outcome" \
    --argjson start "$before_count" --argjson finish "$model_count" '
    def send_state: select(IN("accepted","pending","not_sent","unknown"));
    def runtime_state: select(IN("connected","disconnected","recovery_required","closing"));
    def disconnect_state: if type == "object" then {
      cause: (.cause | select(IN("event_stream_unavailable","event_stream_ended","event_stream_timed_out",
        "event_stream_interrupted","invalid_event_stream","activity_read_rejected")) // "unknown"),
      owned_process: (.owned_process | select(IN("running","exited","unknown")) // null)
    } else null end;
    . as [$before, $after, $hint, $coordinator, $receipt, $send, $observed] |
    ($hint.runtime_recovery | select(.instance_id == $instance) // {}) as $recovery |
    {
      outcome: $outcome,
      send_status: ($send.status | send_state // null),
      receipt_status: ($receipt.status | send_state // null),
      before_status: ($before.runtime.status | runtime_state // null),
      after_status: ($after.runtime.status | runtime_state // null),
      same_instance: ($after.runtime.instance_id == $instance),
      same_native_session: ($coordinator.native_session_id == $native),
      retained_sessions: ($recovery.retained_sessions | numbers // null),
      disconnect: ((($after.runtime | select(.instance_id == $instance) | .disconnect) // $recovery.disconnect) | disconnect_state),
      matching_permission_count: ([$observed | select(.instance_id == $instance) | .interactions[]? | select(
        .kind == "permission" and (.title | test("^swarm_[0-9a-f]{32}_request_peer$")))] | length),
      model_prompt_delta: (if $finish == null then null else $finish - $start end)
    }' >"$record-diagnostic.json"
}

opencode_coordinator_turn() {
  local client=$1 native=$2 phase=$3 suffix=$4 decision=$5 message=$6
  local send_pid response peer_instance peer_request peer_before peer_model_count
  local -a send_options=()
  local record="$evidence_dir/opencode-coordinator-$phase"
  if [[ $phase == request ]]; then
    peer_instance=$(jq -er .instance_id "$evidence_dir/opencode-coordinator-plan_allow-permission.json")
    peer_request=$(new_id)
    peer_before=$(opencode_peer_runtime "$client" "$peer_instance") || peer_before='{}'
    peer_model_count=$(opencode_model_audit | jq -er '.peer_prompt_arrivals | numbers')
    send_options=(--request-id "$peer_request")
  fi
  printf '%s\n' "$message" | project "$client" coordinator send "${send_options[@]}" >"$record-send.json" &
  send_pid=$!
  if [[ $phase == request ]]; then
    if ! wait_for "the native OpenCode $suffix permission" 140 0.25 \
      opencode_peer_permission_or_not_sent "$client" "$suffix" "$record-permission.json" "$record-send.json" ||
      jq -e '.status == "not_sent"' "$record-send.json" >/dev/null 2>&1; then
      record_opencode_peer_send "$client" "$native" "$record" "$peer_instance" "$peer_request" \
        "$peer_before" "$peer_model_count" "permission_unavailable"
      fail 'The native OpenCode peer permission was unavailable. The private diagnostic preserves the original send.'
    fi
  else
    wait_for "the native OpenCode $suffix permission" 140 0.25 \
      opencode_coordinator_asks "$client" "$suffix" "$record-permission.json"
  fi
  response=$(jq -ce --arg id "$(new_id)" --arg action "^swarm_[0-9a-f]{32}_$suffix\$" --arg decision "$decision" '
    . as $attention | first(.interactions[] | select(.kind == "permission" and (.title | test($action)))) |
    {type:"rpc", request_id:$id, runtime_id:$attention.runtime_id, instance_id:$attention.instance_id,
      interaction_id, response:{type:"permission",decision:$decision}}
  ' "$record-permission.json")
  if [[ $phase == plan_* ]]; then
    opencode_coordinator_lacks_task "$team_task"
  fi
  if [[ $phase == plan_deny ]]; then
    if project "$observer" coordinator answer <<<"$response" >"$record-outsider.log" 2>&1; then
      fail 'The witness answered the pilot’s private native permission.'
    fi
    grep -Eiq 'start a private coordinator|not available|forbidden' "$record-outsider.log"
  fi
  if [[ ${workspace_coordinator_conversation:-0} == 1 && $phase == answer ]]; then
    workspace_coordinator_conversation_answer "$client" "$team_task" "$response" permission
  else
    project "$client" coordinator answer <<<"$response" >"$record-answer.json"
    jq -e '.status == "accepted" or .status == "pending"' "$record-answer.json" >/dev/null
  fi
  wait "$send_pid"
  jq -e '.status == "accepted" or .status == "pending"' "$record-send.json" >/dev/null
  wait_for "the native OpenCode $phase turn settles" 160 0.25 \
    opencode_coordinator_ready "$client" "$record-after.json"
  if [[ $decision == allow_once ]]; then
    wait_for "the native OpenCode $phase tool result" 120 0.25 \
      opencode_transcript_message "$client" "$native" assistant "OPENCODE_SWARM_RESULT_$phase"
  fi
  jq -e --arg native "$native" '.native_session_id == $native' "$record-after.json" >/dev/null
  if [[ $phase == request ]]; then
    record_opencode_peer_send "$client" "$native" "$record" "$peer_instance" "$peer_request" \
      "$peer_before" "$peer_model_count" "accepted"
    jq -e '.send_status == "accepted" and .receipt_status == "accepted" and
      .before_status == "connected" and .after_status == "connected" and
      .same_instance and .same_native_session and .disconnect == null and
      .matching_permission_count == 1 and .model_prompt_delta > 0
    ' "$record-diagnostic.json" >/dev/null
  fi
}

opencode_coordinator_worker_receipt() {
  project "$owner" job "$1" --local >"$2"
  jq -e '
    .receipt.provider == "opencode" and .receipt.status == "idle" and .receipt.creation_input_state == "accepted" and
    (.receipt.session_id | startswith("ses_"))
  ' "$2" >/dev/null
}

run_opencode_coordination() {
  local team_task=opencode-team-worker
  local coordination_cwd=/tmp/swarm-opencode-coordinator checkout=/tmp/swarm-opencode-team-worker
  local model_state=/tmp/opencode-fixture pilot_native reviewer_native worker_native reviewer_id pilot_id peer job head revision
  local client base prior_action replay_action
  local pilot="$evidence_dir/opencode-coordinator-pilot.json" reviewer_record="$evidence_dir/opencode-coordinator-reviewer.json"
  local worker_record="$evidence_dir/opencode-coordinator-worker.json" replay="$evidence_dir/opencode-coordinator-worker-replay.json"

  # Each profile keeps its own database and configuration. The containers share only the model's loopback.
  docker exec "$owner" tar -C "$model_state" -cf - opencode.json models.json |
    docker exec -i "$reviewer" sh -eu -c '
      umask 077
      mkdir -p "$1/home" "$1/config" "$1/data" "$1/cache" "$1/state"
      tar -C "$1" -xf -
    ' sh "$model_state"
  for client in "$owner" "$reviewer"; do
    docker exec "$client" sh -eu -c '
      mkdir "$1"
      printf "%s\n" "$2" >"$1/opencode.json"
    ' sh "$coordination_cwd" '{"permissions":[{"action":"*","resource":"*","effect":"allow"}]}'
  done
  observer=$(start_runtime "container:$owner")
  invite witness "$observer"
  project "$observer" status >"$evidence_dir/opencode-coordinator-before.json"
  pilot_id=$(jq -er '.members[] | select(.name == "pilot") | .id' "$evidence_dir/opencode-coordinator-before.json")
  reviewer_id=$(jq -er '.members[] | select(.name == "observer") | .id' "$evidence_dir/opencode-coordinator-before.json")
  revision=$(jq -er .board_revision "$evidence_dir/opencode-coordinator-before.json")

  opencode_start_coordinator "$owner" PILOT "$coordination_cwd" "$pilot" pilot
  opencode_start_coordinator "$reviewer" REVIEWER "$coordination_cwd" "$reviewer_record" reviewer
  pilot_native=$(jq -er .native_session_id "$pilot")
  reviewer_native=$(jq -er .native_session_id "$reviewer_record")
  test "$pilot_native" != "$reviewer_native"
  if [[ ${workspace_coordinator_start_enabled:-0} == 1 ]]; then
    workspace_coordinator_start_verify_profiles "$pilot_native" "$reviewer_native" \
      OPENCODE_SWARM_PILOT_PRIVATE_INITIAL OPENCODE_SWARM_REVIEWER_PRIVATE_INITIAL
  fi
  opencode_coordinator_turn "$owner" "$pilot_native" plan_deny add_task deny "OPENCODE_SWARM_PLAN deny $revision"
  opencode_coordinator_lacks_task "$team_task"
  opencode_coordinator_turn "$owner" "$pilot_native" plan_allow add_task allow_once "OPENCODE_SWARM_PLAN allow $revision"
  project "$observer" status | jq -e --arg task "$team_task" '
    any(.tasks[]; .id == $task and .assignee == "pilot" and .prompt == "OPENCODE_SWARM_WORKER_PROMPT")
  ' >/dev/null
  if [[ ${workspace_coordinator_conversation:-0} == 1 ]]; then
    workspace_coordinator_conversation_scope "$team_task" "$pilot_native" "$reviewer_native" \
      OPENCODE_SWARM_PILOT_PRIVATE_INITIAL OPENCODE_SWARM_REVIEWER_PRIVATE_INITIAL
  fi

  peer=$(new_id)
  opencode_coordinator_turn "$owner" "$pilot_native" request request_peer allow_once "OPENCODE_SWARM_REQUEST $reviewer_id $peer"
  project "$reviewer" peer show "$peer" >"$evidence_dir/opencode-coordinator-peer-request.json"
  revision=$(jq -er --arg peer "$peer" --arg pilot "$pilot_id" --arg reviewer "$reviewer_id" --arg task "$team_task" '
    select(.id == $peer and .sender == $pilot and .recipient == $reviewer and .task == $task and
      .state.status == "pending" and .note == "OPENCODE_SWARM_PEER_PRIVATE_NOTE") | .revision
  ' "$evidence_dir/opencode-coordinator-peer-request.json")
  if project "$observer" peer show "$peer" >"$evidence_dir/opencode-coordinator-peer-denied.log" 2>&1; then
    fail 'The witness read the private OpenCode peer request.'
  fi
  grep -Eiq 'no peer request|not available|forbidden' "$evidence_dir/opencode-coordinator-peer-denied.log"
  opencode_coordinator_turn "$reviewer" "$reviewer_native" answer answer_peer allow_once "OPENCODE_SWARM_ANSWER $peer $revision"
  project "$owner" peer show "$peer" >"$evidence_dir/opencode-coordinator-peer-result.json"
  jq -e --arg peer "$peer" --arg reviewer "$reviewer_id" --argjson before "$revision" '
    .id == $peer and .recipient == $reviewer and .revision == ($before + 1) and .state.status == "answered" and
    .state.result.summary == "OPENCODE_SWARM_PEER_PRIVATE_RESULT"
  ' "$evidence_dir/opencode-coordinator-peer-result.json" >/dev/null

  opencode_coordinator_turn "$owner" "$pilot_native" launch_ungranted start_worker allow_once "OPENCODE_SWARM_LAUNCH ungranted"
  project "$observer" status | jq -e --arg task "$team_task" 'all(.jobs[]; .task != $task)' >/dev/null
  docker exec "$owner" git -C /tmp/swarm-provider-repo worktree add -q -b "$team_task" "$checkout" dev
  head=$(docker exec "$owner" git -C "$checkout" rev-parse HEAD)
  base=$(docker exec "$owner" git -C "$checkout" rev-parse refs/heads/dev)
  project "$owner" coordinator allow-worker --task "$team_task" --source opencode --cwd "$checkout" --base dev --remote origin \
    >"$evidence_dir/opencode-coordinator-worker-grant.json"
  job=$(jq -er --arg task "$team_task" --arg path "$checkout" --arg head "$head" --arg base "$base" '
    select(.grant.task == $task and .grant.provider == "opencode" and .grant.branch == $task and
      .grant.base_ref == "refs/heads/dev" and .grant.head == $head and .grant.base_head == $base and
      .grant.repository == "fixture-owner/swarm-providers" and .target.worktree == $path and .target.dirty == false) | .grant.job_id
  ' "$evidence_dir/opencode-coordinator-worker-grant.json")
  opencode_coordinator_turn "$owner" "$pilot_native" launch_approved start_worker allow_once "OPENCODE_SWARM_LAUNCH approved"
  wait_for 'the human-granted OpenCode worker settles' 160 0.25 opencode_coordinator_worker_receipt "$job" "$worker_record"
  worker_native=$(jq -er .receipt.session_id "$worker_record")
  test "$worker_native" != "$pilot_native"
  test "$worker_native" != "$reviewer_native"
  wait_for 'the exact OpenCode worker replies' 120 0.25 \
    opencode_transcript_message "$owner" "$worker_native" assistant OPENCODE_SWARM_WORKER_READY
  opencode_transcript_message "$owner" "$worker_native" user OPENCODE_SWARM_WORKER_PROMPT

  docker exec "${provider_env[@]}" "$owner" /fixture/out/tokn-session daemon stop >/dev/null
  opencode_start_coordinator "$owner" PILOT "$coordination_cwd" "$pilot.restarted"
  jq -es '.[0].request_id == .[1].request_id and .[0].native_session_id == .[1].native_session_id' "$pilot" "$pilot.restarted" >/dev/null
  if [[ ${workspace_coordinator_conversation:-0} == 1 ]]; then
    workspace_coordinator_conversation_reopen "$owner" "$team_task" pilot \
      'OPENCODE_SWARM_LAUNCH approved' OPENCODE_SWARM_REVIEWER_PRIVATE_INITIAL
  fi
  opencode_coordinator_turn "$owner" "$pilot_native" launch_replay start_worker allow_once "OPENCODE_SWARM_LAUNCH replay"
  wait_for 'the replay keeps the original OpenCode worker' 160 0.25 opencode_coordinator_worker_receipt "$job" "$replay"
  jq -es '
    map(.receipt | {request_id, session_id, session_key}) | .[0] == .[1] and (.[0].session_key | type == "string")
  ' "$worker_record" "$replay" >/dev/null
  opencode_transcript_message "$owner" "$worker_native" user OPENCODE_SWARM_WORKER_PROMPT
  prior_action=$(jq -er '.interactions[] | select(.kind == "permission") | .title' "$evidence_dir/opencode-coordinator-launch_approved-permission.json")
  replay_action=$(jq -er '.interactions[] | select(.kind == "permission") | .title' "$evidence_dir/opencode-coordinator-launch_replay-permission.json")
  test "$prior_action" != "$replay_action"

  project "$observer" status >"$evidence_dir/opencode-coordinator-shared.json"
  jq -e --arg task "$team_task" --arg job "$job" --arg pilot "$pilot_native" --arg reviewer "$reviewer_native" \
    --arg worker "$worker_native" --arg path "$checkout" --arg peer "$peer" '
      ([.jobs[] | select(.task == $task)] | length == 1 and .[0].id == $job and .[0].target.branch == $task) and
      (tostring | [. | contains($pilot), contains($reviewer), contains($worker), contains($path), contains($peer),
        test("OPENCODE_SWARM_.*PRIVATE_(INITIAL|NOTE|RESULT)")] | any | not)
    ' "$evidence_dir/opencode-coordinator-shared.json" >/dev/null
  project "$observer" peer inbox | jq -e '.requests == []' >/dev/null
  if opencode_transcript "$observer" "$pilot_native" >/dev/null 2>&1 ||
    opencode_transcript "$observer" "$reviewer_native" >/dev/null 2>&1; then
    fail 'The witness opened another profile’s private OpenCode history.'
  fi
  opencode_model_audit >"$evidence_dir/opencode-coordinator-model-audit.json"
  jq -e '
    .coordinator_tools | map(.turn) | sort ==
      ["answer","launch_approved","launch_replay","launch_ungranted","plan_allow","plan_deny","request"]
  ' "$evidence_dir/opencode-coordinator-model-audit.json" >/dev/null
  if [[ $opencode_peer_route == 1 ]]; then
    run_opencode_peer_route
  fi
  if [[ ${SWARM_FIXTURE_OPENCODE_SEND_RECOVERY:-0} == 1 ]]; then
    exercise_opencode_coordinator_send_recovery "$reviewer" "$reviewer_native"
  fi
  if [[ ${SWARM_FIXTURE_TASK_INTAKE:-0} == 1 ]]; then
    run_task_intake "$reviewer" "$reviewer_native"
  fi
  if [[ $workspace_task_intake == 1 ]]; then
    run_workspace_task_intake "$reviewer" "$reviewer_native"
  fi
  printf '%s\n' 'Two private native OpenCode coordinators used scoped Swarm tools, exchanged a peer result, and replayed one human-granted worker after restart.'
}
