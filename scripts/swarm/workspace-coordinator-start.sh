# Exercise Viewer coordinator setup on the same clients used by the provider scenario.

workspace_coordinator_start_call() {
  local client=$1
  shift
  local -a command=(/fixture/out/swarm-workspace-coordinator-start --profile-dir /tmp/swarm-profile --state-dir /tmp/swarm-service)
  if [[ -n ${SWARM_FIXTURE_COORDINATOR_START_PID_FILE:-} ]]; then
    command=(sh -eu -c 'printf "%s\n" "$$" >"$1"; shift; exec "$@"' sh "$SWARM_FIXTURE_COORDINATOR_START_PID_FILE" "${command[@]}")
  fi
  docker exec -i "${provider_env[@]}" "$client" "${command[@]}" "$@"
}

workspace_coordinator_start_ready() {
  local client=$1 request=$2 record=$3
  workspace_coordinator_start_call "$client" status --request-id "$request" >"$record" &&
    jq -e --arg request "$request" --arg provider "$provider" '
      .request_id == $request and .provider == $provider and .tools_enabled and .status == "ready"
    ' "$record" >/dev/null
}

workspace_coordinator_start_previewed() {
  jq -e '.request_id | strings' "$1" >/dev/null 2>&1
}

workspace_coordinator_start() {
  local client=$1 checkout=$2 initial=$3 teammate=$4
  local prefix="$evidence_dir/workspace-coordinator-start-$teammate" repository=fixture-owner/private-coordinators
  local executable=/fixture/out/swarm-workspace-coordinator-start branch=coordinator
  local base board gate launch_pid request relay_gate identity rejected result=0
  docker exec "$client" sh -eu -c '
    git init -q -b dev "$1"
    git -C "$1" add --all
    git -C "$1" -c user.name="Swarm Fixture" -c user.email=swarm-fixture@example.invalid \
      -c commit.gpgsign=false -c core.hooksPath=/dev/null commit -q --allow-empty -m "Prepare the private coordinator checkout"
    git -C "$1" switch -q -c "$2"
    git -C "$1" remote add origin "https://github.com/$3.git"
  ' sh "$checkout" "$branch" "$repository"
  base=$(docker exec "$client" git -C "$checkout" rev-parse HEAD)
  board=$(workspace_coordinator_start_call "$client" snapshot | jq -er .board_revision)
  gate="/tmp/swarm-coordinator-preview-$(new_id)"
  docker exec "$client" sh -eu -c 'umask 077; mkdir "$1"' sh "$gate"
  local -a selection=(--provider "$provider" --checkout-path "$checkout" --base dev --remote origin --tools-enabled --board-revision "$board")

  if [[ $teammate == reviewer ]]; then
    printf '%s' "$initial" | workspace_coordinator_start_call "$client" launch "${selection[@]}" --confirm-file "$gate/stale" \
      >"$prefix-stale.jsonl" 2>"$prefix-stale.log" &
    rejected=$!
    wait_for 'the coordinator checkout preview' 80 0.25 workspace_coordinator_start_previewed "$prefix-stale.jsonl"
    docker exec "$client" sh -eu -c 'printf "checkout changed after preview\n" >"$1/fixture-dirty"; touch "$2"' \
      sh "$checkout" "$gate/stale"
    if wait "$rejected"; then fail 'Coordinator start accepted a checkout that changed after preview.'; fi
    grep -Fxq 'Error: "coordinator_start_changed"' "$prefix-stale.log"
    jq -es 'length == 1' "$prefix-stale.jsonl" >/dev/null
    workspace_coordinator_start_call "$client" coordinator | jq -e '. == null' >/dev/null
    docker exec "$client" rm -- "$checkout/fixture-dirty"

    docker exec -d "${provider_env[@]}" "$client" /fixture/out/tokn-session daemon
    wait_for 'the original local coordinator daemon' 120 0.25 docker exec "$client" \
      test -s /tmp/native-home/.tokn/sessions/viewer/daemon-control.json
  fi

  local -a launch=(launch "${selection[@]}" --confirm-file "$gate/confirm")
  printf '%s' "$initial" | SWARM_FIXTURE_COORDINATOR_START_PID_FILE="$gate/launch.pid" \
    workspace_coordinator_start_call "$client" "${launch[@]}" >"$prefix-launch.jsonl" 2>"$prefix-launch.log" &
  launch_pid=$!
  wait_for 'the private coordinator start preview' 80 0.25 workspace_coordinator_start_previewed "$prefix-launch.jsonl"
  jq -es --arg provider "$provider" --arg checkout "$checkout" --arg base "$base" --arg branch "$branch" \
    --arg repository "$repository" --argjson board "$board" '
    length == 1 and (.[0] | .provider == $provider and .checkout_path == $checkout and
      .repository == $repository and .head == $base and .base_ref == "refs/heads/dev" and .base_head == $base and
      .branch == $branch and .board_revision == $board and .tools_enabled == true and .dirty == false)
  ' "$prefix-launch.jsonl" >/dev/null
  request=$(jq -er .request_id "$prefix-launch.jsonl")
  workspace_coordinator_start_call "$client" coordinator | jq -e '. == null' >/dev/null

  if [[ $teammate == reviewer ]]; then
    relay_gate="/tmp/swarm-coordinator-start-$request"
    start_fixture_reply_relay "$client" "$relay_gate" coordinator-start "$request" "$provider" "${initial%$'\n'}"
  fi
  docker exec "$client" touch "$gate/confirm"
  if [[ $teammate == reviewer ]]; then
    wait_for 'the daemon acceptance that the Viewer cannot read' 160 0.25 \
      fixture_reply_audit "$client" "$relay_gate/accepted.json" "$prefix-held.json" "$request" accepted 1
    identity=$(fixture_reply_process_for "$client" "$gate/launch.pid" capture '' "$executable" "${launch[@]}")
    fixture_reply_process_for "$client" "$gate/launch.pid" kill "$identity" "$executable" "${launch[@]}" \
      >"$prefix-closed-process.txt"
    wait "$launch_pid" || result=$?
    test "$result" -eq 137
    jq -es 'length == 1' "$prefix-launch.jsonl" >/dev/null
  else
    if ! wait "$launch_pid"; then cat "$prefix-launch.log" >&2; fail 'The pilot could not start its coordinator.'; fi
    jq -es --arg request "$request" 'length == 2 and .[0].request_id == $request and .[1].request_id == $request' \
      "$prefix-launch.jsonl" >/dev/null
  fi

  wait_for 'the original private coordinator recovers on a fresh connection' 240 0.25 \
    workspace_coordinator_start_ready "$client" "$request" "$prefix-ready.json"
  jq -es '.[0] == .[-1].preview' "$prefix-launch.jsonl" "$prefix-ready.json" >/dev/null
  project "$client" coordinator status >"$prefix-native.json"
  jq -e --arg request "$request" '
    .request_id == $request and .first_input == "accepted" and
      (.native_session_id | type == "string" and length > 0)
  ' "$prefix-native.json" >/dev/null

  if [[ $teammate == reviewer ]]; then
    # The accepted native session is the original result even when the checkout changes later.
    docker exec "$client" sh -eu -c 'printf "checkout changed after admission\n" >"$1/fixture-dirty"' sh "$checkout"
    printf '%s' "$initial" | workspace_coordinator_start_call "$client" replay --request-id "$request" >"$prefix-replayed.json"
    jq -es 'length == 2 and .[0] == .[1]' "$prefix-ready.json" "$prefix-replayed.json" >/dev/null
    docker exec "$client" rm -- "$checkout/fixture-dirty"
    if printf '%s changed' "$initial" | workspace_coordinator_start_call "$client" replay --request-id "$request" \
      >"$prefix-conflict.json" 2>"$prefix-conflict.log"; then
      fail 'Coordinator start replay accepted a different first message.'
    fi
    test ! -s "$prefix-conflict.json"
    grep -Fxq 'Error: "coordinator_start_conflict"' "$prefix-conflict.log"
    project "$client" coordinator status >"$prefix-native-after-replay.json"
    jq -es 'map({request_id, native_session_id}) | .[0] == .[1]' \
      "$prefix-native.json" "$prefix-native-after-replay.json" >/dev/null
    fixture_reply_audit "$client" "$relay_gate/accepted.json" "$prefix-after-replay.json" "$request" accepted 1
    stop_fixture_reply_relay "$client" "$relay_gate"
  fi
  docker exec "$client" rm -r -- "$gate"
}

