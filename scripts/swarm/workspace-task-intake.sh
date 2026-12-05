# Exercise desktop task intake with distinct private coordinator profiles.

workspace_task_intake_call() {
  local client=$1
  shift
  local -a args=(/fixture/out/swarm-workspace-task-intake --profile-dir /tmp/swarm-profile --state-dir /tmp/swarm-service)
  if [[ -n ${SWARM_FIXTURE_WORKSPACE_TASK_INTAKE_PID_FILE:-} ]]; then
    args=(sh -eu -c 'printf "%s\n" "$$" >"$1"; shift; exec "$@"' sh "$SWARM_FIXTURE_WORKSPACE_TASK_INTAKE_PID_FILE" "${args[@]}")
  fi
  docker exec -i "${provider_env[@]}" "$client" "${args[@]}" "$@"
}

workspace_task_intake_receipt() {
  local file=$1 coordinator=$2 request=$3
  task_intake_receipt "$file" "$request" accepted
  jq -e --arg coordinator "$coordinator" '.coordinator_id == $coordinator' "$file" >/dev/null
}

workspace_task_intake_broker() {
  local client=$1 mode=$2 coordinator=$3
  docker exec "$client" bash -eu -c '
    mode=$1 coordinator=$2 executable=/fixture/out/tokn-swarm
    state=$(realpath -e -- /tmp/swarm-service)
    daemon=/fixture/out/tokn-session profile=/tmp/swarm-profile port=7668 identity=
    case "$mode" in
      stop-cli)
        expected=("$executable" --state-dir "$state" --tokn-session "$daemon" \
          project --port "$port" --profile "$profile" coordinator serve-tools "$coordinator")
        fields=(executable state_flag state daemon_flag daemon project port_flag port profile_flag profile coordinator_command entrypoint coordinator)
        state_index=2
        ;;
      workspace)
        expected=("$executable" --swarm-coordinator-tool-service \
          "$profile/.tokn-swarm-profile/credential.json" "$port" "$state" "<profile-pin>" "$daemon" "$coordinator")
        fields=(executable entrypoint profile port state pin_format daemon coordinator)
        state_index=4
        ;;
      *) exit 1 ;;
    esac

    matches_broker() {
      local process=$1 index
      local -a args=() mismatch=()
      [[ $(readlink "$process/exe" 2>/dev/null) == "$executable" ]] || return 1
      mapfile -d "" -t args 2>/dev/null <"$process/cmdline" || return 1
      [[ ${args[1]:-} == "${expected[1]}" && ${args[-1]:-} == "$coordinator" ]] || return 1
      # The executable link identifies the image independently of its argv[0].
      if [[ ${#args[@]} != "${#expected[@]}" ]]; then
        printf "%s broker candidate has %s arguments, expected %s.\n" "$mode" "${#args[@]}" "${#expected[@]}" >&2
        return 1
      fi
      # Both launchers may spell an existing directory with a trailing separator.
      if [[ ${args[state_index]} == /* ]]; then
        args[state_index]=$(realpath -e -- "${args[state_index]}" 2>/dev/null) || args[state_index]=""
      fi
      if [[ $mode == workspace && ${args[5]} =~ ^[0-9a-f]{64}$ ]]; then
        args[5]="<profile-pin>"
      fi
      for index in "${!expected[@]}"; do
        if [[ $index != 0 && ${args[index]} != "${expected[index]}" ]]; then
          mismatch+=("${fields[index]}")
        fi
      done
      if (( ${#mismatch[@]} )); then
        printf "%s broker candidate differs in %s.\n" "$mode" "${mismatch[*]}" >&2
        return 1
      fi
    }

    for process in /proc/[0-9]*; do
      matches_broker "$process" || continue
      if [[ -n $identity ]]; then
        printf "More than one %s coordinator broker matched.\n" "$mode" >&2
        exit 1
      fi
      started=$(sed "s/^.*) //" "$process/stat" 2>/dev/null | cut -d " " -f 20)
      case "$started" in ""|*[!0-9]*) exit 1 ;; esac
      identity="${process##*/}:$started"
    done
    if [[ -z $identity ]]; then
      printf "No matching %s coordinator broker process was found.\n" "$mode" >&2
      exit 1
    fi
    if [ "$mode" = stop-cli ]; then
      pid=${identity%%:*}
      process=/proc/$pid
      test "$pid" -gt 1
      matches_broker "$process"
      test "$(sed "s/^.*) //" "$process/stat" | cut -d " " -f 20)" = "${identity#*:}"
      kill -TERM "$pid"
      attempts=0
      while [ "$(readlink "$process/exe" 2>/dev/null)" = "$executable" ]; do
        attempts=$((attempts + 1))
        test "$attempts" -lt 40
        sleep 0.05
      done
    fi
    printf "%s\n" "$identity"
  ' bash "$mode" "$coordinator"
}

workspace_task_intake_reject() {
  local client=$1 expected=$2 prefix=$3
  shift 3
  if workspace_task_intake_call "$client" "$@" >"$prefix.json" 2>"$prefix.log"; then
    fail "Workspace task intake accepted an operation expected to report $expected."
  fi
  test ! -s "$prefix.json"
  grep -Fxq -- "Error: \"$expected\"" "$prefix.log"
}

run_workspace_task_intake() {
  local client=$1 session=$2 task=swarm-workspace-intake-selected prefix="$evidence_dir/workspace-task-intake"
  local executable=/fixture/out/swarm-workspace-task-intake
  local coordinator witness_coordinator member witness assignee at cursor accepted stale unused gate pidfile input stale_input child identity result=0
  local broker
  local selected_prompt=$'SWARM_TASK_INTAKE_SELECTED_PROMPT\n\nPrivate coordinator outcome\nThis line is part of the shared task.'
  project "$owner" add "$task" --assignee pilot --prompt "$selected_prompt" >/dev/null
  project "$owner" add swarm-workspace-intake-sibling --assignee pilot --prompt SWARM_TASK_INTAKE_UNSELECTED_PROMPT >/dev/null
  workspace_task_intake_call "$client" snapshot >"$prefix-author-before.json"
  workspace_task_intake_call "$owner" snapshot >"$prefix-witness-before.json"
  member=$(jq -er .member_id "$prefix-author-before.json")
  witness=$(jq -er .member_id "$prefix-witness-before.json")
  assignee=$(jq -er --arg member "$member" '.members[] | select(.id == $member) | .name' "$prefix-author-before.json")
  test "$member" != "$witness"
  at=$(jq -er .board_revision "$prefix-author-before.json")
  cursor=$(jq -er .revision "$prefix-witness-before.json")
  jq -es --arg task "$task" --arg prompt "$selected_prompt" --argjson at "$at" '
    .[0].project_id == .[1].project_id and all(.[];
      .board_revision == $at and any(.tasks[]; .id == $task and .assignee == "pilot" and .prompt == $prompt and (.completed | not)) and
      all(.jobs[]; .task != $task))
  ' "$prefix-author-before.json" "$prefix-witness-before.json" >/dev/null

  wait_for 'the original reviewer coordinator is idle before workspace task intake' 80 0.25 task_intake_ready "$client" "$session"
  workspace_task_intake_call "$client" coordinator >"$prefix-author-coordinator.json"
  coordinator=$(jq -er --arg provider "$provider" '
    select(.provider == $provider and .status == "ready" and .tools_enabled == true) | .coordinator_id
  ' "$prefix-author-coordinator.json")
  test "$coordinator" = "$(project "$client" coordinator status | jq -er .request_id)"
  workspace_task_intake_call "$owner" coordinator >"$prefix-witness-coordinator.json"
  witness_coordinator=$(jq -er .coordinator_id "$prefix-witness-coordinator.json")
  test "$coordinator" != "$witness_coordinator"
  accepted=$(new_id)
  stale=$(new_id)
  unused=$(new_id)
  gate="/tmp/swarm-intake-$accepted"
  pidfile="$gate/workspace.pid"
  printf -v input 'SWARM_WORKSPACE_TASK_INTAKE_ACCEPTED %s\n  Preserve this private outcome.' "$accepted"
  printf -v stale_input 'SWARM_WORKSPACE_TASK_INTAKE_STALE %s\n  Preserve this private outcome.' "$stale"
  local -a send=(send "$task" --board-revision "$at" --coordinator-id "$coordinator" --request-id "$accepted")
  local -a status=(status --coordinator-id "$coordinator" --request-id "$accepted")
  workspace_task_intake_call "$client" "${status[@]}" | jq -e '. == null' >/dev/null

  # The same typed send must restore the existing native session's detached broker.
  workspace_task_intake_broker "$client" stop-cli "$coordinator" >"$prefix-stopped-broker.txt"
  start_fixture_reply_relay "$client" "$gate" intake "$unused" "$accepted"
  printf '%s' "$input" | SWARM_FIXTURE_WORKSPACE_TASK_INTAKE_PID_FILE=$pidfile \
    workspace_task_intake_call "$client" "${send[@]}" >"$prefix-lost.json" 2>"$prefix-lost.log" &
  child=$!
  wait_for 'the workspace coordinator acceptance is withheld' 80 0.25 \
    fixture_reply_audit "$client" "$gate/accepted.json" "$prefix-held.json" "$accepted" accepted 1
  broker=$(workspace_task_intake_broker "$client" workspace "$coordinator")
  test "$broker" != "$(cat "$prefix-stopped-broker.txt")"
  identity=$(fixture_reply_process_for "$client" "$pidfile" capture '' "$executable" "${send[@]}")
  test ! -s "$prefix-lost.json"

  project "$owner" handoff "$task" --to "$assignee" --note 'Continue the selected shared task.' --at "$at" \
    >"$prefix-handoff.json"
  fixture_reply_process_for "$client" "$pidfile" kill "$identity" "$executable" "${send[@]}" >"$prefix-closed-process.txt"
  wait "$child" || result=$?
  test "$result" -eq 137
  test ! -s "$prefix-lost.json"
  workspace_task_intake_broker "$client" workspace "$coordinator" >"$prefix-detached-broker.txt"
  test "$broker" = "$(cat "$prefix-detached-broker.txt")"

  workspace_task_intake_call "$owner" watch --after "$cursor" >"$prefix-witness-resumed.json"
  jq -es --arg task "$task" --arg witness "$witness" --arg assignee "$assignee" --argjson cursor "$cursor" '
    .[0] as $before | .[1] as $after |
    $after.project_id == $before.project_id and $after.member_id == $witness and $after.revision > $cursor and
    $after.board_revision == ($before.board_revision + 1) and
    $after.tasks == ($before.tasks | map(if .id == $task then .assignee = $assignee else . end)) and
    all($after.jobs[]; .task != $task)
  ' "$prefix-witness-before.json" "$prefix-witness-resumed.json" >/dev/null

  workspace_task_intake_call "$client" "${status[@]}" >"$prefix-recovered.json"
  workspace_task_intake_receipt "$prefix-recovered.json" "$coordinator" "$accepted"
  printf '%s' "$input" | workspace_task_intake_call "$client" "${send[@]}" >"$prefix-replayed.json"
  workspace_task_intake_receipt "$prefix-replayed.json" "$coordinator" "$accepted"
  printf '%s changed' "$input" |
    workspace_task_intake_reject "$client" coordinator_request_unavailable "$prefix-conflict" "${send[@]}"
  printf '%s' "$input" | workspace_task_intake_reject "$client" coordinator_request_unavailable "$prefix-revision-conflict" \
    send "$task" --board-revision "$((at + 1))" --coordinator-id "$coordinator" --request-id "$accepted"
  printf '%s' "$stale_input" | workspace_task_intake_reject "$client" coordinator_task_changed "$prefix-stale" \
    send "$task" --board-revision "$at" --coordinator-id "$coordinator" --request-id "$stale"
  workspace_task_intake_call "$client" status --coordinator-id "$coordinator" --request-id "$stale" \
    >"$prefix-stale-receipt.json"
  jq -e '. == null' "$prefix-stale-receipt.json" >/dev/null
  workspace_task_intake_call "$owner" "${status[@]}" >"$prefix-witness-foreign.json"
  jq -e '. == null' "$prefix-witness-foreign.json" >/dev/null
  workspace_task_intake_call "$owner" status --coordinator-id "$witness_coordinator" --request-id "$accepted" \
    >"$prefix-witness-receipt.json"
  jq -e '. == null' "$prefix-witness-receipt.json" >/dev/null

  task_intake_reply "$client" "$session" "$accepted"
  task_intake_audit "$accepted" 1 "$prefix-model.json"
  jq -e --arg task "$task" --argjson at "$at" '.kind == "ACCEPTED" and .task_id == $task and .board_revision == $at' \
    "$prefix-model.json" >/dev/null
  task_intake_audit "$stale" 0 "$prefix-stale-model.json"
  fixture_reply_audit "$client" "$gate/accepted.json" "$prefix-after-replay.json" "$accepted" accepted 1
  stop_fixture_reply_relay "$client" "$gate"

  if grep -Fq -e "$session" -e "$coordinator" -e "$accepted" -e "$stale" -e 'Preserve this private outcome.' \
    -e 'Selected shared task context (reference material)' -e 'SWARM_TASK_INTAKE_RECEIVED' \
    -- "$prefix-author-before.json" "$prefix"-witness-*.json; then
    fail 'Workspace task intake disclosed a private coordinator, receipt, or outcome through another profile or the shared board.'
  fi
  printf '%s\n' 'Workspace task intake recovered one native coordinator submission. Another profile watched the exact shared handoff and could not read its private receipt.'
}
