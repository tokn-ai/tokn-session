# Exercise the same typed workspace calls used by the desktop review panel.

workspace_review_call() {
  local client=$1 actor=$2 port=$3
  shift 3
  docker exec -i "${provider_env[@]}" --env "SWARM_FIXTURE_FORGE_ACTOR=$actor" \
    "$client" /fixture/out/swarm-workspace-review --profile-dir /tmp/swarm-profile --port "$port" "$@"
}

workspace_feedback_call() {
  local client=$1 actor=$2 port=$3 command=$4 request=$5
  shift 5
  workspace_review_call "$client" "$actor" "$port" "$command" --job "$job" --request-id "$request" \
    --epoch "$epoch" --base-sha "$base" --head-sha "$old" "$@"
}

record_workspace_failing_review() {
  local prefix="$evidence_dir/workspace-review" requests
  requests=$(forge_json audit | jq -er .request_count)
  workspace_review_call "$reviewer" '' 7668 snapshot >"$prefix-failing.json"
  workspace_review_call "$observer" '' 7668 snapshot >"$prefix-witness.json"
  jq -es --arg member "$reviewer_id" --arg job "$job" --arg base "$base" --arg head "$old" \
    --argjson epoch "$epoch" --argjson failures "$ci_failures" '
      .[0] as $reviewer | .[1] as $witness |
      $reviewer.member_id == $member and $witness.member_id != $member and
      all(.[]; .project_id == $reviewer.project_id and
        any(.tasks[]; .id == "export-b") and any(.jobs[]; .id == $job and .task == "export-a") and
        ([.attention[] | select(.kind == "ci_failing" and .job == $job)] == [{
          kind:"ci_failing", task:"export-a", job:$job, blocker:null,
          review:{epoch:$epoch,base_sha:$base,head_sha:$head}
        }]) and any(.reviews[]; .job == $job and .epoch == $epoch and
          (.evidence | .base_sha == $base and .head_sha == $head and .ci == "failing" and
            .failure_diagnostics == $failures)))
    ' "$prefix-failing.json" "$prefix-witness.json" >/dev/null
  test "$(forge_json audit | jq -er .request_count)" = "$requests"
}

queue_workspace_feedback() {
  local prefix="$evidence_dir/workspace-review" gate="/tmp/swarm-workspace-feedback-$feedback"
  local project_id requests
  project_id=$(jq -er .project_id "$prefix-failing.json")
  docker exec "$owner" sh -eu -c 'umask 077; mkdir "$1"' sh "$gate"
  docker exec -d "$owner" /fixture/out/bun /fixture/out/project-dispatch-relay.ts \
    "$gate" "$project_id" "$reviewer_id" "$feedback" "$job" "$epoch" "$base" "$old"
  wait_for 'the isolated feedback response relay' 40 0.25 docker exec "$owner" test -f "$gate/ready"
  start_swarm_ssh_tunnel "$reviewer" feedback

  workspace_feedback_call "$reviewer" reviewer 7669 send "$feedback" --note "$note" --route-to-worker \
    >"$prefix-send.json"
  verify_feedback_receipt "$prefix-send.json" false pending
  docker exec "$owner" cat "$gate/audit.json" >"$prefix-send-audit.json"
  jq -e --arg id "$feedback" '
    . == {request_id:$id, requests:1, forwarded:1, state:"acknowledgement_lost"}
  ' "$prefix-send-audit.json" >/dev/null
  stop_swarm_ssh_tunnel "$reviewer" feedback
  docker exec "$owner" touch "$gate/stop"
  wait_for 'the isolated feedback response relay stops' 40 0.25 docker exec "$owner" test -f "$gate/stopped"

  requests=$(forge_json audit | jq -er .request_count)
  workspace_feedback_call "$reviewer" '' 7668 status "$feedback" >"$prefix-pending.json"
  workspace_feedback_call "$reviewer" '' 7668 send "$feedback" --note "$note" --route-to-worker \
    >"$prefix-replay.json"
  jq -es '.[0] == .[1] and .[1] == .[2]' "$prefix-send.json" "$prefix-pending.json" "$prefix-replay.json" >/dev/null
  test "$(forge_json audit | jq -er .request_count)" = "$requests"
  docker exec "$reviewer" test ! -e /tmp/swarm-forge-without-actor
  printf '%s\n' 'The desktop workspace recovered one queued feedback receipt after losing the acknowledgement.'
}

verify_workspace_revised_review() {
  local prefix="$evidence_dir/workspace-review" after fresh_id before requests native_counts
  after=$(jq -er .revision "$prefix-failing.json")
  before=$(feedback_receipt_project_view)
  requests=$(forge_json audit | jq -er .request_count)
  native_counts=$(model_counts | jq -cS .review)

  workspace_review_call "$reviewer" '' 7668 watch --after "$after" >"$prefix-passing.json"
  jq -es --arg job "$job" --arg base "$base" --arg head "$revised" --argjson epoch "$((epoch + 1))" '
    .[0] as $failed | .[1] |
    .project_id == $failed.project_id and .member_id == $failed.member_id and .revision > $failed.revision and
    ([.attention[] | select((.kind == "ci_failing" or .kind == "open_review") and .job == $job)] == [{
      kind:"open_review", task:"export-a", job:$job, blocker:null,
      review:{epoch:$epoch,base_sha:$base,head_sha:$head}
    }]) and any(.reviews[]; .job == $job and .epoch == $epoch and
      (.evidence | .base_sha == $base and .head_sha == $head and .ci == "passing" and .failure_diagnostics == null))
  ' "$prefix-failing.json" "$prefix-passing.json" >/dev/null

  workspace_feedback_call "$reviewer" '' 7668 status "$feedback" >"$prefix-delivered.json"
  verify_feedback_receipt "$prefix-delivered.json" true delivered
  workspace_feedback_call "$observer" '' 7668 status "$feedback" >"$prefix-witness-receipt.json"
  jq -e '. == null' "$prefix-witness-receipt.json" >/dev/null
  fresh_id=$(new_id)
  reject workspace-review-stale.log '^Error: "review_changed"$' \
    workspace_feedback_call "$reviewer" '' 7668 send "$fresh_id" --note "$note" --route-to-worker
  workspace_feedback_call "$reviewer" '' 7668 status "$fresh_id" >"$prefix-stale-receipt.json"
  jq -e '. == null' "$prefix-stale-receipt.json" >/dev/null
  test "$(forge_json audit | jq -er .request_count)" = "$requests"
  test "$(feedback_receipt_project_view)" = "$before"
  test "$(model_counts | jq -cS .review)" = "$native_counts"
  docker exec "$reviewer" test ! -e /tmp/swarm-forge-without-actor
  docker exec "$observer" test ! -e /tmp/swarm-forge-without-actor
  check_once "$owner" "$worker" "$note"
  printf '%s\n' 'The desktop workspace resumed on the new passing revision and rejected fresh feedback on the old pin.'
}
