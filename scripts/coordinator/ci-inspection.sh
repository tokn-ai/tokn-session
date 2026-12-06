# Read private CI attempts selected from the shared exact review revision.

verify_ci_inspection_pin() {
  local output=$1 selected_epoch=$2 head=$3 position=$4 kind=$5
  jq -e --arg job "$job" --arg base "$base" --arg head "$head" --argjson epoch "$selected_epoch" \
    --arg position "$position" --arg kind "$kind" --slurpfile review "$evidence_dir/failed-review.json" '
    .job == $job and .link == $review[0].shared.link and .epoch == $epoch and .base_sha == $base and
    .head_sha == $head and .position == $position and .result.kind == $kind
  ' "$output" >/dev/null
}

verify_failed_ci_check_detail() {
  local output=$1 id=$2 suffix=$3
  jq -e --argjson id "$id" --arg suffix "$suffix" '
    .result | .attempt.kind == "check_run" and .attempt.id == $id and .attempt.name == "Export fixture check" and
    .attempt.status == "completed" and .attempt.conclusion == "failure" and
    .title == ("SWARM_CI_FORGE_ONLY_TITLE" + $suffix) and .summary == ("SWARM_CI_FORGE_ONLY_SUMMARY" + $suffix) and
    .text == ("SWARM_CI_FORGE_ONLY_LOG" + $suffix) and
    .url == ("https://forge.invalid/SWARM_CI_FORGE_ONLY_CHECK_URL" + $suffix) and .truncated == false
  ' "$output" >/dev/null
}

verify_ci_status_detail() {
  local output=$1 id=$2 state=$3 description=$4
  jq -e --argjson id "$id" --arg state "$state" --arg description "$description" '
    .result | .attempt.kind == "commit_status" and .attempt.id == $id and
    .attempt.name == "continuous-integration/export-fixture" and .attempt.status == $state and
    .description == $description and
    .url == "https://forge.invalid/SWARM_CI_FORGE_ONLY_STATUS_URL" and .truncated == false
  ' "$output" >/dev/null
}

record_ci_inspection_state() {
  local prefix=$1
  forge_json audit >"$prefix-forge.json"
  as_shared_observer status >"$prefix-project.json"
  bare_git show-ref --heads >"$prefix-refs.txt"
  receive_count >"$prefix-pushes.txt"
}

verify_ci_inspection_read_only() {
  local prefix=$1
  cmp "$prefix-before-refs.txt" "$prefix-after-refs.txt"
  cmp "$prefix-before-pushes.txt" "$prefix-after-pushes.txt"
  jq -es '
    def unchanged: {project_id,board_revision,reviews,peer_pending,job_ids:[.jobs[].id],
      activity:(.revision - ([.jobs[].revision] | add))};
    (.[0] | unchanged) == (.[1] | unchanged)
  ' "$prefix-before-project.json" "$prefix-after-project.json" >/dev/null
  jq -es '
    .[0] as $before | .[1] | .writes == $before.writes and .merge_attempts == $before.merge_attempts and
    (.ci_inspection_reads[($before.ci_inspection_reads | length):] | length > 0)
  ' "$prefix-before-forge.json" "$prefix-after-forge.json" >/dev/null
}

reject_ci_inspection() {
  local prefix=$1 expected=$2
  shift 2
  if "$@" >"$prefix.json" 2>"$prefix.log"; then
    fail 'An invalid CI inspection returned private evidence.'
  fi
  test ! -s "$prefix.json"
  grep -Eiq -- "$expected" "$prefix.log"
  if grep -Fq 'SWARM_CI_FORGE_ONLY_' "$prefix.log"; then
    fail 'An invalid CI inspection error exposed private provider output.'
  fi
}

