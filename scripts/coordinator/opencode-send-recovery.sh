# Exercise explicit recovery from a disconnected native server in the disposable OpenCode lane.

opencode_recovery_attention() {
  local client=$1 kind=$2 job=$3
  {
    if [[ $kind == worker ]]; then
      project "$client" job "$job" --local | jq -e '.attention'
    else
      project "$client" coordinator requests
    fi
  } | jq -e '{runtime_id, instance_id, runtime_recovery, interaction_count: (.interactions | length)}'
}

opencode_recovery_runtime() {
  local client=$1 instance=$2
  docker exec "${provider_env[@]}" "$client" /fixture/out/tokn-session runtime status "$instance" |
    jq -e '{
      runtime: (.runtime | {instance_id, runtime_id, status, profile_revision, provider, ownership, session_count, disconnect}),
      sessions: [.sessions[].session_id]
    }'
}

opencode_recovery_process() {
  local client=$1 kind=$2 checkout=$3 expected=${4:-}
  docker exec "$client" sh -eu -c '
    kind=$1 checkout=$2 expected=$3 found=
    for process in /proc/[0-9]*; do
      pid=${process##*/}
      case "$pid" in ""|*[!0-9]*|0|1) continue ;; esac
      [ "$(readlink "$process/exe" 2>/dev/null)" = /fixture/out/opencode ] || continue
      directory=$(readlink "$process/cwd" 2>/dev/null) || continue
      case "$kind" in
        worker) [ "$directory" = "$checkout" ] || continue ;;
        coordinator)
          case "$directory" in /tmp/tokn-opencode-coordinator-*) ;; *) continue ;; esac
          ;;
        *) exit 1 ;;
      esac
      parent=$(sed -n "s/^PPid:[[:space:]]*//p" "$process/status" 2>/dev/null) || continue
      case "$parent" in ""|*[!0-9]*|0|1) continue ;; esac
      [ "$(readlink "/proc/$parent/exe" 2>/dev/null)" = /fixture/out/tokn-session ] || continue
      args=$(tr "\000" "\n" <"$process/cmdline") || continue
      port=$(printf "%s\n" "$args" | tail -n 1)
      case "$port" in ""|*[!0-9]*) continue ;; esac
      [ "$(printf "%s\n" "$args" | sed "\$d")" = \
        "$(printf "%s\n" /fixture/out/opencode serve --hostname 127.0.0.1 --port)" ] || continue
      start=$(sed "s/^.*) //" "$process/stat" | cut -d " " -f 20)
      case "$start" in ""|*[!0-9]*) exit 1 ;; esac
      test -z "$found"
      found="$pid:$start"
    done
    test -n "$found"
    if [ -n "$expected" ]; then
      test "$found" = "$expected"
      pid=${found%%:*}
      test "$(sed "s/^.*) //" "/proc/$pid/stat" | cut -d " " -f 20)" = "${found##*:}"
      kill -KILL "$pid"
    fi
    printf "%s\n" "$found"
  ' sh "$kind" "$checkout" "$expected"
}

opencode_recovery_send() {
  local client=$1 kind=$2 job=$3 request=$4 prompt=$5
  if [[ $kind == worker ]]; then
    project "$client" send "$job" --request-id "$request" --prompt "$prompt" </dev/null
  else
    printf '%s\n' "$prompt" | project "$client" coordinator send --request-id "$request"
  fi
}

opencode_recovery_status() {
  local client=$1 kind=$2 job=$3 request=$4
  if [[ $kind == worker ]]; then
    project "$client" send-status "$job" "$request"
  else
    project "$client" coordinator send-status "$request"
  fi
}

opencode_recovery_turns() {
  local kind=$1
  opencode_model_audit | jq -er --arg kind "$kind" '
    if $kind == "worker" then .follow_ups else .coordinator_recovery_turns end | numbers
  '
}

