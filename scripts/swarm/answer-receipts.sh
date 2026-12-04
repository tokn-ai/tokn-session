# Preserve the pending native callback while testing two distinct private answer IDs.

answer_fixture_audit() {
  local runner=$1 remote=$2 output=$3 id=$4 status=$5 forwarded=$6
  docker exec "$runner" cat "$remote" >"$output" 2>/dev/null &&
    jq -e --arg id "$id" --arg status "$status" --argjson forwarded "$forwarded" '
      .request_id == $id and .status == $status and .requests == 1 and .forwarded == $forwarded
    ' "$output" >/dev/null
}

answer_fixture_process() {
  local runner=$1 pidfile=$2 job=$3 operation=$4 expected=${5:-}
  docker exec "$runner" sh -eu -c '
    read -r pid <"$1"
    case "$pid" in ""|*[!0-9]*|0|1) exit 1 ;; esac
    test "$(readlink "/proc/$pid/exe")" = /fixture/out/tokn-swarm
    test "$(tr "\000" "\n" <"/proc/$pid/cmdline" | tail -n 2)" = "$(printf "%s\n" answer "$2")"
    start_ticks=$(sed "s/^.*) //" "/proc/$pid/stat" | cut -d " " -f 20)
    case "$start_ticks" in ""|*[!0-9]*) exit 1 ;; esac
    identity="$pid:$start_ticks"
    test -z "$4" || test "$identity" = "$4"
    if [ "$3" = kill ]; then kill -KILL "$pid"; fi
    printf "%s\n" "$identity"
  ' sh "$pidfile" "$job" "$operation" "$expected"
}

lose_answer_reply() {
  local runner=$1 job=$2 response=$3 gate=$4 phase=$5 status=$6 forwarded=$7 output=$8
  local id child identity exit_status=0 pidfile="$gate/$phase.pid"
  id=$(jq -er .request_id <<<"$response")
  SWARM_FIXTURE_PROJECT_TIMEOUT=50 SWARM_FIXTURE_PROJECT_PID_FILE="$pidfile" \
    project "$runner" answer "$job" <<<"$response" >"$output-lost.json" 2>"$output-lost.log" &
  child=$!
  wait_for "the controlled $phase answer is parked" 80 0.25 answer_fixture_audit \
    "$runner" "$gate/$phase.json" "$output-daemon.json" "$id" "$status" "$forwarded"
  identity=$(answer_fixture_process "$runner" "$pidfile" "$job" capture)
  test ! -s "$output-lost.json"
  answer_fixture_process "$runner" "$pidfile" "$job" kill "$identity" >"$output-process.txt"
  wait "$child" || exit_status=$?
  test "$exit_status" -ne 0
  test ! -s "$output-lost.json"
}

verify_answer_result() {
  jq -e --arg id "$2" --arg status "$3" '. == {request_id:$id,status:$status}' "$1" >/dev/null
}

