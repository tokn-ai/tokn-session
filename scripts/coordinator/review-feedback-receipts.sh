# The review fixture supplies the original feedback author, job, and exact PR epochs.

as_feedback_author_without_forge() {
  SWARM_FIXTURE_FORGE_ACTOR= project "$reviewer" "$@"
}

verify_feedback_receipt() {
  local evidence=$1 historical=$2 delivery=$3
  jq -e --arg job "$job" --arg id "$feedback" --arg base "$base" --arg head "$old" \
    --argjson epoch "$epoch" --argjson historical "$historical" --argjson routed "$feedback_routed" --arg delivery "$delivery" '
      keys == ["base_sha", "delivery", "epoch", "head_sha", "historical", "id", "job", "route_to_worker"] and
      .job == $job and .id == $id and .base_sha == $base and .head_sha == $head and
      .epoch == $epoch and .historical == $historical and .route_to_worker == $routed and .delivery == $delivery
    ' "$evidence" >/dev/null
}

record_queued_feedback_receipt() {
  local evidence="$evidence_dir/feedback-receipt-pending.json" requests
  requests=$(forge_json audit | jq -er .request_count)
  as_feedback_author_without_forge feedback-status "$job" --request-id "$feedback" >"$evidence"
  verify_feedback_receipt "$evidence" false pending
  test "$(forge_json audit | jq -er .request_count)" = "$requests"
  docker exec "$reviewer" test ! -e /tmp/swarm-forge-without-actor
}

feedback_receipt_project_view() {
  as_shared_observer status | jq -cS '
    {project_id, board_revision, reviews, activity: (.revision - ([.jobs[].revision] | add))}
  '
}

verify_historical_feedback_receipt() {
  local prefix="$evidence_dir/feedback-receipt"
  local before requests native_counts fresh_id
  local mismatch='another note|different'
  local stale='epoch changed|head changed|review commit pair changed|shared review'
  local -a status=(feedback-status "$job" --request-id "$feedback")
  local -a retry=(feedback "$job" --request-id "$feedback")
  local -a original=(--expect-epoch "$epoch" --expect-base "$base" --expect-head "$old")
  local -a intent=(--note "$note") changed_note=(--note "$note changed") changed_route=(--note "$note")
  if [[ $feedback_routed == true ]]; then
    intent+=(--route-to-worker)
    changed_note+=(--route-to-worker)
  else
    changed_route+=(--route-to-worker)
  fi
  before=$(feedback_receipt_project_view)
  native_counts=$(model_counts | jq -cS .review)
  requests=$(forge_json audit | jq -er .request_count)

  as_feedback_author_without_forge "${status[@]}" >"$prefix-historical.json"
  verify_feedback_receipt "$prefix-historical.json" true delivered
  as_shared_observer "${status[@]}" >"$prefix-witness.json"
  jq -e '. == null' "$prefix-witness.json" >/dev/null
  fresh_id=$(new_id)
  as_feedback_author_without_forge feedback-status "$job" --request-id "$fresh_id" >"$prefix-missing.json"
  jq -e '. == null' "$prefix-missing.json" >/dev/null

  as_feedback_author_without_forge "${retry[@]}" "${original[@]}" "${intent[@]}" >"$prefix-replay.json"
  jq -es --arg id "$feedback" --arg action "$action" '
    (.[0].shared.feedback | map(select(.id == $id))) == [.[1]] and
    .[1].delivery == {status:"delivered", action_id:$action}
  ' "$evidence_dir/passing-review.json" "$prefix-replay.json" >/dev/null
  jq -es 'length == 2 and (map(del(.historical, .delivery)) | .[0] == .[1])' \
    "$prefix-pending.json" "$prefix-historical.json" >/dev/null

  reject feedback-receipt-wrong-note.log "$mismatch" as_feedback_author_without_forge \
    "${retry[@]}" "${original[@]}" "${changed_note[@]}"
  reject feedback-receipt-wrong-intent.log "$mismatch" as_feedback_author_without_forge \
    "${retry[@]}" "${original[@]}" "${changed_route[@]}"
  reject feedback-receipt-wrong-epoch.log "$mismatch" as_feedback_author_without_forge \
    "${retry[@]}" --expect-epoch "$((epoch + 1))" --expect-base "$base" --expect-head "$old" \
    "${intent[@]}"
  reject feedback-receipt-wrong-head.log "$mismatch" as_feedback_author_without_forge \
    "${retry[@]}" --expect-epoch "$epoch" --expect-base "$base" --expect-head "$revised" "${intent[@]}"
  reject feedback-receipt-wrong-base.log "$mismatch" as_feedback_author_without_forge \
    "${retry[@]}" --expect-epoch "$epoch" --expect-base "$revised" --expect-head "$old" "${intent[@]}"
  reject feedback-receipt-wrong-member.log "$mismatch" as_shared_observer \
    "${retry[@]}" "${original[@]}" "${intent[@]}"

  test "$(forge_json audit | jq -er .request_count)" = "$requests"
  docker exec "$reviewer" test ! -e /tmp/swarm-forge-without-actor
  docker exec "$observer" test ! -e /tmp/swarm-forge-without-actor

  reject feedback-receipt-fresh-stale-head.log "$stale" as_reviewer feedback "$job" --request-id "$fresh_id" \
    "${original[@]}" "${intent[@]}"
  reject feedback-receipt-fresh-stale-epoch.log "$stale" as_reviewer feedback "$job" --request-id "$fresh_id" \
    --expect-epoch "$epoch" --expect-base "$base" --expect-head "$revised" "${intent[@]}"
  as_feedback_author_without_forge feedback-status "$job" --request-id "$fresh_id" |
    jq -e '. == null' >/dev/null
  test "$(feedback_receipt_project_view)" = "$before"
  test "$(model_counts | jq -cS .review)" = "$native_counts"
  check_once "$owner" "$worker" "$note"
  printf '%s\n' 'The original reviewer recovered the delivered feedback on the previous PR revision without forge access or another worker turn.'
}
