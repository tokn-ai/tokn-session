# Shared helpers for the separate observer's project-only SSH outage.

read_observer_timeline() {
  local output=$1
  shift
  SWARM_FIXTURE_FORGE_ACTOR= project "$observer" timeline "$@" >"$output"
}

capture_observer_timeline_cursor() {
  local prefix=$1 task=$2
  wait_for 'the observer task timeline baseline' 20 0.25 read_observer_timeline "$prefix-before.json" "$task"
  jq -er --arg task "$task" '
    select(.task == $task and .history_gap == false and all(.events[]; .task == $task)) |
    .through_revision | numbers
  ' "$prefix-before.json"
}

disconnect_observer_timeline() {
  local prefix=$1 task=$2 cursor=$3
  stop_swarm_ssh_tunnel "$observer" project
  if SWARM_FIXTURE_PROJECT_TIMEOUT=10 read_observer_timeline "$prefix-offline.json" "$task" --after "$cursor" \
    2>"$prefix-offline.log"; then
    fail 'The observer read its task timeline with the project SSH forward down.'
  fi
  test ! -s "$prefix-offline.json"
  grep -Fq 'Could not confirm the local project request' "$prefix-offline.log"
  swarm_ssh_tunnel_ready "$observer" fixture 7670 7671
}

verify_observer_timeline_window() {
  local output=$1 baseline=$2 task=$3 cursor=$4
  jq -e --slurpfile baseline "$baseline" --arg task "$task" --argjson cursor "$cursor" '
    .project_id == $baseline[0].project_id and .task == $task and .history_gap == false and
    .available_after <= $cursor and .through_revision >= $cursor and
    (.through_revision as $through | all(.events[]; .task == $task and .revision > $cursor and .revision <= $through)) and
    ([.events[].revision] | . == (unique | sort))
  ' "$output" >/dev/null
}

verify_shared_timeline_redaction() {
  jq -es 'all(.[] | .. | objects;
    (has("native_session_id") or has("session_id") or has("session_key") or has("daemon_request_id") or
      has("credential") or has("runner_id") or has("git_common_dir") or has("worktree_path")) | not)
  ' "$@" >/dev/null
  if grep -Fq -e /fixture/workspaces/ -e /fixture/reviewer-private/ -e /tmp/native-grok/ \
    -e "$pilot_native" -e "$reviewer_native" -e DOCKER_PILOT_LOCAL_INITIAL -e DOCKER_REVIEWER_LOCAL_INITIAL -- "$@"; then
    fail 'The shared task timeline exposed private runner or coordinator data.'
  fi
}
