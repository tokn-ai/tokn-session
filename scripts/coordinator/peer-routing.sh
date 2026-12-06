# Sourced after the coordination scenario establishes its private sessions.

peer_import_audit() {
  docker exec "$owner" /fixture/out/bun -e '
    const [path, method] = process.argv.slice(1);
    const response = await fetch("http://127.0.0.1:7670/peer-import-audit/" + path, { method });
    if (!response.ok) process.exit(1);
    console.log(await response.text());
  ' "$1" "$2"
}

peer_model_held() {
  peer_import_audit "$1" GET | jq -e '.turns == 1 and .held' >/dev/null
}

peer_expect_turns() {
  peer_import_audit "$1" GET | jq -e --argjson turns "$2" '.turns == $turns and (.held | not)' >/dev/null
}

peer_fixture_reject() {
  local log=$1 pattern=$2
  shift 2
  if "$@" >"$evidence_dir/$log" 2>&1; then
    fail "Expected rejection in the peer routing fixture. See $log."
  fi
  grep -Eiq -- "$pattern" "$evidence_dir/$log"
}

peer_route_process() {
  docker exec "$reviewer" /fixture/out/bun -e '
    const fs = require("node:fs");
    const [operation, expected] = process.argv.slice(1);
    const matches = fs.readdirSync("/proc").filter((pid) => /^\d+$/.test(pid)).flatMap((pid) => {
      try {
        const path = "/proc/" + pid;
        const args = fs.readFileSync(path + "/cmdline", "utf8").split("\0").slice(0, -1);
        const profile = args.indexOf("--profile");
        if (args[0] !== "/fixture/out/tokn-coordinator" || profile < 0 ||
            args[profile + 1] !== "/tmp/swarm-profile" ||
            args.slice(-4, -1).join(" ") !== "coordinator peer-route observe" ||
            !/^[a-f0-9-]{36}$/.test(args.at(-1))) return [];
        const stat = fs.readFileSync(path + "/stat", "utf8");
        const fields = stat.slice(stat.lastIndexOf(") ") + 2).split(" ");
        if (["Z", "X", "x"].includes(fields[0])) return [];
        return [{ pid: Number(pid), start_ticks: fields[19], state: fields[0] }];
      } catch (error) {
        if (error.code === "ENOENT" || error.code === "ESRCH") return [];
        throw error;
      }
    });
    if (operation === "park") {
      if (matches.length !== 1) throw new Error("Expected exactly one reviewer peer route");
      process.kill(matches[0].pid, "SIGSTOP");
    } else if (operation === "kill") {
      const parked = JSON.parse(expected)[0];
      if (matches.length !== 1 || matches[0].pid !== parked.pid ||
          matches[0].start_ticks !== parked.start_ticks || matches[0].state !== "T") {
        throw new Error("The identified reviewer peer route is no longer parked");
      }
      process.kill(parked.pid, "SIGKILL");
    }
    console.log(JSON.stringify(matches));
  ' "$@"
}

peer_route_parked() {
  peer_route_process list | jq -e 'length == 1 and .[0].state == "T"' >/dev/null
}

peer_route_absent() {
  peer_route_process list | jq -e '. == []' >/dev/null
}

