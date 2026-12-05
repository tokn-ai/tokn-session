# Exercise the same pinned action and recovery methods used by the Viewer.

workspace_action_call() {
  local client=$1 actor=$2
  shift 2
  docker exec -i "${provider_env[@]}" --env "SWARM_FIXTURE_FORGE_ACTOR=$actor" "$client" timeout 45 \
    /fixture/out/swarm-workspace-review-actions --profile-dir "${SWARM_FIXTURE_ACTION_PROFILE:-/tmp/swarm-profile}" \
    --state-dir /tmp/swarm-service "$@"
}

workspace_action_run() {
  local action=$1 selected_epoch=$2 head=$3
  workspace_action_call "$reviewer" reviewer run --action "$action" --job "$job" \
    --epoch "$selected_epoch" --base-sha "$base" --head-sha "$head"
}

workspace_action_capture() {
  local prefix=$1 action=$2 receipt_pattern=$3 raw_result=0 account=reviewer
  if [[ $reported_review_decisions == 1 ]]; then account=SWARM_FORGE_PRIVATE_REVIEWER; fi
  workspace_action_run "$action" "$((epoch + 1))" "$revised" >"$prefix-run.jsonl" 2>"$prefix-run.log" || raw_result=$?
  jq -ecs --arg action "${action//-/_}" --arg job "$job" --arg base "$base" --arg head "$revised" \
    --arg account "$account" --argjson epoch "$((epoch + 1))" '
    .[0] | select(.job == $job and .action == $action and .pin == {epoch:$epoch,base_sha:$base,head_sha:$head} and
      .link == {repository:"fixture-owner/swarm-reviews",number:7,base_branch:"dev",head_branch:"export-a"} and
      .github_account == $account and (.request_id | test("^[0-9a-f-]{36}$")))
  ' "$prefix-run.jsonl" >"$prefix-request.json"
  if [[ $raw_result == 0 ]]; then
    jq -es --arg pattern "$receipt_pattern" '
      length == 2 and .[1].request_id == .[0].request_id and (.[1].status | test($pattern))
    ' "$prefix-run.jsonl" >/dev/null
  else
    test "$raw_result" -eq 1
    grep -Fxq 'Error: "review_action_unconfirmed"' "$prefix-run.log"
    jq -es 'length == 1' "$prefix-run.jsonl" >/dev/null
  fi
}

workspace_action_check_receipt() {
  local prefix=$1 file=$2 status=$3
  jq -es --arg status "$status" '
    .[0] as $request | .[1] |
    .job == $request.job and .request_id == $request.request_id and .pin == $request.pin and
    .action == $request.action and .link == $request.link and .status == $status and
    (has("github_account") or has("author_id") or has("body") or has("credential") | not)
  ' "$prefix-request.json" "$file" >/dev/null
}

workspace_action_no_writes() {
  local before=$1 after=$2
  jq -es 'map({writes, merge_attempts}) | .[0] == .[1]' "$before" "$after" >/dev/null
}

workspace_action_check_other_profiles() {
  local prefix=$1 before
  before=$(forge_json audit | jq -er .request_count)
  SWARM_FIXTURE_ACTION_PROFILE=$workspace_action_witness_profile \
    workspace_action_call "$reviewer" reviewer status <"$prefix-request.json" >"$prefix-other-member.json"
  jq -e '. == null' "$prefix-other-member.json" >/dev/null
  test "$(forge_json audit | jq -er .request_count)" = "$before"
  reject "${prefix##*/}-other-account.log" '^Error: "review_action_account_changed"$' \
    workspace_action_call "$reviewer" observer status <"$prefix-request.json"
}

