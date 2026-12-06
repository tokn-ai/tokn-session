# Recover private Stop requests against real held Grok turns.

stop_turn_audit() {
  docker exec "$owner" /fixture/out/bun -e '
    const [path, method] = process.argv.slice(1);
    const response = await fetch("http://127.0.0.1:7670/stop-turn-audit/" + path, { method });
    if (!response.ok) process.exit(1);
    console.log(await response.text());
  ' "$1" "$2"
}

stop_turn_held() {
  stop_turn_audit "$1" GET | jq -e '.turns == 1 and .held' >/dev/null
}

stop_turn_finished() {
  stop_turn_audit "$1" GET | jq -e '.turns == 1 and (.held | not)' >/dev/null
}

stop_target_idle() {
  local kind=$1 job=$2 native=$3 snapshot=${4:-/dev/null} state
  if [[ $kind == worker ]]; then
    state=$(project "$reviewer" job "$job" --local) || return 1
  else
    state=$(project "$reviewer" coordinator status) || return 1
  fi
  jq --arg native "$native" --arg kind "$kind" '
    if $kind == "worker" then
      { session_matches: (.receipt.session_id == $native), status: .receipt.status, live_running: .live.is_running }
    else
      { session_matches: (.native_session_id == $native), status: .status }
    end
  ' <<<"$state" | tee "$snapshot" | jq -e '
    .session_matches and .status == "idle" and .live_running != true
  ' >/dev/null
}

lose_stop_reply() {
  local gate=$1 phase=$2 id=$3 status=$4 forwarded=$5 prefix=$6
  shift 6
  local process identity exit_status=0 pidfile="$gate/$phase.pid"
  local -a command=("$@" --request-id "$id")
  SWARM_FIXTURE_PROJECT_TIMEOUT=50 SWARM_FIXTURE_PROJECT_PID_FILE="$pidfile" \
    project "$reviewer" "${command[@]}" </dev/null >"$prefix-lost.json" 2>"$prefix-lost.log" &
  process=$!
  wait_for "the controlled $phase Stop reply is parked" 100 0.25 fixture_reply_audit \
    "$reviewer" "$gate/$phase.json" "$prefix-daemon.json" "$id" "$status" "$forwarded"
  identity=$(fixture_reply_process "$reviewer" "$pidfile" capture '' "${command[@]}")
  test ! -s "$prefix-lost.json"
  fixture_reply_process "$reviewer" "$pidfile" kill "$identity" "${command[@]}" >"$prefix-process.txt"
  wait "$process" || exit_status=$?
  test "$exit_status" -ne 0
  test ! -s "$prefix-lost.json"
}

verify_stop_result() {
  jq -e --arg id "$2" --arg status "$3" '
    keys == ["message", "request_id", "status"] and .request_id == $id and .status == $status and
    (.message | type == "string" and length > 0)
  ' "$1" >/dev/null
}

replay_unconfirmed_stop() {
  local prefix=$1 request=$2 exit_status=0
  shift 2
  project "$reviewer" "$@" --request-id "$request" >"$prefix.json" 2>"$prefix.log" || exit_status=$?
  test "$exit_status" -eq 1
  verify_stop_result "$prefix.json" "$request" unknown
  grep -Fq -- "Use stop-status with --request-id $request" "$prefix.log"
}

