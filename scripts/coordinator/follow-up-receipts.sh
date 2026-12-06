# Optional native follow-up evidence for the isolated Grok scenario.

manual_input_audit() {
  docker exec "$owner" /fixture/out/bun -e '
    const [path, method] = process.argv.slice(1);
    const response = await fetch("http://127.0.0.1:7670/manual-follow-up-audit/" + path, { method });
    if (!response.ok) process.exit(1);
    console.log(await response.text());
  ' "$1" "$2"
}

manual_input_held() {
  manual_input_audit "$1" GET | jq -e '.turns == 1 and .held' >/dev/null
}

idle_manual_coordinator() {
  project "$reviewer" coordinator status | jq -er --arg native "$reviewer_native" '
    select(.native_session_id == $native and .status == "idle") | .request_id
  '
}

manual_coordinator_process() {
  docker exec "$reviewer" /fixture/out/bun -e '
    const fs = require("node:fs");
    const [pidFile, request, operation, expected] = process.argv.slice(1);
    const pidText = fs.readFileSync(pidFile, "utf8").trim();
    if (!/^[1-9][0-9]*$/.test(pidText)) process.exit(1);
    const pid = Number(pidText);
    if (!Number.isSafeInteger(pid) || pid <= 1) process.exit(1);
    const path = "/proc/" + pid;
    const args = fs.readFileSync(path + "/cmdline", "utf8").split("\0").slice(0, -1);
    const profile = args.indexOf("--profile");
    if (args[0] !== "/fixture/out/tokn-coordinator" || profile < 0 || args[profile + 1] !== "/tmp/swarm-profile" ||
        args.slice(-4).join(" ") !== "coordinator send --request-id " + request) process.exit(1);
    const stat = fs.readFileSync(path + "/stat", "utf8");
    const fields = stat.slice(stat.lastIndexOf(") ") + 2).split(" ");
    const identity = { pid, start_ticks: fields[19], state: fields[0] };
    if (!/^\d+$/.test(identity.start_ticks) || ["Z", "X", "x"].includes(identity.state)) process.exit(1);
    if (operation === "park") {
      process.kill(pid, "SIGSTOP");
    } else {
      const parked = JSON.parse(expected);
      if (parked.pid !== pid || parked.start_ticks !== identity.start_ticks || identity.state !== "T") process.exit(1);
      if (operation === "kill") process.kill(pid, "SIGKILL");
    }
    console.log(JSON.stringify(identity));
  ' "$@"
}

manual_follow_up_hidden() {
  local witness=$1 task=$2 prefix=$3 secret
  shift 3
  project "$witness" status >"$prefix-shared-status.json"
  project "$witness" task "$task" >"$prefix-shared-task.json"
  project "$witness" attention >"$prefix-shared-attention.json"
  for secret in "$@"; do
    if grep -Fq -- "$secret" "$prefix"-shared-{status,task,attention}.json; then
      fail 'A private manual follow-up value appeared in a shared response.'
    fi
  done
}

run_coordinator_follow_up_receipt() {
  local creation request marker prompt ack pid_file send_pid parked prefix status=0
  prefix="$evidence_dir/manual-coordinator"
  wait_for 'the original reviewer coordinator is idle' 60 0.25 idle_manual_coordinator >"$prefix-creation.txt"
  creation=$(cat "$prefix-creation.txt")
  request=$(new_id)
  marker=$(new_id)
  prompt="SWARM_MANUAL_COORDINATOR_FOLLOW_UP $marker"
  ack="DOCKER_MANUAL_COORDINATOR_FOLLOW_UP_DONE $marker"
  pid_file="/tmp/swarm-manual-send-$request.pid"
  printf '%s' "$prompt" |
    SWARM_FIXTURE_PROJECT_TIMEOUT=130 SWARM_FIXTURE_PROJECT_PID_FILE="$pid_file" \
      project "$reviewer" coordinator send --request-id "$request" >"$prefix-lost.json" 2>"$prefix-lost.log" &
  send_pid=$!
  wait_for 'the manual coordinator input reaches the gated native turn' 60 0.25 manual_input_held "$marker"
  parked=$(manual_coordinator_process "$pid_file" "$request" park)
  wait_for 'the original manual send process is parked' 40 0.25 \
    manual_coordinator_process "$pid_file" "$request" inspect "$parked" >/dev/null
  manual_input_audit "$marker/release" POST | jq -e '.released' >/dev/null
  wait_for 'the original daemon retained the accepted manual input' 60 0.25 \
    retained_native_input "$creation" "$request" "manual-follow-up-audit/$marker" '' >"$prefix-native-receipt.json"
  jq -e --arg request "$request" '.request_id == $request and .status == "accepted"' \
    "$prefix-native-receipt.json" >/dev/null
  project "$reviewer" coordinator send-status "$request" >"$prefix-parked-status.json"
  jq -e --arg request "$request" '.request_id == $request and .status == "unknown"' \
    "$prefix-parked-status.json" >/dev/null
  test ! -s "$prefix-lost.json"
  manual_coordinator_process "$pid_file" "$request" kill "$parked" >"$prefix-killed.json"
  wait "$send_pid" || status=$?
  test "$status" -ne 0
  test ! -s "$prefix-lost.json"

  project "$reviewer" coordinator send-status "$request" >"$prefix-recovered.json"
  jq -e --arg request "$request" '.request_id == $request and .status == "accepted"' \
    "$prefix-recovered.json" >/dev/null
  printf '%s' "$prompt" | project "$reviewer" coordinator send --request-id "$request" >"$prefix-replay.json"
  jq -e --arg request "$request" '.request_id == $request and .status == "accepted"' "$prefix-replay.json" >/dev/null
  if printf '%s changed' "$prompt" | project "$reviewer" coordinator send --request-id "$request" \
    >"$prefix-conflict.json" 2>"$prefix-conflict.log"; then
    fail 'A different coordinator input reused a recorded manual send ID.'
  fi
  test ! -s "$prefix-conflict.json"
  grep -Fq 'different input or delivery' "$prefix-conflict.log"
  peer_fixture_reject manual-coordinator-teammate.log 'No private follow-up matches this request and target' \
    project "$observer" coordinator send-status "$request"
  wait_transcript "$reviewer" "$reviewer_native" "$ack"
  check_once "$reviewer" "$reviewer_native" "$prompt"
  manual_input_audit "$marker" GET | jq -e '.turns == 1 and (.held | not)' >/dev/null
  manual_follow_up_hidden "$observer" export-a "$prefix" "$request" "$marker" "$reviewer_native"
  printf '%s\n' 'The reviewer recovered a lost manual coordinator response from the original daemon without another native delivery.'
}
