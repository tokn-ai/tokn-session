# Exercise automatic OpenCode peer delivery on the original reviewer coordinator.

opencode_route_model_audit() {
  docker exec "$owner" /fixture/out/bun -e '
    const response = await fetch("http://127.0.0.1:7670/opencode-peer-route-audit/" + process.argv[1]);
    if (!response.ok) process.exit(1);
    console.log(await response.text());
  ' "$1"
}

opencode_route_reply_held() {
  docker exec "$reviewer" cat "$gate/accepted.json" >"$prefix-relay.json" 2>/dev/null &&
    jq -e '.requests == 1 and .forwarded == 1 and (.status == "accepted" or .status == "pending")' \
      "$prefix-relay.json" >/dev/null
}

opencode_route_control() {
  SWARM_FIXTURE_PROJECT_PROFILE=/tmp/swarm-opencode-route-control project "$observer" "$@"
}

verify_unrouted_opencode_peers() {
  local control
  for control in "$plain" "$wrong_sender" "$wrong_task" "$wrong_recipient"; do
    if [[ $control == "$wrong_sender" ]]; then
      opencode_route_control peer show "$control"
    else
      project "$owner" peer show "$control"
    fi | jq -e --arg id "$control" '.id == $id and .revision == 1 and .state.status == "pending"' >/dev/null
    opencode_route_model_audit "$control" | jq -e '.turns == 0 and .answers == 0 and .prompt == null' >/dev/null
  done
}

