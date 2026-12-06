# Sourced by test-coordinator-docker.sh after the isolated model and clients are ready.

assistant_count() {
  jq -es --arg marker "$1" '
    [.[] | select(.type == "message" and .role == "assistant" and (.text | contains($marker)))] | length
  '
}

wait_transcript() (
  who=$1
  native=$2
  marker=$3
  attempts=0
  until log=$(transcript "$who" "$native" 2>/dev/null) &&
    count=$(printf '%s\n' "$log" | assistant_count "$marker") &&
    [ "$count" -gt 0 ]; do
    attempts=$((attempts + 1))
    [ "$attempts" -lt 240 ] || fail "Native transcript did not receive $marker"
    sleep 0.25
  done
)

check_once() (
  who=$1
  native=$2
  marker=$3
  log=$(transcript "$who" "$native") || fail "Could not read native session $native"
  printf '%s\n' "$log" | jq -es --arg marker "$marker" '
    [.[] | select(.type == "message" and .role == "user" and (.text | contains($marker)))] | length == 1
  ' >/dev/null || fail "Expected exactly one native user message for $marker"
)

start_coordinator() (
  who=$1
  initial=$2
  ready=$3
  teammate=${4:-}
  if [[ ${workspace_coordinator_start_enabled:-0} == 1 && -n $teammate ]]; then
    set -e
    # Keep fixture process output out of the native ID returned below.
    workspace_coordinator_start "$who" /tmp/native-workspace "$initial" "$teammate" >&2
  else
    printf '%s' "$initial" | project "$who" coordinator start --source grok --tools --cwd /tmp/native-workspace >/dev/null
  fi
  attempts=0
  until current=$(project "$who" coordinator status) && native=$(printf '%s\n' "$current" |
    jq -er 'select(.status == "idle" and .first_input == "accepted") | .native_session_id // empty'); do
    attempts=$((attempts + 1))
    if [ "$attempts" -ge 240 ]; then
      printf '%s\n' "$current" >&2
      fail "The Grok coordinator did not report an accepted native session"
    fi
    sleep 0.25
  done
  wait_transcript "$who" "$native" "$ready"
  check_once "$who" "$native" "$initial"
  printf '%s\n' "$native"
)

coordinator_tool_expected() {
  case "$1:$2" in
    DOCKER_TOOL_PLAN:swarm__project_overview|DOCKER_TOOL_PLAN:swarm__add_task) ;;
    DOCKER_TOOL_DISPATCH:swarm__worker_targets|DOCKER_TOOL_DISPATCH:swarm__start_worker|DOCKER_TOOL_DISPATCH:swarm__request_peer) ;;
    DOCKER_TOOL_ANSWER:swarm__peer_inbox|DOCKER_TOOL_ANSWER:swarm__answer_peer) ;;
    DOCKER_TOOL_REQUEST_ROUTED_PEER:swarm__request_peer|DOCKER_TOOL_ROUTE_PEER:swarm__route_peer) ;;
    DOCKER_HANDOFF_REQUEST:swarm__request_peer) ;;
    DOCKER_HANDOFF_IMPORT:swarm__peer_inbox|DOCKER_HANDOFF_IMPORT:swarm__read_task|DOCKER_HANDOFF_IMPORT:swarm__worker_targets|DOCKER_HANDOFF_IMPORT:swarm__start_worker) ;;
    DOCKER_HANDOFF_REPORT:swarm__peer_inbox|DOCKER_HANDOFF_REPORT:swarm__read_task|DOCKER_HANDOFF_REPORT:swarm__read_artifact|DOCKER_HANDOFF_REPORT:swarm__answer_peer) ;;
    DOCKER_HANDOFF_ACK:swarm__peer_inbox|DOCKER_HANDOFF_ACK:swarm__read_task) ;;
    DOCKER_READ_REVIEW_ARTIFACT:swarm__read_task|DOCKER_READ_REVIEW_ARTIFACT:swarm__read_artifact) ;;
    DOCKER_READ_REVIEW_ARTIFACT_DECISION:swarm__read_task|DOCKER_READ_REVIEW_ARTIFACT_DECISION:swarm__read_artifact) ;;
    *) return 1 ;;
  esac
}