exercise_answer_receipts() {
  local runner=$1 witness=$2 job=$3 response=$4 prefix=$5
  local accepted_id missing_id interaction missing changed gate
  accepted_id=$(jq -er .request_id <<<"$response")
  interaction=$(jq -er .interaction_id <<<"$response")
  missing_id=$(new_id)
  missing=$(jq -c --arg id "$missing_id" '.request_id = $id' <<<"$response")
  changed=$(jq -c 'if .response.type == "permission" then .response.decision = "deny"
    else .response.answers[0].answers = ["Alternative"] end' <<<"$response")
  gate="/tmp/swarm-answer-$accepted_id"

  if project "$witness" answer "$job" <<<"$response" >"$prefix-peer-answer.json" 2>"$prefix-peer-answer.log"; then
    fail 'The teammate submitted a private worker answer.'
  fi
  test ! -s "$prefix-peer-answer.json"
  grep -Fq 'another local runner' "$prefix-peer-answer.log"
  docker exec "$runner" sh -eu -c 'umask 077; mkdir "$1"' sh "$gate"
  docker exec -d "$runner" /fixture/out/bun /fixture/out/answer-acknowledgement.ts \
    "$gate" "$missing_id" "$accepted_id"
  wait_for 'the private fixture daemon relay is ready' 40 0.25 docker exec "$runner" test -f "$gate/ready"

  lose_answer_reply "$runner" "$job" "$missing" "$gate" missing withheld 0 "$prefix-missing"
  project "$runner" answer-status "$job" --request-id "$missing_id" >"$prefix-missing-status.json"
  verify_answer_result "$prefix-missing-status.json" "$missing_id" unknown
  if project "$runner" answer "$job" <<<"$missing" >"$prefix-missing-replay.json" 2>"$prefix-missing-replay.log"; then
    fail 'An answer with no exact receipt was retried as a native operation.'
  fi
  verify_answer_result "$prefix-missing-replay.json" "$missing_id" unknown
  grep -Fq "answer-status $job --request-id $missing_id" "$prefix-missing-replay.log"
  project "$runner" job "$job" --local | jq -e --arg id "$interaction" '
    any(.attention.interactions[]; .interaction_id == $id and (.response_pending | not))
  ' >/dev/null

  lose_answer_reply "$runner" "$job" "$response" "$gate" accepted accepted 1 "$prefix-accepted"
  project "$runner" answer-status "$job" --request-id "$accepted_id" >"$prefix-recovered.json"
  verify_answer_result "$prefix-recovered.json" "$accepted_id" accepted
  project "$runner" answer "$job" <<<"$response" >"$prefix-replay.json"
  verify_answer_result "$prefix-replay.json" "$accepted_id" accepted
  if project "$runner" answer "$job" <<<"$changed" >"$prefix-conflict.json" 2>"$prefix-conflict.log"; then
    fail 'A different answer reused the recovered worker request ID.'
  fi
  test ! -s "$prefix-conflict.json"
  grep -Fq 'different interaction or response' "$prefix-conflict.log"
  project "$runner" answer-status "$job" --request-id "$missing_id" >"$prefix-missing-after-answer.json"
  verify_answer_result "$prefix-missing-after-answer.json" "$missing_id" unknown
  if project "$witness" answer-status "$job" --request-id "$accepted_id" >"$prefix-peer-status.json" 2>"$prefix-peer-status.log"; then
    fail 'The teammate read the owner’s private answer receipt.'
  fi
  test ! -s "$prefix-peer-status.json"
  grep -Fq 'another local runner' "$prefix-peer-status.log"

  answer_fixture_audit "$runner" "$gate/missing.json" "$prefix-missing-final.json" "$missing_id" withheld 0
  answer_fixture_audit "$runner" "$gate/accepted.json" "$prefix-accepted-final.json" "$accepted_id" accepted 1
  docker exec "$runner" touch "$gate/stop"
  wait_for 'the original daemon registration is restored' 40 0.25 docker exec "$runner" test -f "$gate/restored"
  docker exec "$runner" rm -r -- "$gate"
  project "$witness" job "$job" >"$prefix-peer-shared.json"
  if grep -Fq -e "$accepted_id" -e "$missing_id" -e "$interaction" \
    -e "$(jq -er .runtime_id <<<"$response")" -e "$(jq -er .instance_id <<<"$response")" -- "$prefix-peer-shared.json"; then
    fail 'A shared worker response exposed private answer identities.'
  fi
  printf '%s\n' "$job" >"$prefix-job.txt"
  cp "$prefix-replay.json" "$prefix-receipt.json"
  printf '%s\n' 'Recovered the one native answer after losing its acknowledgement. The answer with no exact receipt stayed unknown.'
}

answer_fixture_daemon_pid() {
  docker exec "$1" /fixture/out/bun -e '
    const { pid } = await Bun.file("/tmp/native-home/.tokn/sessions/viewer/daemon-control.json").json();
    if (!Number.isInteger(pid) || pid <= 1) process.exit(1);
    console.log(pid);
  '
}

verify_worker_answers_after_restart() {
  local runner=$1 prefix=$2 job accepted_id missing_id before after
  job=$(cat "$prefix-job.txt")
  accepted_id=$(jq -er .request_id "$prefix-recovered.json")
  missing_id=$(jq -er .request_id "$prefix-missing-status.json")
  before=$(answer_fixture_daemon_pid "$runner")
  docker exec "${provider_env[@]}" "$runner" timeout 25 /fixture/out/tokn-session daemon stop >"$prefix-daemon-stop.log"
  docker exec "${provider_env[@]}" "$runner" timeout 25 /fixture/out/tokn-session runtime list >/dev/null
  after=$(answer_fixture_daemon_pid "$runner")
  test "$before" != "$after"
  jq -n --argjson before "$before" --argjson after "$after" '{$before,$after}' >"$prefix-daemon-restart.json"
  project "$runner" answer-status "$job" --request-id "$accepted_id" >"$prefix-restarted-accepted.json"
  verify_answer_result "$prefix-restarted-accepted.json" "$accepted_id" accepted
  project "$runner" answer-status "$job" --request-id "$missing_id" >"$prefix-restarted-missing.json"
  verify_answer_result "$prefix-restarted-missing.json" "$missing_id" unknown
}