retained_native_input() {
  docker exec "$reviewer" /fixture/out/bun -e '
    const { createHmac, randomBytes } = require("node:crypto");
    const [coordinator, native, action, auditPath, delivery, recordPath, provider] = process.argv.slice(1);
    const endpoint = await Bun.file("/tmp/native-home/.tokn/sessions/viewer/daemon-control.json").json();
    if (!Number.isInteger(endpoint.port) || endpoint.port <= 0 || endpoint.port > 65535 ||
        !/^[A-Za-z0-9_-]{43}$/.test(endpoint.token)) process.exit(1);
    const base = "http://127.0.0.1:" + endpoint.port;
    const challenge = randomBytes(32).toString("base64url");
    const expected = createHmac("sha256", endpoint.token)
      .update("tokn-session-daemon/ready/v1:" + challenge).digest("base64url");
    const ready = await fetch(base + "/daemon/ready/" + challenge, { redirect: "error", signal: AbortSignal.timeout(2000) });
    if (!ready.ok || await ready.text() !== expected) process.exit(1);
    async function call(command, request) {
      const response = await fetch(base + "/api/v1/" + command, {
        method: "POST", redirect: "error", signal: AbortSignal.timeout(2000),
        headers: { "Content-Type": "application/json", Authorization: "Bearer " + endpoint.token },
        body: JSON.stringify({ request }),
      });
      if (!response.ok) process.exit(1);
      return response.json();
    }
    const binding = await call("get_managed_session", { request_id: coordinator });
    if (binding?.session_id !== native || binding.provider !== provider || !binding.session_key) process.exit(1);
    const model = await fetch("http://127.0.0.1:7670/" + auditPath).then((r) => r.json());
    if (model.turns !== 1 || typeof model.prompt !== "string") process.exit(1);
    if (recordPath) {
      const claim = await Bun.file(recordPath).json();
      if (claim.action_id !== action || (claim.input && (!claim.input.routed || claim.input.prompt !== model.prompt ||
          (claim.input.delivery_mode !== undefined && claim.input.delivery_mode !== delivery)))) {
        process.exit(1);
      }
    }
    const receipt = await call("get_session_input_receipt", {
      request_id: action, session_key: binding.session_key, text: model.prompt, delivery: delivery || null,
    });
    if (receipt.request_id !== action || receipt.status !== "accepted") process.exit(1);
    console.log(JSON.stringify({ daemon_pid: endpoint.pid, request_id: receipt.request_id, status: receipt.status }));
  ' "$1" "$reviewer_native" "$2" "$3" "$4" "${5:-}" "${6:-grok}"
}

retained_peer_input() {
  retained_native_input "$1" "$2" "peer-import-audit/$3" prompt "$4"
}

peer_route_delivered() {
  local selected=$1 action=$2 output=${3:-$evidence_dir/peer-route-delivered.json}
  project "$reviewer" coordinator peer-route status | jq -e --arg peer "$selected" --arg action "$action" '
    select(.status == "delivered" and .peer_request == $peer and .action_id == $action)
  ' >"$output"
}

fixture_manually_imports() {
  local selected=$1 at=$2 note=$3
  project "$reviewer" coordinator import "$selected" --at "$at" >"$evidence_dir/peer-route-manual-$selected.json"
  jq -e --arg peer "$selected" '.peer_request == $peer and .status == "delivered"' \
    "$evidence_dir/peer-route-manual-$selected.json" >/dev/null
  wait_transcript "$reviewer" "$reviewer_native" "DOCKER_PEER_IMPORTED $selected"
  check_once "$reviewer" "$reviewer_native" "$note"
  peer_expect_turns "$selected" 1
}

