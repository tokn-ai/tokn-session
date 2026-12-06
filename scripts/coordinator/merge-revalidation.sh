# Exercise fresh authorization and interrupted squash recovery against the local forge.

merge_revalidation_waiting() {
  local audit=$1
  forge_json audit >"$audit" && jq -e --arg base "$base" --arg head "$revised" '
    .merge_revalidation_hold == {state:"waiting",base_sha:$base,head_sha:$head}
  ' "$audit" >/dev/null
}

verify_revoked_merge_preflight() {
  local prefix="$evidence_dir/merge-revalidation-revoked" pid exit_status=0
  local profile=/tmp/swarm-merge-revalidation-profile
  local member=merge-revalidation
  local remote_before pushes_before
  remote_before=$(bare_git rev-parse refs/heads/dev "$feature_ref")
  pushes_before=$(receive_count)
  invite "$member" "$observer" "$profile"
  forge_json merge-revalidation/arm POST >"$prefix-armed.json"
  SWARM_FIXTURE_PROJECT_PROFILE=$profile SWARM_FIXTURE_PROJECT_TIMEOUT=40 SWARM_FIXTURE_FORGE_ACTOR=reviewer \
    project "$observer" "${selected_merge[@]}" </dev/null >"$prefix.json" 2>"$prefix.log" &
  pid=$!
  wait_for 'the authenticated squash preflight response at the selected commit pair' 80 0.25 \
    merge_revalidation_waiting "$prefix-forge-waiting.json"
  test ! -s "$prefix.json"
  as_pilot revoke "$member" >/dev/null
  forge_json merge-revalidation/release POST >"$prefix-released.json"
  wait "$pid" || exit_status=$?
  test "$exit_status" -eq 1
  test ! -s "$prefix.json"
  grep -Eiq 'project credentials.*invalid|project action.*not available|unauthorized|forbidden|project access' "$prefix.log"
  forge_json audit >"$prefix-forge-after.json"
  jq -es '
    .[0] as $before | .[1] | .merge_revalidation_hold.state == "released" and
    .writes == $before.writes and .merge_attempts == [] and .merge_polls == [] and .merge == null
  ' "$prefix-forge-waiting.json" "$prefix-forge-after.json" >/dev/null
  test "$(bare_git rev-parse refs/heads/dev "$feature_ref")" = "$remote_before"
  test "$(receive_count)" -eq "$pushes_before"
  docker exec "$observer" sh -eu -c '
    attempts=/tmp/swarm-service/merge-attempts
    if [ -d "$attempts" ]; then
      test -z "$(find "$attempts" -type f -name "*.json" -print -quit)"
    fi
  '
  printf '%s\n' 'The project revoked a member during squash preflight. Releasing the forge response caused no submission, saved attempt, or Git ref update.'
}

verify_merge_attempt_unchanged() {
  local before=$1 after=$2
  jq -es '
    .[0] as $before | .[1] | .writes == $before.writes and .merge_attempts == $before.merge_attempts and
    .merge_polls == $before.merge_polls and .merge == $before.merge and
    all(.reads[($before.reads | length):][]; (.endpoint | contains("/merge-async/")) | not)
  ' "$before" "$after" >/dev/null
}

