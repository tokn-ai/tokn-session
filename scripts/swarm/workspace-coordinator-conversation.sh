# Exercise the Viewer's private conversation path on the provider scenario's real local coordinators.

workspace_coordinator_conversation_call() {
  local client=$1
  shift
  docker exec -i "${provider_env[@]}" "$client" timeout 20 /fixture/out/swarm-workspace-coordinator-conversation \
    --profile-dir /tmp/swarm-profile --state-dir /tmp/swarm-service "$@"
}

workspace_coordinator_conversation_ready() {
  local client=$1 task=$2 request=$3 session=$4 own=$5 other=$6 record=$7
  workspace_coordinator_conversation_call "$client" open "$task" "$request" >"$record" 2>"$record.log" &&
    jq -e --arg task "$task" --arg request "$request" --arg session "$session" --arg provider "$provider" \
      --arg own "$own" --arg other "$other" '
      .conversation.session.session_key as $key |
      .task == $task and .conversation.coordinator_id == $request and .conversation.request_id == $request and
      .conversation.session.session_id == $session and .conversation.session.provider == $provider and
      ($key | type == "string" and length > 0) and .native.session_key == $key and
      any(.transcript.events[]; .type == "message" and .role == "user" and (.summary | contains($own))) and
      any(.transcript.events[]; .type == "message" and .role == "assistant") and
      (tostring | contains($other) | not)
    ' "$record" >/dev/null
}

workspace_coordinator_conversation_denied() {
  local client=$1 task=$2 request=$3 code=$4 record=$5
  if workspace_coordinator_conversation_call "$client" open "$task" "$request" >"$record" 2>"$record.log"; then
    fail 'Another profile opened a private coordinator conversation.'
  fi
  test ! -s "$record"
  grep -Fxq "Error: \"$code\"" "$record.log"
}

workspace_coordinator_conversation_scope() {
  local task=$1 pilot_native=$2 reviewer_native=$3 pilot_marker=$4 reviewer_marker=$5
  local prefix="$evidence_dir/workspace-coordinator-conversation"
  local pilot_request reviewer_request pilot_key reviewer_key client
  pilot_request=$(project "$owner" coordinator status | jq -er .request_id)
  reviewer_request=$(project "$reviewer" coordinator status | jq -er .request_id)
  test "$pilot_request" != "$reviewer_request"

  wait_for 'the pilot’s own Viewer conversation from the shared task' 100 0.25 \
    workspace_coordinator_conversation_ready "$owner" "$task" "$pilot_request" "$pilot_native" \
    "$pilot_marker" "$reviewer_marker" "$prefix-pilot.json"
  wait_for 'the reviewer’s own Viewer conversation from the shared task' 100 0.25 \
    workspace_coordinator_conversation_ready "$reviewer" "$task" "$reviewer_request" "$reviewer_native" \
    "$reviewer_marker" "$pilot_marker" "$prefix-reviewer.json"
  pilot_key=$(jq -er .conversation.session.session_key "$prefix-pilot.json")
  reviewer_key=$(jq -er .conversation.session.session_key "$prefix-reviewer.json")
  test "$pilot_key" != "$reviewer_key"

  workspace_coordinator_conversation_denied "$owner" "$task" "$reviewer_request" coordinator_changed "$prefix-pilot-denied.json"
  workspace_coordinator_conversation_denied "$reviewer" "$task" "$pilot_request" coordinator_changed "$prefix-reviewer-denied.json"
  workspace_coordinator_conversation_denied "$observer" "$task" "$reviewer_request" coordinator_unavailable "$prefix-witness-denied.json"
  for client in pilot reviewer witness; do
    case $client in
      pilot) workspace_coordinator_conversation_call "$owner" snapshot ;;
      reviewer) workspace_coordinator_conversation_call "$reviewer" snapshot ;;
      witness) workspace_coordinator_conversation_call "$observer" snapshot ;;
    esac >"$prefix-$client-shared.json"
    jq -e --arg task "$task" 'any(.tasks[]; .id == $task)' "$prefix-$client-shared.json" >/dev/null
    if grep -Fq -e "$pilot_request" -e "$reviewer_request" -e "$pilot_native" -e "$reviewer_native" \
      -e "$pilot_key" -e "$reviewer_key" -e "$pilot_marker" -e "$reviewer_marker" "$prefix-$client-shared.json"; then
      fail 'Shared Viewer project data exposed a private coordinator conversation.'
    fi
  done
  printf '%s\n' 'Two teammates opened their original private conversations from the same shared task. The other profile and witness could not read them.'
}

workspace_coordinator_conversation_reopen() {
  local client=$1 task=$2 role=$3 own=$4 other=$5
  local prefix="$evidence_dir/workspace-coordinator-conversation-$role"
  local request session
  request=$(jq -er .conversation.request_id "$prefix.json")
  session=$(jq -er .conversation.session.session_id "$prefix.json")
  wait_for 'the original Viewer conversation after daemon restart' 100 0.25 \
    workspace_coordinator_conversation_ready "$client" "$task" "$request" "$session" "$own" "$other" "$prefix-reopened.json"
  jq -es 'map(.conversation.session | {provider, session_id, session_key}) | .[0] == .[1]' \
    "$prefix.json" "$prefix-reopened.json" >/dev/null
  printf '%s\n' 'The Viewer reopened the same private transcript after the local daemon restarted.'
}

workspace_coordinator_conversation_pending() {
  local client=$1 task=$2 request=$3 response=$4 record=$5
  workspace_coordinator_conversation_call "$client" open "$task" "$request" >"$record" 2>"$record.log" &&
    jq -e --argjson response "$response" '
      .native.runtime_id == $response.runtime_id and .native.instance_id == $response.instance_id and
      any(.native.interactions[]; .kind == "permission" and .interaction_id == $response.interaction_id and
        (.response_pending | not) and (.permission_decisions | index($response.response.decision) != null))
    ' "$record" >/dev/null
}

workspace_coordinator_conversation_answer() {
  local client=$1 task=$2 response=$3 label=$4
  local prefix="$evidence_dir/workspace-coordinator-conversation-reviewer"
  local request
  request=$(jq -er .conversation.request_id "$prefix.json")
  wait_for 'the exact native permission in the private Viewer conversation' 100 0.25 \
    workspace_coordinator_conversation_pending "$client" "$task" "$request" "$response" "$prefix-$label.json"
  jq -es 'map(.conversation.session | {provider, session_id, session_key}) | .[0] == .[1]' \
    "$prefix.json" "$prefix-$label.json" >/dev/null
  workspace_coordinator_conversation_call "$observer" snapshot >"$prefix-$label-shared.json"
  jq -e --argjson response "$response" '
    [.. | strings] | all(. != $response.runtime_id and . != $response.instance_id and . != $response.interaction_id)
  ' "$prefix-$label-shared.json" >/dev/null
  workspace_coordinator_conversation_call "$client" answer "$task" "$request" <<<"$response" |
    tee "$prefix-$label-answer.json" |
    jq -e --argjson response "$response" '.request_id == $response.request_id and .status == "accepted"' >/dev/null
  printf '%s\n' 'The Viewer answered the private native permission and the shared task exposed no interaction identifiers.'
}