run_peer_routing() {
  local selected plain wrong stopped project_id coordinator add_revision stopped_revision action
  local observer_native record gate witness parked mark previous_answers
  selected=$(new_id)
  plain=$(new_id)
  wrong=$(new_id)
  stopped=$(new_id)
  project_id=$(project "$reviewer" status | jq -er .project_id)
  coordinator=$(project "$reviewer" coordinator status | jq -er --arg native "$reviewer_native" '
    select(.native_session_id == $native and .tool_access == "enabled") | .request_id
  ')
  record="/tmp/swarm-service/coordinators/$project_id/$reviewer_id/peer-import-$selected.json"
  gate="/tmp/swarm-peer-recovery-$selected"
  witness="$evidence_dir/peer-route-native-receipt.json"
  observer_native=$(start_coordinator "$observer" DOCKER_OBSERVER_LOCAL_INITIAL DOCKER_OBSERVER_NATIVE_READY)
  test "$observer_native" != "$pilot_native"
  test "$observer_native" != "$reviewer_native"

  project "$owner" peer request export-a --to reviewer --kind verify \
    --request-id "$plain" --note "SWARM_PEER_ROUTE_PLAIN $plain" >/dev/null
  project "$observer" peer request export-a --to reviewer --kind verify \
    --request-id "$wrong" --note "SWARM_PEER_ROUTE_WRONG_SENDER $wrong" >/dev/null
  project "$observer" peer route "$wrong" --at 1 >/dev/null
  drive "$owner" "$pilot_native" "DOCKER_TOOL_REQUEST_ROUTED_PEER $reviewer_id $selected" DOCKER_ROUTED_PEER_REQUESTED
  project "$reviewer" peer show "$selected" >"$evidence_dir/peer-route-unmarked.json"
  add_revision=$(jq -er --arg peer "$selected" --arg sender "$pilot_id" --arg recipient "$reviewer_id" '
      select(.id == $peer and .sender == $sender and .recipient == $recipient and .state.status == "pending" and
        .note == ("SWARM_PEER_ROUTE_HELD " + $peer)) | .revision
    ' "$evidence_dir/peer-route-unmarked.json")

  peer_fixture_reject peer-route-third-read.log 'no peer request|not available|forbidden' \
    project "$observer" peer show "$selected"
  peer_fixture_reject peer-route-third-mark.log 'no peer request|unknown peer request|not available|forbidden|only.*sender|not authorized' \
    project "$observer" peer route "$selected" --at "$add_revision"
  peer_fixture_reject peer-route-third-import.log 'no peer request|not available|forbidden' \
    project "$observer" coordinator import "$selected" --at "$add_revision"
  project "$reviewer" coordinator peer-route start --from pilot --task export-a >"$evidence_dir/peer-route-start.json"
  jq -e '.status == "watching" and .peer_request == null' "$evidence_dir/peer-route-start.json" >/dev/null
  peer_expect_turns "$selected" 0
  drive "$owner" "$pilot_native" "DOCKER_TOOL_ROUTE_PEER $selected $add_revision" DOCKER_PEER_EXPLICITLY_ROUTED
  project "$reviewer" peer show "$selected" >"$evidence_dir/peer-route-marked.json"
  jq -es 'length == 2 and .[0] == .[1]' "$evidence_dir/peer-route-unmarked.json" "$evidence_dir/peer-route-marked.json" >/dev/null

  wait_for 'the named reviewer receives the gated peer prompt' 60 0.25 peer_model_held "$selected"
  project "$reviewer" coordinator import-status "$selected" >"$evidence_dir/peer-route-claim.json"
  action=$(jq -er --arg peer "$selected" --arg coordinator "$coordinator" --argjson at "$add_revision" '
    select(.peer_request == $peer and .coordinator == $coordinator and .peer_revision == $at and .status == "claimed") |
    .action_id | select(test("^[a-f0-9-]{36}$"))
  ' "$evidence_dir/peer-route-claim.json")
  docker exec -d "$reviewer" sh -eu -c '
    exec 9<"$1.lock"
    flock -n 9
    : >"$2.ready"
    until test -f "$2.release"; do sleep 0.05; done
  ' sh "$record" "$gate"
  wait_for 'the private import record write lock' 40 0.25 docker exec "$reviewer" test -f "$gate.ready"
  parked=$(peer_route_process park)
  wait_for 'the original routing child is parked' 40 0.25 peer_route_parked
  peer_import_audit "$selected/release" POST | jq -e '.released' >/dev/null
  wait_for 'the original daemon retained the exact native input receipt' 60 0.25 \
    retained_peer_input "$coordinator" "$action" "$selected" "$record" >"$witness"
  jq -e --arg action "$action" '.request_id == $action and .status == "accepted"' "$witness" >/dev/null
  project "$reviewer" coordinator import-status "$selected" >"$evidence_dir/peer-route-lost-result.json"
  jq -es 'length == 2 and .[0] == .[1]' "$evidence_dir/peer-route-claim.json" "$evidence_dir/peer-route-lost-result.json" >/dev/null
  peer_route_process kill "$parked" >"$evidence_dir/peer-route-killed.json"
  wait_for 'the original routing child exits' 40 0.25 peer_route_absent
  docker exec "$reviewer" touch "$gate.release"
  wait_for 'the private import record write lock is released' 40 0.25 \
    docker exec "$reviewer" flock -n "$record.lock" true

  project "$reviewer" coordinator peer-route start --from pilot --task export-a >"$evidence_dir/peer-route-restart.json"
  wait_for 'the restarted route settles the original action' 80 0.25 peer_route_delivered "$selected" "$action"
  project "$reviewer" coordinator import-status "$selected" >"$evidence_dir/peer-route-settled.json"
  jq -e --arg action "$action" '.status == "delivered" and .action_id == $action' \
    "$evidence_dir/peer-route-settled.json" >/dev/null
  retained_peer_input "$coordinator" "$action" "$selected" "$record" |
    jq -es 'length == 2 and .[0] == .[1]' "$witness" - >/dev/null
  wait_transcript "$reviewer" "$reviewer_native" "DOCKER_PEER_IMPORTED $selected"
  check_once "$reviewer" "$reviewer_native" "SWARM_PEER_ROUTE_HELD $selected"
  peer_expect_turns "$selected" 1
  peer_expect_turns "$plain" 0
  peer_expect_turns "$wrong" 0

  project "$reviewer" coordinator peer-route stop >/dev/null
  project "$reviewer" coordinator peer-route start --from pilot --task export-a >"$evidence_dir/peer-route-rearmed.json"
  jq -e '.status == "watching" and .peer_request == null' "$evidence_dir/peer-route-rearmed.json" >/dev/null
  project "$reviewer" coordinator peer-route stop >"$evidence_dir/peer-route-stopped.json"
  jq -e '.status == "stopped"' "$evidence_dir/peer-route-stopped.json" >/dev/null
  wait_for 'the stopped route no longer has a child' 40 0.25 peer_route_absent
  project "$owner" peer request export-a --to reviewer --kind verify \
    --request-id "$stopped" --note "SWARM_PEER_ROUTE_STOPPED $stopped" >/dev/null
  mark=$(project "$owner" peer route "$stopped" --at 1)
  stopped_revision=$(jq -er --arg peer "$stopped" 'select(.id == $peer and .revision == 1) | .revision' <<<"$mark")
  peer_expect_turns "$stopped" 0
  fixture_manually_imports "$plain" 1 "SWARM_PEER_ROUTE_PLAIN $plain"
  peer_expect_turns "$stopped" 0
  fixture_manually_imports "$stopped" "$stopped_revision" "SWARM_PEER_ROUTE_STOPPED $stopped"
  peer_expect_turns "$wrong" 0

  previous_answers=$(transcript "$reviewer" "$reviewer_native" | assistant_count DOCKER_REVIEWER_RESPONSE_COMPLETE)
  drive "$reviewer" "$reviewer_native" "DOCKER_TOOL_ANSWER $selected $add_revision" \
    DOCKER_REVIEWER_RESPONSE_COMPLETE "$((previous_answers + 1))"
  project "$owner" peer show "$selected" >"$evidence_dir/peer-route-answer.json"
  jq -e --arg peer "$selected" --arg sender "$pilot_id" --arg reviewer "$reviewer_id" --argjson before "$add_revision" '
    .id == $peer and .sender == $sender and .recipient == $reviewer and .revision == ($before + 1) and
    .state.status == "answered" and .state.result.summary == "DOCKER_NATIVE_REPLY"
  ' "$evidence_dir/peer-route-answer.json" >/dev/null
  check_once "$reviewer" "$reviewer_native" "SWARM_PEER_ROUTE_HELD $selected"
  peer_expect_turns "$selected" 1

  project "$observer" status | jq -e --arg native "$reviewer_native" --arg action "$action" --arg peer "$selected" '
    tostring | [contains($native), contains($action), contains($peer), contains("SWARM_PEER_ROUTE_")] | any | not
  ' >/dev/null
  transcript "$observer" "$observer_native" | jq -es '
    all(.[]; (.text // "") | contains("SWARM_PEER_ROUTE_") | not)
  ' >/dev/null
  project "$reviewer" coordinator status | jq -e --arg native "$reviewer_native" --arg coordinator "$coordinator" '
    .native_session_id == $native and .request_id == $coordinator and .tool_access == "enabled"
  ' >/dev/null
  project "$observer" coordinator peer-route start --from pilot --task export-a >"$evidence_dir/peer-route-third-start.json"
  jq -e '.status == "watching" and .peer_request == null' "$evidence_dir/peer-route-third-start.json" >/dev/null
  printf '%s\n' 'The named reviewer received one routed Grok turn and answered the pilot. Process restart settled the retained action, and manual imports still worked after Stop.'
}

peer_route_revocation_seen() {
  project "$observer" coordinator peer-route status | jq -e '
    select(.status == "authorization_ended" and .peer_request == null and .action_id == null)
  ' >"$evidence_dir/peer-route-third-revoked.json"
}