exercise_pending_merge_revalidation() {
  local prefix="$evidence_dir/merge-revalidation-pending" remote_before pushes_before wrong_base wrong_head
  remote_before=$(bare_git rev-parse refs/heads/dev "$feature_ref")
  pushes_before=$(receive_count)
  expect_unverified_squash merge-revalidation-poll-failure
  forge_json audit >"$prefix-forge-before.json"
  merge_request_id=$(jq -er --arg base "$base" --arg head "$revised" '
    .merge_admission as $uuid | select(($uuid | test("^[a-f0-9-]{36}$")) and .merge == null and
      .merge_attempts == [{actor:"reviewer",uuid:$uuid,base:$base,head:$head,status:202}] and
      .merge_polls == [{actor:"reviewer",uuid:$uuid,status:503}]) | $uuid
  ' "$prefix-forge-before.json")
  grep -Fq -- "$merge_request_id" "$evidence_dir/merge-revalidation-poll-failure.log"
  merge_status_journal "$reviewer" >"$prefix-journal-before.txt"
  grep -Fq '.json' "$prefix-journal-before.txt"

  as_reviewer_with_other_forge merge-status "$job" --expect-base "$base" --expect-head "$revised" \
    >"$prefix-other-account.json"
  jq -e --arg base "$base" --arg head "$revised" '
    .reviewed_base == $base and .reviewed_head == $head and .local_attempt == {state:"pending"} and
    .admission == {state:"original_account_required"} and
    .forge == {state:"open",base_sha:$base,head_sha:$head,draft:false}
  ' "$prefix-other-account.json" >/dev/null
  reject merge-revalidation-pending-other-account.log 'Switch to the original GitHub account' \
    as_reviewer_with_other_forge "${selected_merge[@]}"

  wrong_base="$prefix-wrong-base.json"
  wrong_head="$prefix-wrong-head.json"
  as_reviewer merge-status "$job" --expect-base "$old" --expect-head "$revised" >"$wrong_base"
  as_reviewer merge-status "$job" --expect-base "$base" --expect-head "$old" >"$wrong_head"
  jq -es --arg base "$base" --arg head "$revised" --arg old "$old" '
    .[0].reviewed_base == $old and .[0].reviewed_head == $head and
    .[1].reviewed_base == $base and .[1].reviewed_head == $old and
    all(.[]; .local_attempt == {state:"other_revision",base_sha:$base,head_sha:$head} and
      (has("admission") | not) and
      .forge == {state:"revision_changed",base_sha:$base,head_sha:$head,merged:false})
  ' "$wrong_base" "$wrong_head" >/dev/null
  reject merge-revalidation-pending-wrong-pair.log 'existing merge attempt.*original base' \
    as_reviewer merge "$job" --expect-base "$old" --expect-head "$revised"
  reject merge-revalidation-pending-wrong-head.log 'existing merge attempt.*original base' \
    as_reviewer merge "$job" --expect-base "$base" --expect-head "$old"

  forge_json audit >"$prefix-forge-after.json"
  verify_merge_attempt_unchanged "$prefix-forge-before.json" "$prefix-forge-after.json"
  merge_status_journal "$reviewer" >"$prefix-journal-after.txt"
  cmp "$prefix-journal-before.txt" "$prefix-journal-after.txt"
  test "$(bare_git rev-parse refs/heads/dev "$feature_ref")" = "$remote_before"
  test "$(receive_count)" -eq "$pushes_before"
  printf '%s\n' 'An alternate GitHub account and two changed commit selections could inspect the open PR. None polled the private admission, changed its journal, or submitted another squash.'
}

verify_alternate_account_existing_merge() {
  local prefix="$evidence_dir/merge-revalidation-existing"
  forge_json audit >"$prefix-forge-before.json"
  merge_status_journal "$reviewer" >"$prefix-journal-before.txt"
  as_reviewer_with_other_forge "${selected_merge[@]}" >"$prefix.json"
  jq -e --arg base "$base" --arg head "$revised" --arg merge "$merged" '
    .outcome == "already_merged" and .reviewed_base == $base and .reviewed_head == $head and
    .merge_commit == $merge and .merge_parent == $base
  ' "$prefix.json" >/dev/null
  merge_status_journal "$reviewer" >"$prefix-journal-after.txt"
  cmp "$prefix-journal-before.txt" "$prefix-journal-after.txt"
  forge_json audit >"$prefix-forge-after.json"
  verify_merge_attempt_unchanged "$prefix-forge-before.json" "$prefix-forge-after.json"
  jq -es --arg merge "$merged" '
    .[0] as $before | .[1] | .git_commit_reads[($before.git_commit_reads | length):] ==
      [{actor:"observer",sha:$merge,status:200}]
  ' "$prefix-forge-before.json" "$prefix-forge-after.json" >/dev/null
  printf '%s\n' 'The alternate GitHub account independently verified the existing squash and left the originating attempt unchanged.'
}
