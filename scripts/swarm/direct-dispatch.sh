# Sourced by test-swarm-docker.sh after loading the selected provider fixture.

direct_git() {
  docker exec "$owner" git -C "$checkout" -c user.name='Swarm Fixture' \
    -c user.email=swarm-fixture@example.invalid -c commit.gpgsign=false -c core.hooksPath=/dev/null "$@"
}

direct_observed_job() {
  project "$reviewer" job "$1" | jq -e --arg status "$2" '.observation.status == $status' >/dev/null
}

direct_turn_started() {
  local count
  count=$(provider_turn_count) || return 1
  [[ "$count" =~ ^[0-9]+$ ]] && (( count > $1 ))
}

direct_receipt_bound() {
  project "$owner" job "$1" --local | jq -e '
    .receipt.status == "idle" and .receipt.creation_input_state == "accepted" and
    ([.receipt.session_id, .receipt.session_key, .receipt.request_id] | all(type == "string" and length > 0))
  ' >/dev/null
}

direct_transcript_has() {
  provider_transcript "$1" | jq -es --arg marker "$2" '
    any(.[]; .type == "message" and .role == "assistant" and (.text // "" | contains($marker)))
  ' >/dev/null
}

direct_reject() {
  local name=$1 expected=$2
  shift 2
  if "$@" >"$evidence_dir/$name.log" 2>&1; then
    fail "Expected $name to be rejected."
  fi
  grep -Eiq -- "$expected" "$evidence_dir/$name.log"
}

direct_require_unlaunched() {
  project "$reviewer" status | jq -e '.jobs == []' >/dev/null
  test "$(provider_turn_count)" -eq 0
}

run_direct_dispatch() {
  local checkout=/tmp/swarm-provider-worker task=provider-dispatch branch=worker
  local repository=fixture-owner/swarm-providers
  local first=SWARM_PROVIDER_FIRST_PROMPT first_reply=SWARM_PROVIDER_PRIVATE_FIRST_REPLY
  local follow_up=SWARM_PROVIDER_PRIVATE_FOLLOW_UP follow_reply=SWARM_PROVIDER_PRIVATE_FOLLOW_UP_REPLY
  local cancel=SWARM_PROVIDER_CANCEL cancelled_reply=SWARM_PROVIDER_UNEXPECTED_CANCELLED_REPLY
  local baseline="$evidence_dir/direct-before.json" preview="$evidence_dir/direct-preview.json"
  local watch_log="$evidence_dir/direct-watch.jsonl" launch="$evidence_dir/direct-launch.json"
  local base new_base tree request revision fingerprint job_id watch_pid send_pid
  local receipt verified_receipt native session_key daemon_request turns history private_value shared_state
  local -a provider_private_values=("$checkout" "$first_reply" "$follow_up" "$follow_reply" "$cancel" "$cancelled_reply")
  local -a dispatch=(dispatch "$task" --source "$provider" --cwd "$checkout" --base dev)
  local -a confirmed

  docker exec "$owner" sh -eu -c '
    primary=/tmp/swarm-provider-repo
    git init -q -b dev "$primary"
    git -C "$primary" config core.hooksPath /dev/null
    git -C "$primary" -c user.name="Swarm Fixture" -c user.email=swarm-fixture@example.invalid \
      -c commit.gpgsign=false commit -q --allow-empty -m "Seed the direct dispatch fixture"
    git -C "$primary" remote add origin "https://github.com/$3.git"
    git -C "$primary" worktree add -q -b "$2" "$1" dev
  ' sh "$checkout" "$branch" "$repository"
  base=$(direct_git rev-parse HEAD)
  provider_setup "$checkout"
  test -z "$(direct_git status --porcelain)"

  docker exec "$owner" /fixture/out/tokn-swarm --workspace /tmp/swarm-board init --brief 'Isolated provider dispatch' >/dev/null
  project "$owner" init --owner pilot >/dev/null
  serve
  invite observer "$reviewer"
  project "$owner" add "$task" --assignee pilot --prompt "$first" >/dev/null
  project "$reviewer" status >"$baseline"
  direct_require_unlaunched
  direct_reject direct-non-assignee 'assigned to|not available|forbidden' \
    project "$reviewer" "${dispatch[@]}" --preview

  project "$owner" "${dispatch[@]}" --preview >"$preview"
  jq -e --arg task "$task" --arg provider "$provider" --arg checkout "$checkout" --arg base "$base" --arg branch "$branch" \
    --arg repository "$repository" '
    .task == $task and .assignee == "pilot" and .provider == $provider and .repository == $repository and
    (.request_id | test("^[a-f0-9-]{36}$")) and (.target_fingerprint | test("^[a-f0-9]{64}$")) and
    (.target | .worktree == $checkout and .base_ref == "refs/heads/dev" and .head == $base and
      .base_head == $base and .branch == $branch and .dirty == false)
  ' "$preview" >/dev/null
  project "$reviewer" status | jq -es 'length == 2 and .[0] == .[1]' "$baseline" - >/dev/null
  request=$(jq -er .request_id "$preview")
  revision=$(jq -er .board_revision "$preview")
  fingerprint=$(jq -er .target_fingerprint "$preview")
  confirmed=("${dispatch[@]}" --request-id "$request" --at "$revision" --expect-target "$fingerprint")

  tree=$(direct_git rev-parse 'HEAD^{tree}')
  new_base=$(direct_git commit-tree "$tree" -p "$base" -m 'Move only the previewed base')
  direct_git update-ref refs/heads/dev "$new_base" "$base"
  test "$(direct_git rev-parse HEAD)" = "$base"
  direct_reject direct-stale-base 'target|base|preview' project "$owner" "${confirmed[@]}"
  direct_require_unlaunched
  direct_git update-ref refs/heads/dev "$base" "$new_base"

  project "$owner" brief --text 'Change the board revision before confirmation' >/dev/null
  direct_reject direct-stale-board 'board|preview' project "$owner" "${confirmed[@]}"
  direct_require_unlaunched
  project "$owner" "${dispatch[@]}" --preview >"$evidence_dir/direct-confirmed-preview.json"
  request=$(jq -er .request_id "$evidence_dir/direct-confirmed-preview.json")
  revision=$(jq -er .board_revision "$evidence_dir/direct-confirmed-preview.json")
  fingerprint=$(jq -er .target_fingerprint "$evidence_dir/direct-confirmed-preview.json")
  confirmed=("${dispatch[@]}" --request-id "$request" --at "$revision" --expect-target "$fingerprint")

  revision=$(project "$reviewer" status | jq -er .revision)
  project "$reviewer" watch --after "$revision" </dev/null >"$watch_log" 2>"$evidence_dir/direct-watch.log" &
  watch_pid=$!
  project "$owner" "${confirmed[@]}" >"$launch"
  job_id=$(jq -er --arg request "$request" --arg base "$base" --arg provider "$provider" '
    select(.id == $request and .provider == $provider and .target.head == $base) | .id
  ' "$launch")
  wait_for 'the first native model turn' 150 0.25 direct_turn_started 0
  wait_for 'reviewer observes the running worker' 150 0.25 direct_observed_job "$job_id" running
  project "$reviewer" job "$job_id" >"$evidence_dir/direct-running.json"
  direct_reject direct-private-worker 'not available|not authorized|forbidden' \
    project "$reviewer" job "$job_id" --local

  provider_exercise_input "$job_id" initial
  wait_for 'the accepted first input and native session' 160 0.25 direct_receipt_bound "$job_id"
  wait_for 'reviewer observes the idle worker' 120 0.25 direct_observed_job "$job_id" idle
  receipt=$(project "$owner" job "$job_id" --local | jq -e '.receipt | {session_id, session_key, request_id}')
  native=$(jq -er .session_id <<<"$receipt")
  session_key=$(jq -er .session_key <<<"$receipt")
  daemon_request=$(jq -er .request_id <<<"$receipt")
  provider_private_values+=("$native" "$session_key" "$daemon_request" session_key daemon_request_id)
  wait_for 'the native first reply' 120 0.25 direct_transcript_has "$native" "$first_reply"
  turns=$(provider_turn_count)

  project "$owner" handoff "$task" --to observer --note 'Transfer the next assignment' >/dev/null
  direct_git commit -q --allow-empty -m 'Advance the admitted checkout'
  test "$(direct_git rev-parse HEAD)" != "$base"
  project "$owner" "${confirmed[@]}" >"$evidence_dir/direct-replay.json"
  jq -e --arg job "$job_id" --arg base "$base" '.id == $job and .target.head == $base' \
    "$evidence_dir/direct-replay.json" >/dev/null
  test "$(project "$owner" job "$job_id" --local | jq -e '.receipt | {session_id, session_key, request_id}')" = "$receipt"
  test "$(provider_turn_count)" -eq "$turns"
  direct_reject direct-handoff-private-worker 'not available|not authorized|forbidden' \
    project "$reviewer" job "$job_id" --local

  project "$owner" send "$job_id" --prompt "$follow_up" </dev/null >"$evidence_dir/direct-follow-up.json" &
  send_pid=$!
  wait_for 'the native follow-up turn' 120 0.25 direct_turn_started "$turns"
  provider_release "$turns"
  wait "$send_pid"
  jq -e '.status == "accepted" or .status == "pending"' "$evidence_dir/direct-follow-up.json" >/dev/null
  wait_for 'the original session receives its follow-up reply' 120 0.25 direct_transcript_has "$native" "$follow_reply"
  wait_for 'the follow-up settles' 120 0.25 direct_observed_job "$job_id" idle

  provider_exercise_input "$job_id" additional
  wait_for 'native input settles' 120 0.25 direct_observed_job "$job_id" idle
  turns=$(provider_turn_count)
  project "$owner" send "$job_id" --prompt "$cancel" </dev/null >"$evidence_dir/direct-cancel-turn.json" \
    2>"$evidence_dir/direct-cancel-turn.log" &
  send_pid=$!
  wait_for 'the active cancellable turn' 120 0.25 direct_turn_started "$turns"
  wait_for 'reviewer sees the cancellable turn running' 120 0.25 direct_observed_job "$job_id" running
  project "$owner" stop "$job_id" >"$evidence_dir/direct-stop.json"
  jq -e '.status == "accepted" or .status == "pending"' "$evidence_dir/direct-stop.json" >/dev/null
  wait "$send_pid" || true
  wait_for 'reviewer sees Stop settle' 120 0.25 direct_observed_job "$job_id" idle

  verified_receipt=$(project "$owner" job "$job_id" --local | jq -e '.receipt | {session_id, session_key, request_id}')
  test "$verified_receipt" = "$receipt"
  history=$(provider_transcript "$native")
  jq -es --arg first "$first" --arg follow "$follow_up" --arg cancel "$cancel" --arg unexpected "$cancelled_reply" '
    . as $history |
    all([$first, $follow, $cancel][]; . as $marker |
      [$history[] | select(.type == "message" and .role == "user" and (.text // "" | contains($marker)))] | length == 1) and
    all($history[]; tostring | contains($unexpected) | not)
  ' <<<"$history" >/dev/null

  project "$reviewer" status >"$evidence_dir/direct-final.json"
  project "$reviewer" job "$job_id" >"$evidence_dir/direct-shared-job.json"
  project "$reviewer" attention >"$evidence_dir/direct-attention.json"
  jq -e --arg job "$job_id" --arg task "$task" '
    [.jobs[] | select(.id == $job and .task == $task and .observation.status == "idle" and .observation.has_session)] | length == 1
  ' "$evidence_dir/direct-final.json" >/dev/null
  jq -e '.jobs | length == 1' "$evidence_dir/direct-final.json" >/dev/null
  direct_watch_has_progress() {
    jq -es --arg job "$job_id" '
      . as $events | length > 0 and
      all(range(1; length); . as $i | $events[$i].revision > $events[$i - 1].revision) and
      any(.[]; any(.jobs[]; .id == $job and .observation.status == "running")) and
      any(.[]; any(.jobs[]; .id == $job and .observation.needs_input == true))
    ' "$watch_log" >/dev/null
  }
  wait_for 'reviewer watch sees running and input-needed updates' 80 0.25 direct_watch_has_progress
  kill "$watch_pid" 2>/dev/null || true
  wait "$watch_pid" 2>/dev/null || true

  shared_state=$(docker exec "$owner" sh -ec 'cat /tmp/swarm-service/projects/*/state.json')
  for private_value in "${provider_private_values[@]}"; do
    if grep -Fq -- "$private_value" "$evidence_dir"/direct-{before,running,final,shared-job,attention}.json "$watch_log" \
      || [[ "$shared_state" == *"$private_value"* ]]; then
      fail "The reviewer or shared project state received private $provider worker data."
    fi
  done

  jq -n --arg provider "$provider" --arg job "$job_id" --arg head "$base" \
    --argjson watch_updates "$(jq -s length "$watch_log")" '
      {provider:$provider, job:$job, admitted_head:$head, watch_updates:$watch_updates,
        preview_inert:true, stale_confirmation_rejected:true, exact_replay:true, same_native_session:true,
        typed_input_needed:true, follow_up:true, stopped:true, private_fields_withheld:true}
    ' >"$evidence_dir/direct-proof.json"
  printf '%s\n' "Native $provider dispatch confirmed preview, running state, exact replay, owner input, follow-up, Stop and reviewer privacy."
}

run_direct_dispatch