opencode_recovery_native_count() {
  local client=$1 native=$2 role=$3 text=$4
  docker exec "${provider_env[@]}" "$client" /fixture/out/tokn-session show --source opencode --format jsonl "$native" |
    jq -es --arg role "$role" --arg text "$text" '
      [.[] | select(.type == "message" and .role == $role and (.text // "" | contains($text)))] | length
    '
}

opencode_recovery_has_message() {
  local count
  count=$(opencode_recovery_native_count "$@") && [[ $count == 1 ]]
}

opencode_recovery_is_disconnected() {
  local client=$1 old=$2 prefix=$3
  opencode_recovery_runtime "$client" "$old" >"$prefix-disconnected.json" 2>/dev/null &&
    jq -es '
      .[0].runtime as $before | .[1] |
      .runtime.instance_id == $before.instance_id and .runtime.runtime_id == $before.runtime_id and
      .runtime.profile_revision == $before.profile_revision and .runtime.status == "disconnected" and
      .runtime.session_count == 0 and .sessions == [] and
      (.runtime.disconnect |
        (.cause == "event_stream_ended" or .cause == "event_stream_interrupted") and
        (.owned_process as $process | ["running", "exited", "unknown"] | index($process) != null) and
        ((keys - ["cause", "owned_process"]) | length == 0))
    ' "$prefix-before.json" "$prefix-disconnected.json" >/dev/null
}

opencode_recovery_has_hint() {
  local client=$1 kind=$2 job=$3 prefix=$4
  opencode_recovery_attention "$client" "$kind" "$job" >"$prefix-hint.json" &&
    jq -es '
      .[0].runtime as $before | .[1].runtime.disconnect as $disconnect | .[2] |
      .runtime_id == null and .instance_id == null and .interaction_count == 0 and
      (.runtime_recovery |
        .instance_id == $before.instance_id and .profile_revision == $before.profile_revision and
        .ownership == $before.ownership and .reason == "disconnected" and .retained_sessions == 1 and
        .disconnect == $disconnect)
    ' "$prefix-before.json" "$prefix-disconnected.json" "$prefix-hint.json" >/dev/null
}

opencode_recovery_verify_privacy() {
  local kind=$1 job=$2 native=$3 request=$4 prefix=$5 instance runtime cause task
  local -a views
  instance=$(jq -er .runtime.instance_id "$prefix-before.json")
  runtime=$(jq -er .runtime.runtime_id "$prefix-before.json")
  cause=$(jq -er .runtime.disconnect.cause "$prefix-disconnected.json")
  if [[ $kind == worker ]]; then
    project "$reviewer" job "$job" >"$prefix-shared-job.json"
    task=$(jq -er --arg job "$job" 'select(.id == $job) | .task' "$prefix-shared-job.json")
    project "$reviewer" task "$task" >"$prefix-shared-task.json"
    jq -e --arg job "$job" 'any(.jobs[]; .id == $job)' "$prefix-shared-task.json" >/dev/null
    project "$reviewer" attention >"$prefix-shared-attention.json"
    views=("$prefix-shared-job.json" "$prefix-shared-task.json" "$prefix-shared-attention.json")
  else
    project "$observer" status >"$prefix-shared-status.json"
    project "$observer" attention >"$prefix-shared-attention.json"
    if project "$observer" coordinator requests >"$prefix-outsider-requests.json" 2>"$prefix-outsider-requests.log"; then
      fail 'The witness opened the reviewer’s private coordinator controls.'
    fi
    test ! -s "$prefix-outsider-requests.json"
    grep -Fq 'Start a private coordinator conversation first' "$prefix-outsider-requests.log"
    views=("$prefix-shared-status.json" "$prefix-shared-attention.json")
    if grep -Fq -e "$instance" -e "$runtime" -e "$native" -e "$request" -e "$cause" "$prefix-outsider-requests.log"; then
      fail 'The witness’s private coordinator denial disclosed the reviewer’s runtime details.'
    fi
  fi
  jq -es --arg instance "$instance" --arg runtime "$runtime" --arg native "$native" --arg request "$request" --arg cause "$cause" '
    all(.[];
      all(.. | objects; (has("runtime_recovery") or has("disconnect")) | not) and
      (tostring | (contains($instance) or contains($runtime) or contains($native) or contains($request) or contains($cause)) | not))
  ' "${views[@]}" >/dev/null
}

opencode_recovery_not_sent() {
  jq -e --arg id "$2" '.request_id == $id and .status == "not_sent"' "$1" >/dev/null
}

opencode_recovery_replay() {
  local client=$1 kind=$2 job=$3 request=$4 prompt=$5 prefix=$6
  opencode_recovery_status "$client" "$kind" "$job" "$request" >"$prefix-status.json"
  opencode_recovery_not_sent "$prefix-status.json" "$request"
  if opencode_recovery_send "$client" "$kind" "$job" "$request" "$prompt" \
    >"$prefix-replay.json" 2>"$prefix-replay.log"; then
    fail "The old OpenCode $kind request was accepted after being recorded as NotSent."
  fi
  opencode_recovery_not_sent "$prefix-replay.json" "$request"
}

opencode_recovery_cut() {
  local client=$1 kind=$2 job=$3 native=$4 checkout=$5 prompt=$6
  local prefix="$evidence_dir/opencode-$kind-send-recovery"
  local old identity request gate send_pid turns
  opencode_recovery_attention "$client" "$kind" "$job" >"$prefix-attention.json"
  old=$(jq -er '.instance_id | select(type == "string" and length > 0)' "$prefix-attention.json")
  opencode_recovery_runtime "$client" "$old" >"$prefix-before.json"
  jq -e --arg old "$old" --arg native "$native" '
    .runtime.instance_id == $old and .runtime.provider == "open_code" and
    .runtime.status == "connected" and .runtime.ownership == "managed" and .runtime.disconnect == null and
    .runtime.session_count == 1 and .sessions == [$native]
  ' "$prefix-before.json" >/dev/null
  identity=$(opencode_recovery_process "$client" "$kind" "$checkout")
  turns=$(opencode_recovery_turns "$kind")
  printf '%s\n' "$turns" >"$prefix-before-turns.txt"
  request=$(new_id)
  gate="/tmp/swarm-recovery-$request"
  start_fixture_reply_relay "$client" "$gate" recovery "$request"
  SWARM_FIXTURE_PROJECT_TIMEOUT=115 opencode_recovery_send "$client" "$kind" "$job" "$request" "$prompt" \
    >"$prefix-refused.json" 2>"$prefix-refused.log" &
  send_pid=$!
  wait_for "the OpenCode $kind follow-up pauses before daemon admission" 80 0.25 \
    fixture_reply_audit "$client" "$gate/recovery.json" "$prefix-paused.json" "$request" paused 0
  test "$(opencode_recovery_process "$client" "$kind" "$checkout" "$identity")" = "$identity"
  wait_for "the exact OpenCode $kind runtime disconnects" 180 0.1 \
    opencode_recovery_is_disconnected "$client" "$old" "$prefix"
  docker exec "$client" touch "$gate/release"
  if wait "$send_pid"; then
    fail "Swarm treated a disconnected OpenCode $kind send as successful."
  fi
  fixture_reply_audit "$client" "$gate/recovery.json" "$prefix-forwarded.json" "$request" not_sent 1
  opencode_recovery_not_sent "$prefix-refused.json" "$request"
  wait_for "the private OpenCode $kind view identifies the exact recovery instance" 100 0.15 \
    opencode_recovery_has_hint "$client" "$kind" "$job" "$prefix"
  jq -e --arg kind "$kind" '
    {kind:$kind, status:.runtime.status, disconnect:.runtime.disconnect}
  ' "$prefix-disconnected.json" >"$prefix-classification.json"
  if [[ $kind == worker ]]; then
    project "$client" job "$job" --local | jq -e '
      .live | select(.available == false and (.message | startswith("The RPC runtime disconnected"))) |
      {available, message}
    ' >"$prefix-readiness.json"
  fi
  opencode_recovery_verify_privacy "$kind" "$job" "$native" "$request" "$prefix"
  opencode_recovery_replay "$client" "$kind" "$job" "$request" "$prompt" "$prefix-before-stop"
  fixture_reply_audit "$client" "$gate/recovery.json" "$prefix-forwarded.json" "$request" not_sent 1
  stop_fixture_reply_relay "$client" "$gate"
  test "$(opencode_recovery_native_count "$client" "$native" user "$prompt")" -eq 0
  test "$(opencode_recovery_turns "$kind")" -eq "$turns"
  docker exec "${provider_env[@]}" "$client" /fixture/out/tokn-session runtime stop "$old" >"$prefix-stop.log"
  if opencode_recovery_runtime "$client" "$old" >"$prefix-stale.json" 2>"$prefix-stale.log"; then
    fail "The closed OpenCode $kind instance remains registered."
  fi
}

opencode_recovery_verify() {
  local client=$1 kind=$2 job=$3 native=$4 prompt=$5 fresh_file=$6
  local prefix="$evidence_dir/opencode-$kind-send-recovery"
  local old new request turns
  old=$(jq -er .runtime.instance_id "$prefix-before.json")
  request=$(jq -er .request_id "$prefix-refused.json")
  jq -e --arg old_request "$request" '
    (.request_id | type == "string" and length > 0 and . != $old_request) and
    (.status == "accepted" or .status == "pending")
  ' "$fresh_file" >/dev/null
  opencode_recovery_attention "$client" "$kind" "$job" >"$prefix-restored-attention.json"
  new=$(jq -er --arg old "$old" '
    select(.runtime_recovery == null) | .instance_id | select(type == "string" and length > 0 and . != $old)
  ' "$prefix-restored-attention.json")
  opencode_recovery_runtime "$client" "$new" >"$prefix-restored.json"
  jq -es --arg native "$native" '
    .[0].runtime as $before | .[1] |
    .runtime.runtime_id == $before.runtime_id and .runtime.profile_revision == $before.profile_revision and
    .runtime.status == "connected" and .runtime.disconnect == null and .runtime.session_count == 1 and .sessions == [$native]
  ' "$prefix-before.json" "$prefix-restored.json" >/dev/null
  opencode_recovery_replay "$client" "$kind" "$job" "$request" "$prompt" "$prefix-after-stop"
  test "$(opencode_recovery_native_count "$client" "$native" user "$prompt")" -eq 1
  turns=$(cat "$prefix-before-turns.txt")
  test "$(opencode_recovery_turns "$kind")" -eq "$((turns + 1))"
  printf '%s\n' "OpenCode $kind: the original request stayed NotSent, and a fresh request reached the same native session once."
}

exercise_opencode_coordinator_send_recovery() {
  local client=$1 native=$2
  local prompt=OPENCODE_SWARM_RECOVERY_COORDINATOR reply=OPENCODE_SWARM_RECOVERY_COORDINATOR_ACK
  local prefix="$evidence_dir/opencode-coordinator-send-recovery"
  opencode_recovery_cut "$client" coordinator '' "$native" '' "$prompt"
  opencode_recovery_send "$client" coordinator '' "$(new_id)" "$prompt" >"$prefix-fresh.json"
  wait_for 'the same OpenCode coordinator replies after a fresh request' 160 0.25 \
    opencode_recovery_has_message "$client" "$native" assistant "$reply"
  wait_for 'the OpenCode coordinator settles on its original session' 160 0.25 \
    opencode_coordinator_ready "$client" "$prefix-ready.json"
  jq -e --arg native "$native" '.native_session_id == $native' "$prefix-ready.json" >/dev/null
  opencode_recovery_verify "$client" coordinator '' "$native" "$prompt" "$prefix-fresh.json"
}
