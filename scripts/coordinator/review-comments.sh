# The review scenario provides the two forge profiles and exact task review epochs.

read_inline_review_comments() {
  local phase=$1 selected_epoch=$2 selected_head=$3 live_head=$4 source=$5
  local prefix="$evidence_dir/inline-comments-$phase"
  as_shared_observer status >"$prefix-project-before.json"
  forge_json audit >"$prefix-forge-before.json"
  as_reviewer review-history "$job" --epoch "$selected_epoch" --comments >"$prefix.json"
  forge_json audit >"$prefix-forge-after.json"
  as_shared_observer status >"$prefix-project-after.json"

  jq -e --arg base "$base" --arg head "$selected_head" --arg current "$live_head" \
    --arg source "$source" --argjson epoch "$selected_epoch" '
    .link.repository == "fixture-owner/swarm-reviews" and .link.number == 7 and
    (.revision | .epoch == $epoch and .evidence.base_sha == $base and .evidence.head_sha == $head) and
    (if $source == "pull_request" then .current_epoch == $epoch else .current_epoch > $epoch end) and
    (.discussion | .observed_base_sha == $base and .observed_head_sha == $current and .diff_source == $source)
  ' "$prefix.json" >/dev/null
  jq -es '
    def unchanged: {project_id, board_revision, reviews, jobs: [.jobs[].id],
      activity: (.revision - ([.jobs[].revision] | add))};
    (.[0] | unchanged) == (.[1] | unchanged)
  ' "$prefix-project-before.json" "$prefix-project-after.json" >/dev/null
  jq -es --arg base "$base" --arg head "$selected_head" --arg current "$live_head" --arg source "$source" '
    .[0] as $before | .[1] as $after |
    def new_reads($field): $after[$field][($before[$field] | length):];
    $after.writes == $before.writes and
    new_reads("inline_comment_reads") == [{actor:"reviewer",head_sha:$current,status:200}] and
    (new_reads("reads") | map(select(.endpoint | contains("/compare/")))) as $compares |
    (if $source == "pull_request" then
      $compares == [] and new_reads("pull_diff_reads") == [{actor:"reviewer",base_sha:$base,head_sha:$head}]
    else
      $compares == [{actor:"reviewer",endpoint:("repos/fixture-owner/swarm-reviews/compare/" + $base + "..." + $head)}] and
      new_reads("pull_diff_reads") == []
    end)
  ' "$prefix-forge-before.json" "$prefix-forge-after.json" >/dev/null
}

verify_initial_inline_review_comments() {
  read_inline_review_comments initial "$epoch" "$old" "$old" pull_request
  jq -es --arg old "$old" '
    .[0] as $expected | .[1] |
    .diff == $expected.snapshot.diff and
    (.discussion.comments | length == 2 and
      any(.[]; .id == 22301 and .anchor == "current" and .commit_id == $old and .original_commit_id == $old and
        .path == "fixture.txt" and .line == 1 and .original_line == 1 and .side == "RIGHT" and
        .body == "SWARM_INLINE_FORGE_ONLY_ORIGINAL") and
      any(.[]; .id == 22302 and .anchor == "unavailable" and .line == null and .original_line == null and
        .body == "SWARM_INLINE_FORGE_ONLY_FILE"))
  ' "$evidence_dir/failed-review.json" "$evidence_dir/inline-comments-initial.json" >/dev/null

  local prefix="$evidence_dir/inline-comments-denied"
  forge_json audit >"$prefix-forge-before.json"
  if as_observer review-history "$job" --epoch "$epoch" --comments >"$prefix.json" 2>"$prefix.log"; then
    fail 'A project member with a denied forge token opened the inline discussion.'
  fi
  test ! -s "$prefix.json"
  grep -Eiq 'comments|repository access' "$prefix.log"
  forge_json audit >"$prefix-forge-after.json"
  jq -es --arg old "$old" '
    .[0] as $before | .[1] |
    .writes == $before.writes and .inline_comment_reads[($before.inline_comment_reads | length):] ==
      [{actor:"observer",head_sha:$old,status:403}]
  ' "$prefix-forge-before.json" "$prefix-forge-after.json" >/dev/null
}

verify_advanced_inline_review_comments() {
  local current_epoch=$((epoch + 1))
  read_inline_review_comments historical "$epoch" "$old" "$revised" compare
  read_inline_review_comments revised "$current_epoch" "$revised" "$revised" pull_request
  jq -es --arg old "$old" --arg revised "$revised" '
    .[0] as $original | .[1] |
    .diff == $original.diff and
    (.discussion.comments | length == 3 and
      any(.[]; .id == 22301 and .anchor == "historical" and .commit_id == $revised and .line == null and
        .original_commit_id == $old and .original_line == 1 and .path == "fixture.txt" and .side == "RIGHT") and
      any(.[]; .id == 22302 and .anchor == "unavailable") and
      any(.[]; .id == 22303 and .anchor == "unavailable" and .commit_id == $revised))
  ' "$evidence_dir/inline-comments-initial.json" "$evidence_dir/inline-comments-historical.json" >/dev/null
  jq -e --arg revised "$revised" '
    (.diff | contains("+PASS")) and
    (.discussion.comments | length == 3 and
      any(.[]; .id == 22301 and .anchor == "unavailable") and
      any(.[]; .id == 22302 and .anchor == "unavailable") and
      any(.[]; .id == 22303 and .anchor == "current" and .commit_id == $revised and
        .line == 1 and .path == "fixture.txt" and .body == "SWARM_INLINE_FORGE_ONLY_REVISED"))
  ' "$evidence_dir/inline-comments-revised.json" >/dev/null

  local prefix="$evidence_dir/inline-comments-race" before
  forge_json inline-comments/race/arm POST >"$prefix-arm.json"
  if as_reviewer review-history "$job" --epoch "$current_epoch" --comments >"$prefix.json" 2>"$prefix.log"; then
    fail 'Swarm opened an inline discussion after the PR pair moved during the read.'
  fi
  test ! -s "$prefix.json"
  grep -Eiq 'changed|moved' "$prefix.log"
  forge_json audit >"$prefix-forge.json"
  jq -e '.inline_comment_race == "revision_changed"' "$prefix-forge.json" >/dev/null

  prefix="$evidence_dir/inline-comments-shared"
  before=$(forge_json audit | jq -er .request_count)
  as_shared_observer review-history "$job" >"$prefix-history.json"
  as_shared_observer task export-a >"$prefix-task.json"
  as_shared_observer timeline export-a >"$prefix-timeline.json"
  test "$(forge_json audit | jq -er .request_count)" = "$before"
  if grep -Fq 'SWARM_INLINE_FORGE_ONLY_' "$prefix-history.json" "$prefix-task.json" "$prefix-timeline.json"; then
    fail 'Shared project reads exposed private GitHub inline discussion.'
  fi
  no_native_input SWARM_INLINE_FORGE_ONLY_ "$owner" "$worker"
  printf '%s\n' 'The reviewer opened exact current and historical inline discussion. Changed revisions and unauthorized readers got no discussion.'
}

verify_revoked_inline_review_comments() {
  local prefix="$evidence_dir/inline-comments-revoked" before
  before=$(forge_json audit | jq -er .request_count)
  if SWARM_FIXTURE_FORGE_ACTOR=reviewer project "$observer" review-history "$job" --epoch "$epoch" --comments \
    >"$prefix.json" 2>"$prefix.log"; then
    fail 'A revoked project member opened inline discussion with an authorized forge token.'
  fi
  test ! -s "$prefix.json"
  test "$(forge_json audit | jq -er .request_count)" = "$before"
}