workspace_coordinator_start_verify_profiles() {
  local pilot_native=$1 reviewer_native=$2 pilot_marker=$3 reviewer_marker=$4
  local prefix="$evidence_dir/workspace-coordinator-start"
  local pilot_request reviewer_request
  pilot_request=$(jq -er .request_id "$prefix-pilot-ready.json")
  reviewer_request=$(jq -er .request_id "$prefix-reviewer-ready.json")
  test "$pilot_request" != "$reviewer_request"
  test "$pilot_native" != "$reviewer_native"
  workspace_coordinator_start_call "$owner" coordinator | jq -e --arg id "$pilot_request" '.coordinator_id == $id' >/dev/null
  workspace_coordinator_start_call "$reviewer" coordinator | jq -e --arg id "$reviewer_request" '.coordinator_id == $id' >/dev/null
  workspace_coordinator_start_call "$observer" coordinator | jq -e '. == null' >/dev/null
  workspace_coordinator_start_call "$owner" status --request-id "$reviewer_request" | jq -e '. == null' >/dev/null
  workspace_coordinator_start_call "$reviewer" status --request-id "$pilot_request" | jq -e '. == null' >/dev/null
  workspace_coordinator_start_call "$observer" snapshot >"$prefix-shared.json"
  if grep -Fq -e "$pilot_request" -e "$reviewer_request" -e "$pilot_native" -e "$reviewer_native" \
    -e "$pilot_marker" -e "$reviewer_marker" "$prefix-shared.json"; then
    fail 'The shared project exposed private coordinator data.'
  fi
  printf '%s\n' 'Two teammates started distinct private coordinators through the Viewer. The interrupted start recovered the original coordinator and one native admission.'
}
