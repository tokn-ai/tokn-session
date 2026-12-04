# Exercise the original worker's manual delivery without arming an automatic route.

as_feedback_runner_without_forge() {
  SWARM_FIXTURE_FORGE_ACTOR= project "$owner" "$@"
}

verify_manual_feedback_recovery() {
  local evidence=$1 delivery=$2
  jq -e --arg job "$job" --arg id "$feedback" --arg base "$base" --arg head "$old" \
    --argjson epoch "$epoch" --arg delivery "$delivery" '
      keys == ["base_sha", "delivery", "epoch", "head_sha", "id", "job", "route_to_worker"] and
      .job == $job and .id == $id and .epoch == $epoch and
      .base_sha == $base and .head_sha == $head and .route_to_worker == false and .delivery == $delivery
    ' "$evidence" >/dev/null
}

manual_feedback_delivered() {
  as_feedback_runner_without_forge recover-feedback "$job" "$feedback" --action-id "$action" >"$1" 2>"$2" &&
    verify_manual_feedback_recovery "$1" delivered
}

interrupt_manual_feedback_delivery() {
  local prefix="$evidence_dir/manual-feedback-recovery"
  local pidfile="/tmp/swarm-manual-feedback-$feedback.pid"
  local child identity requests revised_head
  local -a delivery=(deliver-feedback "$job" "$feedback")

  route_status stopped
  SWARM_FIXTURE_PROJECT_PID_FILE="$pidfile" SWARM_FIXTURE_PROJECT_TIMEOUT=90 as_pilot "${delivery[@]}" </dev/null \
    >"$prefix-lost.json" 2>"$prefix-lost.log" &
  child=$!
  wait_for 'the manually prompted Grok worker requests write permission' 140 0.25 pending_permission
  jq -e --arg session "$worker" '
    .receipt.provider == "grok" and .receipt.session_id == $session and
    .receipt.request_id == .run.managed.daemon_request_id
  ' "$evidence_dir/native-attention.json" >/dev/null
  action=$(sed -nE 's/^Swarm feedback delivery action ([a-f0-9-]{36})$/\1/p' "$prefix-lost.log")
  [[ $action =~ ^[a-f0-9]{8}(-[a-f0-9]{4}){3}-[a-f0-9]{12}$ ]]
  as_feedback_author_without_forge feedback-status "$job" --request-id "$feedback" >"$prefix-claimed.json"
  verify_feedback_receipt "$prefix-claimed.json" false claimed
  identity=$(fixture_reply_process "$owner" "$pidfile" capture '' "${delivery[@]}")
  test ! -s "$prefix-lost.json"
  fixture_reply_process "$owner" "$pidfile" kill "$identity" "${delivery[@]}" >"$prefix-process.txt"
  if wait "$child"; then
    fail 'The interrupted manual delivery unexpectedly returned success.'
  fi
  test ! -s "$prefix-lost.json"

  local -a recover=(recover-feedback "$job" "$feedback" --action-id "$action")
  requests=$(forge_json audit | jq -er .request_count)
  if as_feedback_runner_without_forge "${recover[@]}" >"$prefix-pending.json" 2>"$prefix-pending.log"; then
    fail 'The held native input was reported as a confirmed manual delivery.'
  fi
  verify_manual_feedback_recovery "$prefix-pending.json" claimed
  grep -Fq 'reconcile-feedback' "$prefix-pending.log"
  reject manual-feedback-duplicate-delivery.log 'Inspect the current delivery|recover-feedback' \
    as_feedback_runner_without_forge "${delivery[@]}"
  test "$(forge_json audit | jq -er .request_count)" = "$requests"

  allow_worker_step edit
  allow_worker_step commit
  wait_transcript "$owner" "$worker" "$reply"
  check_once "$owner" "$worker" "$note"
  revised_head=$(worker_git rev-parse HEAD)
  test "$revised_head" != "$old"
  test "$(worker_git rev-list --parents -n 1 "$revised_head")" = "$revised_head $old"
  test "$(worker_git show "$revised_head:fixture.txt")" = PASS
}

recover_historical_manual_feedback() {
  local prefix="$evidence_dir/manual-feedback-recovery"
  local requests counts client
  local -a recover=(recover-feedback "$job" "$feedback" --action-id "$action")
  requests=$(forge_json audit | jq -er .request_count)
  counts=$(model_counts | jq -cS .review)
  as_shared_observer job "$job" >"$prefix-advanced-review.json"
  jq -e --arg job "$job" --arg base "$base" --arg head "$revised" --argjson epoch "$epoch" '
    .id == $job and .review.epoch == ($epoch + 1) and
    (.review.evidence | .base_sha == $base and .head_sha == $head and .ci == "passing")
  ' "$prefix-advanced-review.json" >/dev/null
  test "$(bare_git rev-parse "$feature_ref")" = "$revised"
  as_feedback_author_without_forge feedback-status "$job" --request-id "$feedback" >"$prefix-historical-claim.json"
  verify_feedback_receipt "$prefix-historical-claim.json" true claimed

  if as_shared_observer "${recover[@]}" >"$prefix-witness.json" 2>"$prefix-witness.log"; then
    fail 'Another teammate recovered the original runner’s manual feedback delivery.'
  fi
  test ! -s "$prefix-witness.json"
  grep -Fq 'another local runner' "$prefix-witness.log"
  reject manual-feedback-wrong-action.log 'No private manual delivery matches this action' \
    as_feedback_runner_without_forge recover-feedback "$job" "$feedback" --action-id "$(new_id)"

  wait_for 'the original native receipt settles the manual delivery' 100 0.25 \
    manual_feedback_delivered "$prefix-delivered.json" "$prefix-delivered.log"
  as_feedback_runner_without_forge "${recover[@]}" >"$prefix-recovered-again.json"
  cmp "$prefix-delivered.json" "$prefix-recovered-again.json"
  queue_feedback as_feedback_author_without_forge "$feedback" "$note" --expect-epoch "$epoch" >"$prefix-board.json"
  jq -e --arg action "$action" '.delivery == {status:"delivered", action_id:$action}' "$prefix-board.json" >/dev/null
  as_feedback_author_without_forge feedback-status "$job" --request-id "$feedback" >"$prefix-author.json"
  verify_feedback_receipt "$prefix-author.json" true delivered
  as_shared_observer feedback-status "$job" --request-id "$feedback" | jq -e '. == null' >/dev/null
  as_shared_observer task export-a >"$prefix-witness-task.json"
  if grep -Fq -e "$action" -e "$worker" -e "$reply" -e "$note" -- "$prefix-witness-task.json"; then
    fail 'The shared task exposed private manual delivery data.'
  fi
  test "$(forge_json audit | jq -er .request_count)" = "$requests"
  for client in "$owner" "$reviewer" "$observer"; do
    docker exec "$client" test ! -e /tmp/swarm-forge-without-actor
  done
  test "$(model_counts | jq -cS .review)" = "$counts"
  check_once "$owner" "$worker" "$note"
  printf '%s\n' 'The original runner recovered the same manual delivery on the previous review epoch after the new head passed CI.'
}