drive() (
  who=$1
  native=$2
  message=$3
  marker=$4
  expected_count=${5:-1}
  watch=${6:-}
  turn=${message%% *}
  turn_state=$(mktemp -d "$evidence_dir/coordination-turn.XXXXXX")
  (
    # A project action can also start this native turn, using the same per-use
    # approval checks as a directly submitted coordinator message.
    if {
      if [ "$#" -gt 6 ]; then
        "${@:7}"
      else
        printf '%s' "$message" | project "$who" coordinator send
      fi
    } >"$turn_state/send.json" 2>"$turn_state/send.log"; then
      printf '%s\n' accepted >"$turn_state/result"
    else
      printf '%s\n' failed >"$turn_state/result"
    fi
  ) &
  ticket=$!
  attempts=0
  previous=
  while :; do
    if [ -f "$turn_state/result" ] && [ "$(cat "$turn_state/result")" = failed ]; then
      cat "$turn_state/send.log" >&2
      fail "Coordinator could not submit $turn"
    fi
    log=$(transcript "$who" "$native" 2>/dev/null || true)
    count=$(printf '%s\n' "$log" | assistant_count "$marker")
    [ "$count" -lt "$expected_count" ] || break

    attention=$(project "$who" coordinator requests 2>/dev/null || true)
    pending=$(printf '%s\n' "$attention" | jq -cs --arg previous "$previous" '
      [.[-1].interactions[]? | select(.kind == "permission" and (.response_pending | not) and .interaction_id != $previous)]
    ')
    pending_count=$(printf '%s\n' "$pending" | jq -er length)
    [ "$pending_count" -le 1 ] || fail "More than one coordinator tool requested permission in $turn"
    if [ "$pending_count" -eq 1 ]; then
      tool=$(printf '%s\n' "$pending" | jq -er '.[0].title')
      coordinator_tool_expected "$turn" "$tool" || fail "Unexpected coordinator tool $tool in $turn"
      previous=$(printf '%s\n' "$pending" | jq -er '.[0] | select(.permission_decisions | index("allow_once")) | .interaction_id') ||
        fail "The coordinator did not offer per-use approval for $tool"
      if [ -n "$watch" ]; then
        wait_for 'the exact Grok permission in the private coordinator watch' 100 0.25 private_watch_event "$watch" '
          .type == "snapshot" and .receipt.provider == "grok" and .receipt.session_id == $native and
            any(.attention.interactions[]?; .kind == "permission" and .interaction_id == $permission
              and .title == $tool and (.response_pending | not))
        ' --arg native "$native" --arg permission "$previous" --arg tool "$tool"
      fi
      response=$(printf '%s\n' "$attention" | jq -ce \
        --arg action "$(new_id)" --arg interaction "$previous" '
        {
          type: "rpc", request_id: $action, runtime_id, instance_id, interaction_id: $interaction,
          response: {type: "permission", decision: "allow_once"}
        }
      ')
      if [[ ${workspace_coordinator_conversation:-0} == 1 && $who == "$reviewer" && $turn == DOCKER_TOOL_ANSWER ]]; then
        workspace_coordinator_conversation_answer "$who" export-a "$response" "permission-$expected_count"
      else
        printf '%s' "$response" | project "$who" coordinator answer |
          jq -e '.status == "accepted" or .status == "pending"' >/dev/null ||
          fail "Grok did not accept permission for $tool"
      fi
    fi
    attempts=$((attempts + 1))
    if [ "$attempts" -ge 240 ]; then
      printf '%s\n%s\n' "$attention" "$log" | tail -20 >&2
      fail "Coordinator did not finish $turn"
    fi
    sleep 0.25
  done
  wait "$ticket"
  if [ "$(cat "$turn_state/result")" != accepted ]; then
    cat "$turn_state/send.log" >&2
    fail "Coordinator did not accept $turn"
  fi
  count=$(transcript "$who" "$native" | assistant_count "$marker")
  [ "$count" -eq "$expected_count" ] || fail "Unexpected replay count for $marker"
)

lose_worktree_add_result() {
  local checkout=$1 shim=/tmp/swarm-prepare-git
  shift
  docker exec -i "$owner" sh -eu -c '
    umask 077
    mkdir "$1"
    cat > "$1/git"
    chmod 700 "$1/git"
  ' sh "$shim" <<'GIT_SHIM'
#!/bin/sh
set -eu
previous=
adds_worktree=0
matches_destination=0
for argument do
  if [ "$previous" = worktree ] && [ "$argument" = add ]; then
    adds_worktree=1
  fi
  if [ "$argument" = "$SWARM_FIXTURE_LOST_WORKTREE" ]; then
    matches_destination=1
  fi
  previous=$argument
done
if [ "$adds_worktree" -eq 0 ]; then
  exec /usr/bin/git "$@"
fi
test "$matches_destination" -eq 1
test ! -e "$SWARM_FIXTURE_GIT_SHIM/succeeded"
/usr/bin/git "$@"
printf '%s\n' "$SWARM_FIXTURE_LOST_WORKTREE" > "$SWARM_FIXTURE_GIT_SHIM/succeeded"
exit 73
GIT_SHIM

  # project() fixes PATH. Change it only for this confirmation, on the same runner.
  if docker exec -i --env "PATH=$shim:/fixture/out:/usr/bin:/bin" \
    --env HOME=/tmp/native-home --env USERPROFILE=/tmp/native-home \
    --env "SWARM_FIXTURE_GIT_SHIM=$shim" --env "SWARM_FIXTURE_LOST_WORKTREE=$checkout" \
    "$owner" /fixture/out/tokn-coordinator --json --workspace /tmp/swarm-board --state-dir /tmp/swarm-service \
    --tokn-session /fixture/out/tokn-session project --profile /tmp/swarm-profile "$@" \
    >"$evidence_dir/worktree-export-b-interrupted.log" 2>&1; then
    fail "Worktree preparation unexpectedly succeeded after losing Git's result"
  fi
  test "$(docker exec "$owner" cat "$shim/succeeded")" = "$checkout"
}

check_worktree_lock() {
  local primary=$1 checkout=$2 locked=$3 output=$4
  docker exec "$owner" git -C "$primary" worktree list --porcelain >"$output"
  awk -v target="$checkout" -v expected_locks="$locked" '
    $1 == "worktree" { selected = ($0 == "worktree " target); if (selected) registrations++ }
    selected && $1 == "locked" { locks++ }
    END { exit !(registrations == 1 && locks + 0 == expected_locks) }
  ' "$output"
}

prepare_task_checkout() {
  local task=$1 primary=$2 checkout=$3 base=$4
  local preview="$evidence_dir/worktree-$task-preview.json"
  local prepared="$evidence_dir/worktree-$task-prepared.json"
  local replay="$evidence_dir/worktree-$task-replay.json"
  local registrations refs checkpoint request fingerprint git_dir=
  local -a plan=(prepare-worktree "$task" --from "$primary" --destination "$checkout" --base dev --branch "$task" --remote origin)

  registrations=$(docker exec "$owner" git -C "$primary" worktree list --porcelain)
  refs=$(docker exec "$owner" git -C "$primary" for-each-ref --format='%(refname) %(objectname)' refs/heads)
  project "$owner" "${plan[@]}" --preview >"$preview"
  jq -e --arg task "$task" --arg checkout "$checkout" --arg base "$base" '
    .task == $task and .target.destination == $checkout and .target.base_ref == "refs/heads/dev" and
      .target.base_head == $base and .target.branch == $task and .target.remote == "origin" and
      .target.repository == "fixture-owner/swarm-reviews"
  ' "$preview" >/dev/null
  docker exec "$owner" test ! -e "$checkout" || fail "Preparing a preview created $task's destination"
  test "$(docker exec "$owner" git -C "$primary" worktree list --porcelain)" = "$registrations"
  test "$(docker exec "$owner" git -C "$primary" for-each-ref --format='%(refname) %(objectname)' refs/heads)" = "$refs"

  checkpoint=$(jq -er '.board_revision | numbers' "$preview")
  request=$(jq -er '.request_id | strings' "$preview")
  fingerprint=$(jq -er '.target_fingerprint | strings' "$preview")
  local -a confirmed=("${plan[@]}" --at "$checkpoint" --request-id "$request" --expect-target "$fingerprint")
  if [[ "$task" == export-b ]]; then
    lose_worktree_add_result "$checkout" "${confirmed[@]}"
    check_worktree_lock "$primary" "$checkout" 1 "$evidence_dir/worktree-export-b-locked.txt"
    git_dir=$(docker exec "$owner" git -C "$checkout" rev-parse --absolute-git-dir)
  fi
  project "$owner" "${confirmed[@]}" >"$prepared"
  jq -e --arg task "$task" --arg request "$request" --arg checkout "$checkout" \
    --arg common "$primary/.git" --arg base "$base" '
    .task == $task and .request_id == $request and .remote == "origin" and
      (.target | .worktree == $checkout and .git_common_dir == $common and .branch == $task and .head == $base and
        .base_ref == "refs/heads/dev" and .base_head == $base and .dirty == false)
  ' "$prepared" >/dev/null
  registrations=$(docker exec "$owner" git -C "$primary" worktree list --porcelain)
  refs=$(docker exec "$owner" git -C "$primary" for-each-ref --format='%(refname) %(objectname)' refs/heads)
  project "$owner" "${confirmed[@]}" >"$replay"
  jq -es '
    length == 2 and ([.[] | {task,request_id,target,remote}] | .[0] == .[1])
  ' "$prepared" "$replay" >/dev/null
  test "$(docker exec "$owner" git -C "$primary" worktree list --porcelain)" = "$registrations"
  test "$(docker exec "$owner" git -C "$primary" for-each-ref --format='%(refname) %(objectname)' refs/heads)" = "$refs"
  test "$(docker exec "$owner" git -C "$checkout" rev-parse --verify HEAD)" = "$base"
  test -z "$(docker exec "$owner" git -C "$checkout" status --porcelain)"
  if [[ "$task" == export-b ]]; then
    check_worktree_lock "$primary" "$checkout" 0 "$evidence_dir/worktree-export-b-recovered.txt"
    test "$(docker exec "$owner" git -C "$checkout" rev-parse --absolute-git-dir)" = "$git_dir"
    printf '%s\n' 'Exact retry recovered the same export B checkout and cleared its Git lock after losing the creation result.'
  fi
}

reject_occupied_checkout() {
  local primary=$1 destination=$2
  local preview="$evidence_dir/worktree-occupied-preview.json"
  local checkpoint request fingerprint registrations refs
  local -a plan=(prepare-worktree export-a --from "$primary" --destination "$destination" --base dev
    --branch export-a-occupied --remote origin)

  project "$owner" "${plan[@]}" --preview >"$preview"
  checkpoint=$(jq -er '.board_revision | numbers' "$preview")
  request=$(jq -er '.request_id | strings' "$preview")
  fingerprint=$(jq -er '.target_fingerprint | strings' "$preview")
  registrations=$(docker exec "$owner" git -C "$primary" worktree list --porcelain)
  refs=$(docker exec "$owner" git -C "$primary" for-each-ref --format='%(refname) %(objectname)' refs/heads)
  docker exec "$owner" sh -eu -c '
    mkdir "$1"
    printf "untouched fixture occupant\n" > "$1/occupant.txt"
  ' sh "$destination"
  if project "$owner" "${plan[@]}" --at "$checkpoint" --request-id "$request" --expect-target "$fingerprint" \
    >"$evidence_dir/worktree-occupied-rejected.log" 2>&1; then
    fail "Worktree preparation accepted a destination occupied after preview"
  fi
  grep -Eiq 'destination|already exists|occupied' "$evidence_dir/worktree-occupied-rejected.log"
  test "$(docker exec "$owner" cat "$destination/occupant.txt")" = 'untouched fixture occupant'
  test "$(docker exec "$owner" git -C "$primary" worktree list --porcelain)" = "$registrations"
  test "$(docker exec "$owner" git -C "$primary" for-each-ref --format='%(refname) %(objectname)' refs/heads)" = "$refs"
}

prepare_worktrees() {
  local fixture=/fixture/workspaces
  local primary="$fixture/swarm-git" base task checkout head approval
  docker exec "$owner" sh -eu -c '
    primary=$1
    mkdir -p "$primary"
    git -C "$primary" init -q -b dev
    git -C "$primary" config core.hooksPath /dev/null
    git -C "$primary" config user.name "Swarm Fixture"
    git -C "$primary" config user.email swarm-fixture@example.invalid
    git -C "$primary" config commit.gpgsign false
    git -C "$primary" remote add origin ssh://git@github.com/fixture-owner/swarm-reviews.git
    printf "BASE\n" > "$primary/fixture.txt"
    git -C "$primary" add -- fixture.txt
    git -C "$primary" commit -q -m "seed the common fixture"
  ' sh "$primary"
  base=$(docker exec "$owner" git -C "$primary" rev-parse refs/heads/dev)
  reject_occupied_checkout "$primary" "$fixture/occupied-worktree"
  for task in export-a export-b; do
    prepare_task_checkout "$task" "$primary" "$fixture/$task" "$base"
  done
  project "$observer" status | jq -e '.jobs == []' >/dev/null
  printf '%s\n' 'Both task worktrees were prepared through the CLI. Preview and replay preserved Git registrations, and the occupied destination was rejected.'

  docker exec "$owner" sh -eu -c '
    fixture=$1
    primary=$fixture/swarm-git
    printf "FAIL\n" > "$fixture/export-a/fixture.txt"
    git -C "$fixture/export-a" commit -q --only -m "seed the failing feature fixture" -- fixture.txt
    test "$(git -C "$fixture/export-a" rev-parse HEAD^)" = "$(git -C "$primary" rev-parse refs/heads/dev)"
    test "$(git -C "$fixture/export-b" rev-parse HEAD)" = "$(git -C "$primary" rev-parse refs/heads/dev)"
    remote=$fixture/swarm-remote.git
    git init -q --bare --initial-branch=dev "$remote"
    git --git-dir="$remote" config core.logAllRefUpdates always
    git -C "$primary" push -q "$remote" refs/heads/dev:refs/heads/dev
    for branch in export-a export-b; do
      test "$(git -C "$fixture/$branch" branch --show-current)" = "$branch"
      test "$(git -C "$fixture/$branch" rev-parse --path-format=absolute --git-common-dir)" = "$primary/.git"
      test -z "$(git -C "$fixture/$branch" status --porcelain)"
    done
  ' sh "$fixture"
  for task in export-a export-b; do
    checkout="$fixture/$task"
    head=$(docker exec "$owner" git -C "$checkout" rev-parse HEAD)
    base=$(docker exec "$owner" git -C "$checkout" rev-parse refs/heads/dev)
    approval="$evidence_dir/worker-$task-approval.json"
    project "$owner" coordinator allow-worker --task "$task" --source grok \
      --cwd "$checkout" --base dev --remote origin >"$approval"
    jq -e --arg task "$task" --arg checkout "$checkout" --arg head "$head" --arg base "$base" '
      .grant.task == $task and .grant.provider == "grok" and .grant.repository == "fixture-owner/swarm-reviews" and
      .grant.branch == $task and .grant.head == $head and .grant.base_ref == "refs/heads/dev" and .grant.base_head == $base and
      .target.worktree == $checkout and .target.git_common_dir == "/fixture/workspaces/swarm-git/.git" and
      .target.branch == $task and .target.head == $head and .target.base_ref == "refs/heads/dev" and
      .target.base_head == $base and .target.dirty == false
    ' "$approval" >/dev/null || fail "The worker approval for $task did not match its checkout"
  done
}

settled_jobs() (
  attempts=0
  until shared=$(project "$observer" status) && jobs=$(printf '%s\n' "$shared" | jq -ce '
    [.jobs[] | select(.provider == "grok" and .observation.has_session == true and .observation.status == "idle")
      | {id, task, owner, target}] | sort_by(.task) | select(length == 2 and map(.task) == ["export-a", "export-b"])
  ') && [ "$(printf '%s\n' "$shared" | jq -er '.jobs | length')" -eq 2 ]; do
    attempts=$((attempts + 1))
    if [ "$attempts" -ge 240 ]; then
      printf '%s\n' "$shared" >&2
      fail "Two Grok jobs did not settle on the shared project"
    fi
    sleep 0.25
  done
  printf '%s\n' "$jobs"
)

worker_session() {
  project "$owner" job "$1" --local | jq -er '
    .receipt | select(.provider == "grok" and .status == "idle" and .creation_input_state == "accepted") | .session_id
  '
}

pending_request() {
  project "$reviewer" peer inbox | jq -ce --arg sender "$pilot_id" --arg receiver "$reviewer_id" '
    .requests | select(length == 1) | .[0] |
    select(.sender == $sender and .recipient == $receiver and .state.status == "pending" and
      .task == "export-a" and .kind == "verify" and .note == "DOCKER_NATIVE_REQUEST")
  '
}

peer_reply_settled() {
  project "$owner" peer show "$request_id" | jq -e --arg id "$request_id" --arg reviewer "$reviewer_id" '
    .id == $id and .recipient == $reviewer and .revision == 2 and
    .state.status == "answered" and .state.result.summary == "DOCKER_NATIVE_REPLY"
  ' >/dev/null
}

assert_private_coordination() {
  project "$observer" peer inbox | jq -e '.requests == []' >/dev/null ||
    fail "The observer received a private peer request"
  if transcript "$observer" "$pilot_native" >/dev/null 2>&1 || transcript "$observer" "$reviewer_native" >/dev/null 2>&1; then
    fail "The observer could read another teammate’s native coordinator"
  fi
  owner_log=$(transcript "$owner" "$pilot_native")
  reviewer_log=$(transcript "$reviewer" "$reviewer_native")
  if printf '%s\n' "$owner_log" | grep -F DOCKER_REVIEWER_LOCAL_INITIAL >/dev/null ||
    printf '%s\n' "$reviewer_log" | grep -F DOCKER_PILOT_LOCAL_INITIAL >/dev/null; then
    fail "A private coordinator prompt crossed into the other coordinator"
  fi
  shared=$(project "$observer" status)
  printf '%s\n' "$shared" | jq -e \
    --arg pilot "$pilot_native" --arg reviewer "$reviewer_native" --arg worker_a "$coord_worker_a" --arg worker_b "$coord_worker_b" '
    tostring | [contains($pilot), contains($reviewer), contains($worker_a), contains($worker_b),
      test("DOCKER_(PILOT|REVIEWER)_LOCAL_INITIAL|DOCKER_NATIVE_(REQUEST|REPLY)|/fixture/workspaces/export-")] | any | not
  ' >/dev/null || fail "Shared project status exposed native IDs, private messages, or checkout paths"
}

docker exec "$owner" /fixture/out/tokn-coordinator --workspace /tmp/swarm-board init --brief 'Synthetic native coordination' >/dev/null
project "$owner" init --owner pilot >/dev/null
serve
invite reviewer "$reviewer"
invite observer "$observer"

pilot_native=$(start_coordinator "$owner" DOCKER_PILOT_LOCAL_INITIAL DOCKER_PILOT_NATIVE_READY pilot)
reviewer_native=$(start_coordinator "$reviewer" DOCKER_REVIEWER_LOCAL_INITIAL DOCKER_REVIEWER_NATIVE_READY reviewer)
[ "$pilot_native" != "$reviewer_native" ] || fail "Teammates received the same native coordinator"
if [[ ${workspace_coordinator_start_enabled:-0} == 1 ]]; then
  workspace_coordinator_start_verify_profiles "$pilot_native" "$reviewer_native" DOCKER_PILOT_LOCAL_INITIAL DOCKER_REVIEWER_LOCAL_INITIAL
fi

coord_snapshot=$(project "$owner" status)
coord_revision=$(printf '%s\n' "$coord_snapshot" | jq -er .board_revision)
pilot_id=$(printf '%s\n' "$coord_snapshot" | jq -er '.members[] | select(.name == "pilot") | .id')
reviewer_id=$(printf '%s\n' "$coord_snapshot" | jq -er '.members[] | select(.name == "reviewer") | .id')
drive "$owner" "$pilot_native" "DOCKER_TOOL_PLAN $coord_revision" DOCKER_PLAN_COMPLETE
project "$owner" status | jq -e '[.tasks[].id] | sort == ["export-a", "export-b"]' >/dev/null
printf '%s\n' 'The pilot coordinator planned both shared tasks through its scoped tools.'
if [[ ${workspace_coordinator_conversation:-0} == 1 ]]; then
  workspace_coordinator_conversation_scope export-a "$pilot_native" "$reviewer_native" \
    DOCKER_PILOT_LOCAL_INITIAL DOCKER_REVIEWER_LOCAL_INITIAL
fi

source "$scenario_dir/task-blockers.sh"
run_task_blockers

prepare_worktrees
drive "$owner" "$pilot_native" "DOCKER_TOOL_DISPATCH $reviewer_id" DOCKER_DISPATCH_COMPLETE
coord_jobs=$(settled_jobs)
coord_job_a=$(printf '%s\n' "$coord_jobs" | jq -er '.[0].id')
coord_job_b=$(printf '%s\n' "$coord_jobs" | jq -er '.[1].id')
[ "$coord_job_a" = "$(jq -er .grant.job_id "$evidence_dir/worker-export-a-approval.json")" ] &&
  [ "$coord_job_b" = "$(jq -er .grant.job_id "$evidence_dir/worker-export-b-approval.json")" ] ||
  fail "Grok dispatched a job outside the approved checkout grants"
coord_worker_a=$(worker_session "$coord_job_a")
coord_worker_b=$(worker_session "$coord_job_b")
[ "$coord_worker_a" != "$coord_worker_b" ] || fail "The two jobs shared a native worker"
for coord_native in "$coord_worker_a" "$coord_worker_b"; do
  [ "$coord_native" != "$pilot_native" ] && [ "$coord_native" != "$reviewer_native" ] ||
    fail "A worker reused a private coordinator session"
done
wait_transcript "$owner" "$coord_worker_a" DOCKER_WORKER_A_DONE
wait_transcript "$owner" "$coord_worker_b" DOCKER_WORKER_B_DONE
check_once "$owner" "$coord_worker_a" 'Create synthetic export A.'
check_once "$owner" "$coord_worker_b" 'Create synthetic export B.'
model_counts | jq -e '.workers == ["A", "B"]' >/dev/null

coord_request=$(wait_for 'the reviewer can read the pending peer request' 8 0.25 pending_request)
request_id=$(printf '%s\n' "$coord_request" | jq -er .id)
request_revision=$(printf '%s\n' "$coord_request" | jq -er .revision)
drive "$owner" "$pilot_native" "DOCKER_TOOL_DISPATCH $reviewer_id" DOCKER_DISPATCH_COMPLETE 2
[ "$(settled_jobs)" = "$coord_jobs" ] || fail "Dispatch replay changed the exact shared jobs"
[ "$(worker_session "$coord_job_a")" = "$coord_worker_a" ] &&
  [ "$(worker_session "$coord_job_b")" = "$coord_worker_b" ] ||
  fail "Dispatch replay replaced a native worker"
replayed_request=$(wait_for 'the reviewer can read the same peer request after dispatch replay' 8 0.25 pending_request)
[ "$replayed_request" = "$coord_request" ] || fail "Dispatch replay duplicated the peer request"
check_once "$owner" "$coord_worker_a" 'Create synthetic export A.'
check_once "$owner" "$coord_worker_b" 'Create synthetic export B.'
printf '%s\n' 'Both approved workers overlapped. Dispatch replay preserved their jobs, native sessions, and peer request.'

coord_before_handoff=$(project "$owner" status)
coord_handoff_revision=$(printf '%s\n' "$coord_before_handoff" | jq -er .board_revision)
coord_review_head=$(docker exec "$owner" git -C /fixture/workspaces/export-a rev-parse HEAD)
coord_handoff_note="DOCKER_VERIFY_EXPORT_A $coord_review_head. Verify the original export A failure from your own worktree."
project "$owner" handoff export-b --to reviewer --note "$coord_handoff_note" --at "$coord_handoff_revision" >/dev/null
project "$reviewer" status >"$evidence_dir/coordination-handoff.json"
jq -e --argjson before "$coord_before_handoff" --arg a "$coord_job_a" --arg b "$coord_job_b" \
  --arg pilot "$pilot_id" --arg note "$coord_handoff_note" '
  . as $after |
  $after.board_revision == $before.board_revision + 1 and
  any($after.tasks[]; .id == "export-b" and .assignee == "reviewer" and .handoffs == [{from:"pilot",to:"reviewer",note:$note}]) and
  ([$after.tasks[] | select(.id == "export-a")] == [$before.tasks[] | select(.id == "export-a")]) and
  ([$after.reviews[] | select(.job == $a)] == [$before.reviews[] | select(.job == $a)]) and
  any($after.jobs[]; .id == $b and .owner == $pilot and .task == "export-b")
' "$evidence_dir/coordination-handoff.json" >/dev/null ||
  fail "The handoff did not change only export B’s task assignment"
[ "$(settled_jobs)" = "$coord_jobs" ] || fail "The task handoff changed the admitted jobs"
[ "$(worker_session "$coord_job_a")" = "$coord_worker_a" ] &&
  [ "$(worker_session "$coord_job_b")" = "$coord_worker_b" ] ||
  fail "The task handoff changed an original native worker"
if project "$reviewer" job "$coord_job_b" --local >"$evidence_dir/handoff-private-worker.log" 2>&1; then
  fail "The new task assignee could inspect the prior runner’s local worker"
fi
grep -Fq 'This project action is not available to this member' "$evidence_dir/handoff-private-worker.log" ||
  fail "The new assignee’s local job access was not rejected as unauthorized"
if transcript "$reviewer" "$coord_worker_b" >/dev/null 2>&1; then
  fail "The task handoff exposed the prior runner’s native transcript"
fi
printf '%s\n' 'The pilot handed export B to the reviewer. Both original workers stayed with their runner, and export A was unchanged.'

project "$reviewer" attention | jq -e 'any(.items[]; .kind == "peer_requests" and .count == 1)' >/dev/null
project "$observer" attention | jq -e 'all(.items[]; .kind != "peer_requests")' >/dev/null
if project "$observer" peer show "$request_id" >"$evidence_dir/private-peer.log" 2>&1; then
  fail "The observer read the reviewer’s peer request"
fi
grep -Fq 'No peer request with that ID is visible to this profile' "$evidence_dir/private-peer.log" ||
  fail "The private peer request was not rejected as unauthorized"

reviewer_watch="$evidence_dir/grok-coordinator-private-watch.jsonl"
reviewer_request=$(project "$reviewer" coordinator status | jq -er .request_id)
SWARM_FIXTURE_PROJECT_TIMEOUT=300 project "$reviewer" coordinator watch </dev/null \
  >"$reviewer_watch" 2>"$evidence_dir/grok-coordinator-private-watch.log" &
reviewer_watch_pid=$!
wait_for 'the reviewer’s exact private Grok coordinator' 120 0.25 private_watch_event "$reviewer_watch" '
  .type == "snapshot" and (.receipt | .provider == "grok" and .session_id == $native and .request_id == $request
    and (.session_key | type == "string" and length > 0))
' --arg native "$reviewer_native" --arg request "$reviewer_request"
reviewer_watch_receipt=$(jq -cs --arg native "$reviewer_native" --arg request "$reviewer_request" '
  first(.[] | select(.type == "snapshot") | .receipt | select(.session_id == $native and .request_id == $request
    and (.session_key | type == "string" and length > 0)) | {request_id, session_id, session_key})
' "$reviewer_watch")
private_watch_denied grok-witness-coordinator-watch 'start a private coordinator|not available|forbidden' \
  "$observer" coordinator watch
drive "$reviewer" "$reviewer_native" "DOCKER_TOOL_ANSWER $request_id $request_revision" DOCKER_REVIEWER_RESPONSE_COMPLETE 1 "$reviewer_watch"
peer_reply_settled
assert_private_coordination
printf '%s\n' 'The reviewer coordinator answered the peer request. The observer saw neither its contents nor the private sessions.'

reviewer_watch_checkpoint=$(wc -l <"$reviewer_watch" | awk '{print $1}')
docker exec --env HOME=/tmp/native-home --env USERPROFILE=/tmp/native-home \
  "$reviewer" /fixture/out/tokn-session daemon stop >/dev/null
wait_for 'the private coordinator watch reports its daemon disconnect' 120 0.25 \
  private_watch_event "$reviewer_watch" '.type == "disconnected"'
coord_restored=$(start_coordinator "$reviewer" DOCKER_REVIEWER_LOCAL_INITIAL DOCKER_REVIEWER_NATIVE_READY)
[ "$coord_restored" = "$reviewer_native" ] || fail "Daemon restart replaced the reviewer’s native session"
wait_for 'the same coordinator watch recovers the original daemon receipt' 120 0.25 \
  private_watch_recovered "$reviewer_watch" "$reviewer_watch_checkpoint" disconnected "$reviewer_watch_receipt"
if [[ ${workspace_coordinator_conversation:-0} == 1 ]]; then
  workspace_coordinator_conversation_reopen "$reviewer" export-a reviewer DOCKER_REVIEWER_LOCAL_INITIAL DOCKER_PILOT_LOCAL_INITIAL
fi
drive "$reviewer" "$reviewer_native" "DOCKER_TOOL_ANSWER $request_id $request_revision" DOCKER_REVIEWER_RESPONSE_COMPLETE 2 "$reviewer_watch"
kill "$reviewer_watch_pid" 2>/dev/null || true
wait "$reviewer_watch_pid" 2>/dev/null || true
jq -es --argjson exact "$reviewer_watch_receipt" '
  all(.[] | select(.type == "snapshot") | .receipt | select(.session_key != null);
    {request_id, session_id, session_key} == $exact)
' "$reviewer_watch" >/dev/null
peer_reply_settled
assert_private_coordination
printf '%s\n' 'The private Grok coordinator watch showed exact permissions and recovered the same native session across daemon restart. Reply replay preserved revision 2.'

artifact_id=$(printf '%s\n' SWARM_REVIEW_ARTIFACT_EXPECTED_BODY |
  project "$owner" artifact publish export-a --title 'Review fixture evidence' | jq -er '.id')
drive "$reviewer" "$reviewer_native" "DOCKER_READ_REVIEW_ARTIFACT $artifact_id" DOCKER_REVIEW_ARTIFACT_READ
decision_id=$(new_id)
project "$reviewer" artifact decide "$artifact_id" --at 1 --id "$decision_id" --outcome accepted \
  --reason SWARM_REVIEW_ARTIFACT_DECISION_REASON >"$evidence_dir/artifact-decision.json"
jq -e --arg id "$artifact_id" --arg decision "$decision_id" --arg reviewer "$reviewer_id" '
  .id == $id and .revision == 2 and .latest_decision.id == $decision and .latest_decision.actor == $reviewer
' "$evidence_dir/artifact-decision.json" >/dev/null
project "$observer" status | jq -e --arg id "$artifact_id" '
  any(.artifacts[]; .id == $id and .revision == 2) and
  (tostring | test("SWARM_REVIEW_ARTIFACT_EXPECTED_BODY|SWARM_REVIEW_ARTIFACT_DECISION_REASON") | not)
' >/dev/null
drive "$reviewer" "$reviewer_native" \
  "DOCKER_READ_REVIEW_ARTIFACT_DECISION $artifact_id $decision_id $reviewer_id" DOCKER_REVIEW_ARTIFACT_DECISION_READ
printf '%s\n' 'The reviewer read the selected task artifact and its exact attributed decision.'

source "$scenario_dir/peer-routing.sh"
run_peer_routing
if [[ ${SWARM_FIXTURE_FOLLOW_UP_RECEIPTS:-0} == 1 ]]; then
  source "$scenario_dir/follow-up-receipts.sh"
  run_coordinator_follow_up_receipt
fi