verify_initial_ci_inspection() {
  local prefix="$evidence_dir/ci-inspection-initial" action arg before
  local -a command=()
  record_ci_inspection_state "$prefix-before"
  as_shared_observer attention >"$prefix-attention.json"
  as_shared_observer task export-a >"$prefix-task.json"
  jq -ces --arg job "$job" --arg base "$base" --arg head "$old" --argjson epoch "$epoch" '
    [.[] | (.attention // .).items | map(select(.kind == "ci_failing" and .job.job_id == $job) | .ci_action)] |
    select(all(.[]; length == 1)) | map(.[0]) | select(.[0] == .[1]) | .[0] |
    select(.args == ["project","ci","inspect",$job,"--epoch",($epoch | tostring),"--expect-base",$base,"--expect-head",$head])
  ' "$prefix-attention.json" "$prefix-task.json" >"$prefix-action.json"
  jq -er '.args[1:][]' "$prefix-action.json" >"$prefix-action.txt"
  while IFS= read -r arg; do command+=("$arg"); done <"$prefix-action.txt"
  action=$(jq -er '.args | join(" ")' "$prefix-action.json")
  SWARM_FIXTURE_PROJECT_TEXT=1 as_shared_observer attention >"$prefix-attention.txt"
  grep -Fq -- "tokn-coordinator $action" "$prefix-attention.txt"
  as_reviewer "${command[@]}" >"$prefix-list.json"
  verify_ci_inspection_pin "$prefix-list.json" "$epoch" "$old" current list
  jq -e --arg head "$old" '
    .result | .head_sha == $head and (.attempts | sort_by(.id) | map({kind,id,name})) == [
      {kind:"check_run",id:1,name:"Export fixture check"},
      {kind:"commit_status",id:3,name:"continuous-integration/export-fixture"},
      {kind:"check_run",id:4,name:"Export fixture check"},
      {kind:"commit_status",id:5,name:"continuous-integration/export-fixture"}]
  ' "$prefix-list.json" >/dev/null
  if grep -Fq 'SWARM_CI_FORGE_ONLY_' "$prefix-list.json"; then
    fail 'The attempt list exposed detail from an unselected check or commit status.'
  fi
  as_reviewer "${command[@]}" --check-run 1 >"$prefix-check-1.json"
  as_reviewer "${command[@]}" --check-run 4 >"$prefix-check-4.json"
  as_reviewer "${command[@]}" --status-id 3 >"$prefix-status-3.json"
  as_reviewer "${command[@]}" --status-id 5 >"$prefix-status-5.json"
  verify_ci_inspection_pin "$prefix-check-1.json" "$epoch" "$old" current detail
  verify_ci_inspection_pin "$prefix-check-4.json" "$epoch" "$old" current detail
  verify_ci_inspection_pin "$prefix-status-3.json" "$epoch" "$old" current detail
  verify_ci_inspection_pin "$prefix-status-5.json" "$epoch" "$old" current detail
  verify_failed_ci_check_detail "$prefix-check-1.json" 1 ''
  verify_failed_ci_check_detail "$prefix-check-4.json" 4 _SECOND
  verify_ci_status_detail "$prefix-status-3.json" 3 error SWARM_CI_FORGE_ONLY_STATUS_DESCRIPTION
  verify_ci_status_detail "$prefix-status-5.json" 5 success SWARM_CI_FORGE_ONLY_PREVIOUS_STATUS
  reject_ci_inspection "$prefix-forge-denied" 'github|access|unavailable|inspect' as_observer "${command[@]}" --status-id 3

  before=$(forge_json audit | jq -er .request_count)
  reject_ci_inspection "$prefix-wrong-pin" 'changed|revision' as_reviewer ci inspect "$job" \
    --epoch "$epoch" --expect-base "$old" --expect-head "$old" --check-run 1
  test "$(forge_json audit | jq -er .request_count)" = "$before"
  record_ci_inspection_state "$prefix-after"
  verify_ci_inspection_read_only "$prefix"
  jq -es --arg head "$old" '
    .[0] as $before | .[1].ci_inspection_reads[($before.ci_inspection_reads | length):] |
    any(.[]; .actor == "reviewer" and .status == 200 and (.endpoint | endswith("/" + $head + "/check-runs?per_page=100&filter=all"))) and
    any(.[]; .actor == "reviewer" and .status == 200 and (.endpoint | endswith("/check-runs/1"))) and
    any(.[]; .actor == "reviewer" and .status == 200 and (.endpoint | endswith("/check-runs/4"))) and
    any(.[]; .actor == "reviewer" and .status == 200 and (.endpoint | endswith("/" + $head + "/statuses?per_page=100"))) and
    any(.[]; .actor == "observer" and .status == 403 and (.endpoint | contains("/" + $head + "/")))
  ' "$prefix-before-forge.json" "$prefix-after-forge.json" >/dev/null
  printf '%s\n' 'The reviewer followed the exact attention action and opened two same-name checks and two same-context statuses by ID.'
}

verify_historical_ci_inspection() {
  local prefix="$evidence_dir/ci-inspection-historical" current_epoch before
  local -a old_review=(ci inspect "$job" --epoch "$epoch" --expect-base "$base" --expect-head "$old")
  current_epoch=$(jq -er .shared.epoch "$evidence_dir/passing-review.json")
  record_ci_inspection_state "$prefix-before"
  as_reviewer "${old_review[@]}" --check-run 1 >"$prefix-check.json"
  as_reviewer "${old_review[@]}" --status-id 3 >"$prefix-status.json"
  verify_ci_inspection_pin "$prefix-check.json" "$epoch" "$old" historical detail
  verify_ci_inspection_pin "$prefix-status.json" "$epoch" "$old" historical detail
  verify_failed_ci_check_detail "$prefix-check.json" 1 ''
  verify_ci_status_detail "$prefix-status.json" 3 error SWARM_CI_FORGE_ONLY_STATUS_DESCRIPTION
  reject_ci_inspection "$prefix-wrong-id" 'check|commit|head|unavailable' as_reviewer "${old_review[@]}" --check-run 2
  as_reviewer ci inspect "$job" --epoch "$current_epoch" --expect-base "$base" --expect-head "$revised" >"$prefix-current.json"
  verify_ci_inspection_pin "$prefix-current.json" "$current_epoch" "$revised" current list
  jq -e --arg head "$revised" '
    .result | .head_sha == $head and (.attempts | length == 1 and
      (.[0] | .kind == "check_run" and .id == 2 and .conclusion == "success"))
  ' "$prefix-current.json" >/dev/null
  record_ci_inspection_state "$prefix-after"
  verify_ci_inspection_read_only "$prefix"

  before=$(forge_json audit | jq -er .request_count)
  as_shared_observer attention >"$prefix-shared-attention.json"
  as_shared_observer task export-a >"$prefix-shared-task.json"
  as_shared_observer status >"$prefix-shared-project.json"
  as_shared_observer timeline export-a >"$prefix-shared-timeline.json"
  test "$(forge_json audit | jq -er .request_count)" = "$before"
  if grep -Fq 'SWARM_CI_FORGE_ONLY_' "$prefix"-shared-*.json; then
    fail 'Shared project reads exposed private CI evidence.'
  fi
  docker exec "$observer" test ! -e /tmp/swarm-forge-without-actor
  no_native_input SWARM_CI_FORGE_ONLY_ "$owner" "$worker"
  printf '%s\n' 'The historical failing check and status stayed readable after the next head passed. Shared views and the remote state stayed unchanged.'
}

ci_inspection_waiting() {
  local prefix=$1
  forge_json audit >"$prefix-forge-waiting.json" &&
    jq -e '.ci_inspection_hold == "waiting"' "$prefix-forge-waiting.json" >/dev/null
}

begin_ci_inspection_revocation() {
  local prefix="$evidence_dir/ci-inspection-revoked"
  forge_json ci-inspection/hold/arm POST >"$prefix-armed.json"
  SWARM_FIXTURE_FORGE_ACTOR=reviewer project "$observer" ci inspect "$job" --epoch "$epoch" \
    --expect-base "$base" --expect-head "$old" --check-run 1 </dev/null >"$prefix.json" 2>"$prefix.log" &
  ci_inspection_pid=$!
  wait_for 'the private CI read reached its selected check before revocation' 80 0.25 ci_inspection_waiting "$prefix"
  test ! -s "$prefix.json"
}

finish_ci_inspection_revocation() {
  local prefix="$evidence_dir/ci-inspection-revoked" exit_status=0
  forge_json ci-inspection/hold/release POST >"$prefix-released.json"
  wait "$ci_inspection_pid" || exit_status=$?
  test "$exit_status" -eq 1
  test ! -s "$prefix.json"
  grep -Eiq 'project credentials.*invalid|project action.*not available|unauthorized|forbidden|project access' "$prefix.log"
  if grep -Fq 'SWARM_CI_FORGE_ONLY_' "$prefix.log"; then
    fail 'An in-flight CI read exposed private evidence after membership revocation.'
  fi
  forge_json audit >"$prefix-forge-released.json"
  jq -es '
    .[0] as $before | .[1] | .ci_inspection_hold == "released" and .writes == $before.writes and
    ($before.ci_inspection_reads[-1] | .actor == "reviewer" and .status == 200 and (.endpoint | endswith("/check-runs/1")))
  ' "$prefix-forge-waiting.json" "$prefix-forge-released.json" >/dev/null
  printf '%s\n' 'The observer lost project access while the exact check response was held. The authorized forge response did not reach the observer.'
}