verify_workspace_approval() {
  local prefix=$1 request review_id
  workspace_action_witness_profile=/tmp/swarm-workspace-review-witness
  invite viewer-review-witness "$reviewer" "$workspace_action_witness_profile"
  forge_json audit >"$prefix-before.json"
  reject workspace-approval-stale.log '^Error: "review_changed"$' workspace_action_run approve "$epoch" "$old"
  forge_json audit >"$prefix-stale-audit.json"
  workspace_action_no_writes "$prefix-before.json" "$prefix-stale-audit.json"

  workspace_action_capture "$prefix" approve '^(unknown|approved)$'
  request=$(jq -er .request_id "$prefix-request.json")
  printf '%s\n' "$request" >"$prefix-request.txt"
  forge_json audit >"$prefix-held.json"
  review_id=$(jq -er --arg request "$request" --arg head "$revised" '
    select(.lost_review_responses[-1] == $request and .held_reviews == [$request]) |
    .approval | select(.actor == "reviewer" and .user.id == 102 and .commit_id == $head and .state == "APPROVED" and
      (.body | endswith("<!-- tokn-swarm-review:" + $request + " -->"))) | .id
  ' "$prefix-held.json")
  printf '%s\n' "$review_id" >"$prefix-review-id.txt"
  workspace_action_call "$reviewer" reviewer status <"$prefix-request.json" >"$prefix-held-status.json"
  workspace_action_check_receipt "$prefix" "$prefix-held-status.json" unknown
  workspace_action_call "$reviewer" reviewer replay <"$prefix-request.json" >"$prefix-held-replay.json"
  workspace_action_check_receipt "$prefix" "$prefix-held-replay.json" unknown
  workspace_action_check_other_profiles "$prefix"

  release_review_action "$prefix"
  workspace_action_call "$reviewer" reviewer status <"$prefix-request.json" >"$prefix-workspace-status.json"
  workspace_action_check_receipt "$prefix" "$prefix-workspace-status.json" approved
  jq -e --argjson review_id "$review_id" '.review_id == $review_id' "$prefix-workspace-status.json" >/dev/null
  workspace_action_call "$reviewer" reviewer latest <"$prefix-request.json" >"$prefix-latest.json"
  workspace_action_call "$reviewer" reviewer replay <"$prefix-request.json" >"$prefix-replay.json"
  jq -es '.[0] == .[1] and .[1] == .[2]' \
    "$prefix-workspace-status.json" "$prefix-latest.json" "$prefix-replay.json" >/dev/null
  forge_json audit >"$prefix-recovered.json"
  workspace_action_no_writes "$prefix-held.json" "$prefix-recovered.json"

  # The CLI can read the same saved approval for the shared integration checks.
  as_reviewer review-action-status "$job" "$request" >"$prefix-status.json"
  verify_review_action_status "$prefix-status.json" "$request" "$revised" approve submitted "$review_id" false
  printf '%s\n' 'The Viewer approved the passing revision and recovered the original approval without another forge write.'
}

verify_workspace_squash() {
  local prefix="$evidence_dir/workspace-squash" admission request shared_before
  forge_json audit >"$prefix-before.json"
  reject workspace-squash-stale.log '^Error: "review_changed"$' workspace_action_run squash-merge "$epoch" "$old"
  forge_json audit >"$prefix-stale-audit.json"
  workspace_action_no_writes "$prefix-before.json" "$prefix-stale-audit.json"

  workspace_action_capture "$prefix" squash-merge '^(unknown|pending|merged)$'
  request=$(jq -er .request_id "$prefix-request.json")
  forge_json audit >"$prefix-interrupted.json"
  admission=$(jq -er --arg base "$base" --arg head "$revised" '
    .merge_admission as $admission |
    select(.merge_attempts == [{actor:"reviewer",uuid:$admission,base:$base,head:$head,status:202}] and
      .merge_polls[0] == {actor:"reviewer",uuid:$admission,status:503}) | $admission
  ' "$prefix-interrupted.json")
  merged=$(jq -er .merge.sha "$prefix-interrupted.json")
  verify_squash "$base" "$merged"
  shared_before=$(as_shared_observer job "$job" | jq -cS .review)
  merge_status_journal "$reviewer" >"$prefix-journal-before.txt"

  workspace_action_call "$reviewer" reviewer status <"$prefix-request.json" >"$prefix-status.json"
  workspace_action_check_receipt "$prefix" "$prefix-status.json" merged
  jq -e --arg merged "$merged" --arg base "$base" '
    .merge_commit == $merged and .merge_parent == $base and .shared_review_published == false
  ' "$prefix-status.json" >/dev/null
  workspace_action_call "$reviewer" reviewer latest <"$prefix-request.json" >"$prefix-latest.json"
  workspace_action_call "$reviewer" reviewer replay <"$prefix-request.json" >"$prefix-replay.json"
  jq -es '.[0] == .[1] and .[1] == .[2]' "$prefix-status.json" "$prefix-latest.json" "$prefix-replay.json" >/dev/null
  workspace_action_check_other_profiles "$prefix"
  merge_status_journal "$reviewer" >"$prefix-journal-after.txt"
  cmp "$prefix-journal-before.txt" "$prefix-journal-after.txt"
  test "$(as_shared_observer job "$job" | jq -cS .review)" = "$shared_before"
  as_shared_observer status >"$prefix-shared.json"
  if grep -Fq -e "$request" -e "$admission" "$prefix-shared.json"; then
    fail 'Shared project progress exposed a private merge request.'
  fi
  forge_json audit >"$prefix-recovered.json"
  workspace_action_no_writes "$prefix-interrupted.json" "$prefix-recovered.json"
  jq -e --arg admission "$admission" --arg base "$base" --arg head "$revised" --arg merge "$merged" '
    .merge == {sha:$merge,base:$base,head:$head,actor:"reviewer"} and
    (.merge_polls | all(.[]; .uuid == $admission and .actor == "reviewer") and
      (map(.status) | .[0] == 503 and length > 1 and all(.[1:][]; . == 200))) and
    (.git_commit_reads | length > 0 and all(.[]; .actor == "reviewer" and .sha == $merge and .status == 200)) and
    ([.writes[] | select(.method == "PUT" and .endpoint == "repos/fixture-owner/swarm-reviews/pulls/7/merge-async") | .actor] == ["reviewer"])
  ' "$prefix-recovered.json" >/dev/null
  jq '{reviewed_base: .pin.base_sha, reviewed_head: .pin.head_sha, merge_parent,
    merge_commit, shared_review_published, outcome: "squashed"}' "$prefix-status.json" >"$evidence_dir/merge.json"
  printf '%s\n' 'The Viewer recovered the original squash after the forge poll outage. The exact dev parent and one forge admission were verified.'
}