run_stop_target() {
  local kind=$1 job=$2 native=$3 prefix="$evidence_dir/stop-receipts-$1"
  local missing accepted original later first_process second_process gate secret
  local -a send stop read_status
  if [[ $kind == worker ]]; then
    send=(send "$job" --stdin)
    stop=(stop "$job")
    read_status=(stop-status "$job")
  else
    send=(coordinator send)
    stop=(coordinator stop)
    read_status=(coordinator stop-status)
  fi
  missing=$(new_id)
  accepted=$(new_id)
  original=$(new_id)
  later=$(new_id)
  gate="/tmp/swarm-stop-$accepted"
  wait_for "the exact Grok $kind is idle" 100 0.25 stop_target_idle "$kind" "$job" "$native"
  start_fixture_reply_relay "$reviewer" "$gate" stop "$missing" "$accepted"

  printf '%s' "SWARM_STOP_TURN $kind $original" | SWARM_FIXTURE_PROJECT_TIMEOUT=90 \
    project "$reviewer" "${send[@]}" >"$prefix-original-send.json" 2>"$prefix-original-send.log" &
  first_process=$!
  wait_for "the exact original $kind turn is held" 120 0.25 stop_turn_held "$original"
  lose_stop_reply "$gate" missing "$missing" withheld 0 "$prefix-missing" "${stop[@]}"
  project "$reviewer" "${read_status[@]}" --request-id "$missing" >"$prefix-missing-status.json"
  verify_stop_result "$prefix-missing-status.json" "$missing" unknown
  replay_unconfirmed_stop "$prefix-missing-replay" "$missing" "${stop[@]}"
  stop_turn_held "$original"

  lose_stop_reply "$gate" accepted "$accepted" accepted 1 "$prefix-accepted" "${stop[@]}"
  project "$reviewer" "${read_status[@]}" --request-id "$accepted" >"$prefix-accepted-status.json"
  verify_stop_result "$prefix-accepted-status.json" "$accepted" accepted
  wait "$first_process" || true
  wait_for "the original $kind settles after its accepted Stop" 100 0.25 \
    stop_target_idle "$kind" "$job" "$native" "$prefix-after-accepted-stop.json"
  project "$reviewer" "${read_status[@]}" --request-id "$missing" >"$prefix-missing-after-stop.json"
  verify_stop_result "$prefix-missing-after-stop.json" "$missing" unknown
  stop_turn_audit "$original" GET >"$prefix-original-model.json"
  jq -e '.turns == 1' "$prefix-original-model.json" >/dev/null

  printf '%s' "SWARM_STOP_TURN $kind $later" | SWARM_FIXTURE_PROJECT_TIMEOUT=90 \
    project "$reviewer" "${send[@]}" >"$prefix-later-send.json" 2>"$prefix-later-send.log" &
  second_process=$!
  wait_for "the next turn on the same $kind is held" 120 0.25 stop_turn_held "$later"
  project "$reviewer" "${read_status[@]}" --request-id "$accepted" >"$prefix-later-status.json"
  verify_stop_result "$prefix-later-status.json" "$accepted" accepted
  project "$reviewer" "${stop[@]}" --request-id "$accepted" >"$prefix-accepted-replay.json"
  verify_stop_result "$prefix-accepted-replay.json" "$accepted" accepted
  replay_unconfirmed_stop "$prefix-later-missing-replay" "$missing" "${stop[@]}"
  stop_turn_held "$later"
  fixture_reply_audit "$reviewer" "$gate/missing.json" "$prefix-missing-final.json" "$missing" withheld 0
  fixture_reply_audit "$reviewer" "$gate/accepted.json" "$prefix-accepted-final.json" "$accepted" accepted 1
  stop_turn_audit "$later/release" POST | jq -e '.released' >/dev/null
  wait "$second_process"
  wait_transcript "$reviewer" "$native" "DOCKER_STOP_TURN_DONE $later"
  wait_for "the later $kind returns to idle on the same session" 100 0.25 stop_target_idle "$kind" "$job" "$native"
  stop_turn_finished "$later"
  check_once "$reviewer" "$native" "SWARM_STOP_TURN $kind $original"
  check_once "$reviewer" "$native" "SWARM_STOP_TURN $kind $later"
  transcript "$reviewer" "$native" >"$prefix-native.jsonl"
  if grep -Fq -- "DOCKER_STOP_TURN_DONE $original" "$prefix-native.jsonl"; then
    fail 'The cancelled original turn produced its withheld native reply.'
  fi
  stop_fixture_reply_relay "$reviewer" "$gate"

  private_watch_denied "stop-receipts-$kind-peer" 'private .*stop|local runner|not available|forbidden' \
    "$owner" "${read_status[@]}" --request-id "$accepted"
  if [[ $kind == worker ]]; then
    private_watch_denied stop-receipts-worker-wrong-target 'private .*stop|not available|forbidden' \
      "$reviewer" coordinator stop-status --request-id "$accepted"
  else
    private_watch_denied stop-receipts-coordinator-wrong-target 'private .*stop|not available|forbidden' \
      "$reviewer" stop-status "$job" --request-id "$accepted"
  fi

  project "$owner" status >"$prefix-shared-status.json"
  project "$owner" task export-b >"$prefix-shared-task.json"
  project "$owner" attention >"$prefix-shared-attention.json"
  for secret in "$accepted" "$missing" "$original" "$later" "$native"; do
    if grep -Fq -- "$secret" "$prefix"-shared-{status,task,attention}.json; then
      fail 'A Stop request or private native turn appeared in a shared response.'
    fi
  done
  printf '%s\n' "The Grok $kind recovered the acknowledged Stop. Its later held turn completed, and neither Stop ID was sent twice."
}

