# Sourced by the opt-in Grok review scenario after the private receipt helpers.

verify_report_unconfirmed() {
  local request
  request=$(cat "$historical_review-request.txt")
  reject review-decision-unconfirmed.log 'no confirmed match for the original review request' \
    as_reviewer share-review-decision "$job" --request-id "$request"
  as_shared_observer review-history "$job" | jq -e '(.reported_decisions // []) == []' >/dev/null
}

verify_report() {
  local report=$1 request=$2 decision=$3 head=$4 selected_epoch=$5
  jq -e --arg request "$request" --arg job "$job" --arg reporter "$reviewer_id" \
    --arg decision "$decision" --arg base "$base" --arg head "$head" --argjson epoch "$selected_epoch" '
    (.id | test("^[a-f0-9-]{36}$") and . != $request) and
    . == {id, job:$job, reported_by:$reporter, reported_by_name:"reviewer",
      epoch:$epoch, base_sha:$base, head_sha:$head, decision:$decision}
  ' "$report" >/dev/null
}

share_historical_review_decision() {
  local request writes report="$evidence_dir/review-decision-historical.json"
  request=$(cat "$historical_review-request.txt")
  as_shared_observer review-history "$job" | jq -e '(.reported_decisions // []) == []' >/dev/null
  writes=$(forge_json audit | jq -cS .writes)
  as_reviewer share-review-decision "$job" --request-id "$request" >"$report"
  verify_report "$report" "$request" changes_requested "$old" "$epoch"
  as_shared_observer review-history "$job" | jq -e --slurpfile old_report "$report" \
    '.reported_decisions == $old_report' >/dev/null
  as_shared_observer review-history "$job" --epoch "$epoch" | jq -e --slurpfile old_report "$report" \
    '.revision.epoch == $old_report[0].epoch and .reported_decisions == $old_report' >/dev/null
  as_shared_observer task export-a | jq -e --arg job "$job" --argjson epoch "$epoch" '
    .reviews[] | select(.job == $job) | .epoch == ($epoch + 1) and (.reported_decisions // []) == []
  ' >/dev/null
  test "$(forge_json audit | jq -cS .writes)" = "$writes"
}

record_review_decision_views() {
  local phase=$1 prefix expected before
  prefix="$evidence_dir/review-decision-$phase"
  expected=$(jq -sc 'sort_by(.epoch)' "$evidence_dir/review-decision-historical.json" \
    "$evidence_dir/review-decision-current.json")
  before=$(forge_json audit | jq -er .request_count)
  as_shared_observer task export-a >"$prefix-task.json"
  as_shared_observer review-history "$job" >"$prefix-history.json"
  as_shared_observer timeline export-a --after "$timeline_latest" >"$prefix-timeline.json"
  test "$(forge_json audit | jq -er .request_count)" -eq "$before"
  docker exec "$observer" test ! -e /tmp/swarm-forge-without-actor
  jq -es --arg job "$job" --argjson expected "$expected" '
    .[0] as $task | .[1] as $history | .[2] as $timeline |
    ($task.reviews[] | select(.job == $job)) as $review |
    ($expected | map(.id) | unique | length) == 2 and
    $review.reported_decisions == [$expected[1]] and
    ($history.reported_decisions | sort_by(.epoch)) == $expected and
    $review.epoch == $history.current_epoch and $history.current_epoch == $expected[1].epoch and
    all($expected[]; . as $report | any($history.revisions[]; .epoch == $report.epoch and
      .evidence.base_sha == $report.base_sha and .evidence.head_sha == $report.head_sha)) and
    ($timeline.events | map(select(.kind == "review_decision_reported" and .report.job == $job) | .report)
      | sort_by(.epoch)) == $expected
  ' "$prefix-task.json" "$prefix-history.json" "$prefix-timeline.json" >/dev/null
  if grep -Fq -e "$historical_review_note" -e "$approval_review_note" -e SWARM_FORGE_PRIVATE_REVIEWER \
    -e '#pullrequestreview-' -f "$historical_review-request.txt" -f "$approval_review-request.txt" \
    "$prefix-task.json" "$prefix-history.json" "$prefix-timeline.json"; then
    fail 'A private GitHub review detail appeared beside a shared decision.'
  fi
}

share_current_review_decision() {
  local request historical_request report="$evidence_dir/review-decision-current.json"
  local historical_report="$evidence_dir/review-decision-historical.json"
  local prefix="$evidence_dir/review-decision" results_before="$evidence_dir/review-decision-audit-before.json"
  request=$(cat "$approval_review-request.txt")
  historical_request=$(cat "$historical_review-request.txt")
  forge_json audit >"$results_before"
  reject review-decision-wrong-account.log 'original GitHub account' \
    as_reviewer_with_other_forge share-review-decision "$job" --request-id "$request"
  reject review-decision-wrong-member.log 'No private review request matches this ID and job' \
    as_other_member_with_reviewer_forge share-review-decision "$job" --request-id "$request"
  as_shared_observer review-history "$job" | jq -e --slurpfile old_report "$historical_report" \
    '.reported_decisions == $old_report' >/dev/null
  as_reviewer share-review-decision "$job" --request-id "$request" >"$report"
  verify_report "$report" "$request" approved "$revised" "$((epoch + 1))"
  record_review_decision_views published
  jq -es --arg job "$job" '
    .[0].shared.evidence == (.[1].reviews[] | select(.job == $job).evidence)
  ' "$evidence_dir/passing-review.json" "$prefix-published-task.json" >/dev/null

  stop_project
  serve
  record_review_decision_views restarted
  as_reviewer share-review-decision "$job" --request-id "$historical_request" >"$prefix-historical-replay.json"
  as_reviewer share-review-decision "$job" --request-id "$request" >"$prefix-current-replay.json"
  jq -es '.[0] == .[1]' "$historical_report" "$prefix-historical-replay.json" >/dev/null
  jq -es '.[0] == .[1]' "$report" "$prefix-current-replay.json" >/dev/null
  record_review_decision_views replayed
  jq -es --arg job "$job" '
    def unchanged: {board_revision, review: (.reviews[] | select(.job == $job))};
    (.[0] | unchanged) as $initial | all(.[]; unchanged == $initial)
  ' "$prefix-published-task.json" "$prefix-restarted-task.json" "$prefix-replayed-task.json" >/dev/null
  forge_json audit >"$prefix-audit-after.json"
  jq -es '.[0].writes == .[1].writes' "$results_before" "$prefix-audit-after.json" >/dev/null
  printf '%s\n' 'The witness read both member-reported decisions on their exact commits. Replaying after restart added no decisions or GitHub writes.'
}

verify_reported_approval_with_blocked_ci() {
  local report="$evidence_dir/review-decision-current.json"
  as_shared_observer task export-a >"$evidence_dir/review-decision-blocked-ci-task.json"
  jq -e --arg job "$job" --slurpfile approval "$report" '
    .reviews[] | select(.job == $job) | .evidence.ci == "failing" and .evidence.open and
      .reported_decisions == $approval
  ' "$evidence_dir/review-decision-blocked-ci-task.json" >/dev/null
}