run_opencode_peer_route() {
  local prefix="$evidence_dir/opencode-peer-route"
  local selected plain wrong_sender wrong_task wrong_recipient coordinator project_id record gate action parked response
  local instance runtime_id view
  selected=$(new_id)
  plain=$(new_id)
  wrong_sender=$(new_id)
  wrong_task=$(new_id)
  wrong_recipient=$(new_id)
  project_id=$(project "$reviewer" status | jq -er .project_id)
  opencode_coordinator_ready "$reviewer" "$prefix-coordinator-before.json"
  coordinator=$(jq -er --arg native "$reviewer_native" '
    select(.native_session_id == $native) | .request_id
  ' "$prefix-coordinator-before.json")
  project "$reviewer" coordinator requests >"$prefix-runtime-before.json"
  instance=$(jq -er 'select(.interactions == []) | .instance_id | strings' "$prefix-runtime-before.json")
  runtime_id=$(jq -er '.runtime_id | strings' "$prefix-runtime-before.json")
  record="/tmp/swarm-service/coordinators/$project_id/$reviewer_id/peer-import-$selected.json"
  gate="/tmp/swarm-peer-route-$selected"
  invite route-control "$observer" /tmp/swarm-opencode-route-control

  project "$owner" peer request "$team_task" --to observer --kind verify --request-id "$plain" \
    --note "OPENCODE_SWARM_ROUTE_UNMARKED $plain" >/dev/null
  opencode_route_control peer request "$team_task" --to observer --kind verify --request-id "$wrong_sender" \
    --note "OPENCODE_SWARM_ROUTE_WRONG_SENDER $wrong_sender" >/dev/null
  opencode_route_control peer route "$wrong_sender" --at 1 >/dev/null
  project "$owner" peer request provider-dispatch --to observer --kind verify --request-id "$wrong_task" \
    --note "OPENCODE_SWARM_ROUTE_WRONG_TASK $wrong_task" >/dev/null
  project "$owner" peer route "$wrong_task" --at 1 >/dev/null
  project "$owner" peer request "$team_task" --to route-control --kind verify --request-id "$wrong_recipient" \
    --note "OPENCODE_SWARM_ROUTE_WRONG_RECIPIENT $wrong_recipient" >/dev/null
  project "$owner" peer route "$wrong_recipient" --at 1 >/dev/null
  project "$owner" peer request "$team_task" --to observer --kind verify --request-id "$selected" \
    --note "OPENCODE_SWARM_ROUTE_MARKED $selected" >"$prefix-pending.json"
  jq -e --arg peer "$selected" --arg sender "$pilot_id" --arg recipient "$reviewer_id" --arg task "$team_task" '
    .id == $peer and .sender == $sender and .recipient == $recipient and .task == $task and
    .revision == 1 and .state.status == "pending"
  ' "$prefix-pending.json" >/dev/null
  peer_fixture_reject opencode-peer-route-witness-show.log 'no peer request|not available|forbidden' \
    project "$observer" peer show "$selected"

  start_fixture_reply_relay "$reviewer" "$gate" peer-route "$selected" "$record"
  project "$reviewer" coordinator peer-route start --from pilot --task "$team_task" >"$prefix-start.json"
  jq -e '.status == "watching" and .peer_request == null' "$prefix-start.json" >/dev/null
  verify_unrouted_opencode_peers
  opencode_route_model_audit "$selected" | jq -e '.turns == 0' >/dev/null
  project "$owner" peer route "$selected" --at 1 >"$prefix-marked.json"
  jq -es 'length == 2 and .[0] == .[1]' "$prefix-pending.json" "$prefix-marked.json" >/dev/null
  wait_for 'the acknowledgement of the exact queued OpenCode input is held' 160 0.25 opencode_route_reply_held
  project "$reviewer" coordinator import-status "$selected" >"$prefix-claim.json"
  action=$(jq -er --arg peer "$selected" --arg coordinator "$coordinator" '
    select(.peer_request == $peer and .coordinator == $coordinator and .peer_revision == 1 and .status == "claimed") |
    .action_id | select(test("^[a-f0-9-]{36}$"))
  ' "$prefix-claim.json")
  jq -e --arg action "$action" '.request_id == $action' "$prefix-relay.json" >/dev/null
  docker exec "$reviewer" cat "$record" | jq -e --arg action "$action" '
    select(.action_id == $action and .input.routed and .input.delivery_mode == "queue") |
    {peer_request, action_id, coordinator, delivery_mode: .input.delivery_mode}
  ' >"$prefix-queue-evidence.json"
  wait_for 'the original OpenCode daemon retains the exact queued input receipt' 60 0.25 \
    retained_native_input "$coordinator" "$action" "opencode-peer-route-audit/$selected" queue "$record" opencode \
    >"$prefix-native-before.json"

  parked=$(peer_route_process park)
  wait_for 'the original OpenCode route child is parked' 40 0.25 peer_route_parked
  peer_route_process kill "$parked" >"$prefix-killed.json"
  wait_for 'the original OpenCode route child exited' 40 0.25 peer_route_absent
  project "$reviewer" coordinator import-status "$selected" >"$prefix-interrupted.json"
  jq -es 'length == 2 and .[0] == .[1]' "$prefix-claim.json" "$prefix-interrupted.json" >/dev/null
  project "$reviewer" coordinator peer-route start --from pilot --task "$team_task" >"$prefix-restart.json"
  wait_for 'the route recovers the original queued action' 80 0.25 \
    peer_route_delivered "$selected" "$action" "$prefix-delivered.json"
  project "$reviewer" coordinator import-status "$selected" >"$prefix-recovered.json"
  jq -es 'length == 2 and (.[0] | .status = "delivered") == .[1]' \
    "$prefix-claim.json" "$prefix-recovered.json" >/dev/null
  retained_native_input "$coordinator" "$action" "opencode-peer-route-audit/$selected" queue "$record" opencode |
    jq -es 'length == 2 and .[0] == .[1]' "$prefix-native-before.json" - >/dev/null
  fixture_reply_audit "$reviewer" "$gate/accepted.json" "$prefix-relay-after.json" "$action" \
    "$(jq -er .status "$prefix-relay.json")" 1
  stop_fixture_reply_relay "$reviewer" "$gate"

  wait_for 'the routed turn asks to answer through the native OpenCode tool' 120 0.25 \
    opencode_coordinator_asks "$reviewer" answer_peer "$prefix-permission.json"
  response=$(jq -ce --arg id "$(new_id)" '
    . as $attention | first(.interactions[] | select(.kind == "permission" and (.title | endswith("_answer_peer")))) |
    {type:"rpc",request_id:$id,runtime_id:$attention.runtime_id,instance_id:$attention.instance_id,
      interaction_id,response:{type:"permission",decision:"allow_once"}}
  ' "$prefix-permission.json")
  project "$reviewer" coordinator answer <<<"$response" >"$prefix-permission-answer.json"
  jq -e '.status == "accepted" or .status == "pending"' "$prefix-permission-answer.json" >/dev/null
  wait_for 'the original reviewer completes the routed answer' 120 0.25 \
    opencode_transcript_message "$reviewer" "$reviewer_native" assistant OPENCODE_SWARM_RESULT_routed_answer
  project "$owner" peer show "$selected" >"$prefix-answer.json"
  jq -e --arg peer "$selected" --arg sender "$pilot_id" --arg recipient "$reviewer_id" '
    .id == $peer and .sender == $sender and .recipient == $recipient and .revision == 2 and
    .state.status == "answered" and .state.result.summary == ("OPENCODE_SWARM_ROUTE_RESULT " + $peer)
  ' "$prefix-answer.json" >/dev/null
  opencode_route_model_audit "$selected" >"$prefix-model.json"
  jq -e '.turns == 1 and .answers == 1' "$prefix-model.json" >/dev/null
  opencode_transcript_message "$reviewer" "$reviewer_native" user "OPENCODE_SWARM_ROUTE_MARKED $selected"
  verify_unrouted_opencode_peers
  wait_for 'the original scoped coordinator returns idle' 120 0.25 \
    opencode_coordinator_ready "$reviewer" "$prefix-coordinator-after.json"
  jq -e --arg request "$coordinator" --arg native "$reviewer_native" '
    .request_id == $request and .native_session_id == $native
  ' "$prefix-coordinator-after.json" >/dev/null
  project "$reviewer" coordinator requests | jq -e --arg instance "$instance" --arg runtime "$runtime_id" '
    .instance_id == $instance and .runtime_id == $runtime and .interactions == []
  ' >"$prefix-runtime-after.json"

  for view in status attention 'peer inbox' "task $team_task" "timeline $team_task"; do
    local -a command
    read -r -a command <<<"$view"
    project "$observer" "${command[@]}" >"$prefix-shared-${command[0]}.json"
  done
  jq -e '.requests == []' "$prefix-shared-peer.json" >/dev/null
  peer_fixture_reject opencode-peer-route-witness-import.log 'start a private coordinator|no peer request|not available|forbidden' \
    project "$observer" coordinator import-status "$selected"
  if grep -Fq -e "$reviewer_native" -e "$coordinator" -e "$instance" -e "$action" -e "$selected" \
    -e OPENCODE_SWARM_ROUTE_ "$prefix-shared-"*.json "$evidence_dir/opencode-peer-route-witness-"*.log; then
    fail 'The witness saw private OpenCode peer routing evidence.'
  fi
  project "$reviewer" coordinator peer-route stop >/dev/null
  printf '%s\n' 'The original OpenCode reviewer recovered one queued peer input and answered the pilot through its native tool.'
}