stop_receipt_daemon_pid() {
  docker exec "$reviewer" /fixture/out/bun -e '
    const { pid } = await Bun.file("/tmp/native-home/.tokn/sessions/viewer/daemon-control.json").json();
    if (!Number.isSafeInteger(pid) || pid <= 1) process.exit(1);
    console.log(pid);
  '
}

verify_stops_after_restart() {
  local kind=$1 job=$2 prefix="$evidence_dir/stop-receipts-$1" accepted missing
  local -a read_status
  if [[ $kind == worker ]]; then read_status=(stop-status "$job"); else read_status=(coordinator stop-status); fi
  accepted=$(jq -er .request_id "$prefix-accepted-status.json")
  missing=$(jq -er .request_id "$prefix-missing-status.json")
  project "$reviewer" "${read_status[@]}" --request-id "$accepted" >"$prefix-restarted-accepted.json"
  verify_stop_result "$prefix-restarted-accepted.json" "$accepted" accepted
  project "$reviewer" "${read_status[@]}" --request-id "$missing" >"$prefix-restarted-missing.json"
  verify_stop_result "$prefix-restarted-missing.json" "$missing" unknown
}

run_stop_receipts() {
  local worker_file="$evidence_dir/recipient-handoff-worker.json" job native
  job=$(jq -er .run.managed.request_id "$worker_file")
  native=$(jq -er .receipt.session_id "$worker_file")
  run_stop_target worker "$job" "$native"
  run_stop_target coordinator "$job" "$reviewer_native"
  wait_for 'the pilot sees the original reviewer worker idle' 100 0.25 stop_worker_shared_idle "$job"
}

stop_worker_shared_idle() {
  project "$owner" job "$1" | jq -e --arg job "$1" --arg owner "$reviewer_id" '
    .id == $job and .owner == $owner and (.observation | .has_session and .status == "idle")
  ' >/dev/null
}

restart_stop_receipt_daemon() {
  local job before after
  job=$(jq -er .run.managed.request_id "$evidence_dir/recipient-handoff-worker.json")
  before=$(stop_receipt_daemon_pid)
  docker exec "${provider_env[@]}" "$reviewer" timeout 25 /fixture/out/tokn-session daemon stop \
    >"$evidence_dir/stop-receipts-daemon-stop.log"
  docker exec "${provider_env[@]}" "$reviewer" timeout 25 /fixture/out/tokn-session runtime list >/dev/null
  after=$(stop_receipt_daemon_pid)
  test "$before" != "$after"
  jq -n --argjson before "$before" --argjson after "$after" '{$before,$after}' >"$evidence_dir/stop-receipts-restart.json"
  verify_stops_after_restart worker "$job"
  verify_stops_after_restart coordinator "$job"
  printf '%s\n' 'Both exact Stop receipts survived daemon restart. The requests never forwarded remained unknown.'
}
