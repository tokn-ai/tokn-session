# Inspect exact merge state while preserving the forge, project and local attempts.

merge_status_journal() {
  docker exec "$1" sh -eu -c '
    root=/tmp/swarm-service/merge-attempts
    if [ ! -e "$root" ]; then
      printf "%s\n" absent
      exit 0
    fi
    cd "$root"
    find . -type d -print | sort
    find . -type f -exec stat -c "%n %i %s %y %z" {} + | sort
    find . -type f -exec sha256sum {} + | sort
  '
}

read_merge_status() {
  local label=$1 actor=$2 head=$3 prefix client remote_before pushes_before
  prefix="$evidence_dir/$label"
  if [[ $actor == reviewer ]]; then
    client=$reviewer
  else
    client=$owner
  fi
  remote_before=$(bare_git rev-parse refs/heads/dev "$feature_ref")
  pushes_before=$(receive_count)
  as_shared_observer status >"$prefix-project-before.json"
  merge_status_journal "$client" >"$prefix-journal-before.txt"
  forge_json audit >"$prefix-forge-before.json"
  "as_$actor" merge-status "$job" --expect-base "$base" --expect-head "$head" >"$prefix.json"
  forge_json audit >"$prefix-forge-after.json"
  merge_status_journal "$client" >"$prefix-journal-after.txt"
  as_shared_observer status >"$prefix-project-after.json"
  cmp "$prefix-journal-before.txt" "$prefix-journal-after.txt"
  test "$(bare_git rev-parse refs/heads/dev "$feature_ref")" = "$remote_before"
  test "$(receive_count)" -eq "$pushes_before"
  jq -e --arg job "$job" --arg base "$base" --arg head "$head" --slurpfile sample "$evidence_dir/passing-review.json" '
    .job == $job and .reviewed_base == $base and .reviewed_head == $head and .link == $sample[0].shared.link
  ' "$prefix.json" >/dev/null
  jq -es '
    def unchanged: {project_id,board_revision,reviews,peer_pending,job_ids:[.jobs[].id],
      activity:(.revision - ([.jobs[].revision] | add))};
    (.[0] | unchanged) == (.[1] | unchanged)
  ' "$prefix-project-before.json" "$prefix-project-after.json" >/dev/null
  jq -es --arg actor "$actor" '
    .[0] as $before | .[1] | .writes == $before.writes and .merge_attempts == $before.merge_attempts and
    .merge == $before.merge and any(.reads[($before.reads | length):][]; .actor == $actor and
      .endpoint == "repos/fixture-owner/swarm-reviews/pulls/7")
  ' "$prefix-forge-before.json" "$prefix-forge-after.json" >/dev/null
}

verify_open_merge_status() {
  read_merge_status merge-status-open reviewer "$revised"
  jq -e --arg base "$base" --arg head "$revised" '
    .local_attempt.state == "none" and .admission == null and
    .forge == {state:"open",base_sha:$base,head_sha:$head,draft:false}
  ' "$evidence_dir/merge-status-open.json" >/dev/null
  test "$(cat "$evidence_dir/merge-status-open-journal-after.txt")" = absent

  read_merge_status merge-status-changed reviewer "$old"
  jq -e --arg base "$base" --arg head "$revised" '
    .local_attempt.state == "none" and .admission == null and
    (.forge | .state == "revision_changed" and .base_sha == $base and .head_sha == $head and
      .merged == false and .merge_commit == null)
  ' "$evidence_dir/merge-status-changed.json" >/dev/null
}

verify_merge_status_commit_read() {
  local label=$1 actor=$2 prefix="$evidence_dir/$1"
  jq -es --arg actor "$actor" --arg merge "$merged" '
    .[0] as $before | .[1] |
    .git_commit_reads[($before.git_commit_reads | length):] == [{actor:$actor,sha:$merge,status:200}]
  ' "$prefix-forge-before.json" "$prefix-forge-after.json" >/dev/null
}

verify_squash_merge_status() {
  local label=$1 attempt=$2 actor=$3
  jq -e --arg merge "$merged" --arg base "$base" --arg attempt "$attempt" '
    .local_attempt.state == $attempt and
    (.forge | .state == "verified" and .merge_commit == $merge and .merge_parent == $base)
  ' "$evidence_dir/$label.json" >/dev/null
  verify_merge_status_commit_read "$label" "$actor"
}

verify_interrupted_merge_status() {
  local label=$1 attempt=$2 prefix="$evidence_dir/$1"
  read_merge_status "$label" reviewer "$revised"
  verify_squash_merge_status "$label" "$attempt" reviewer
  if [[ $attempt == pending ]]; then
    jq -e --arg merge "$merged" '.admission == {state:"reported_merged",merge_commit:$merge}' "$prefix.json" >/dev/null
    jq -es --arg uuid "$merge_request_id" '
      .[0] as $before | .[1] |
      .merge_polls[($before.merge_polls | length):] == [{actor:"reviewer",uuid:$uuid,status:200}]
    ' "$prefix-forge-before.json" "$prefix-forge-after.json" >/dev/null
  else
    jq -e --arg merge "$merged" '.local_attempt.merge_commit == $merge and .admission == null' "$prefix.json" >/dev/null
  fi
  printf '%s\n' 'The reviewer inspected the interrupted merge and verified its parent without advancing the saved attempt.'
}

verify_independent_merge_status() {
  read_merge_status merge-status-independent pilot "$revised"
  verify_squash_merge_status merge-status-independent none pilot
  jq -e '.admission == null' "$evidence_dir/merge-status-independent.json" >/dev/null
  test "$(cat "$evidence_dir/merge-status-independent-journal-after.txt")" = absent
  printf '%s\n' 'The pilot verified the reviewer’s exact squash without a local attempt or a forge write.'
}

verify_wrong_parent_merge_status() {
  read_merge_status merge-status-wrong-parent pilot "$revised"
  jq -e --arg merge "$merged" --arg parent "$moved_base" '
    .local_attempt.state == "none" and .admission == null and
    (.forge | .state == "wrong_parent" and .merge_commit == $merge and .parents == [$parent])
  ' "$evidence_dir/merge-status-wrong-parent.json" >/dev/null
  verify_merge_status_commit_read merge-status-wrong-parent pilot
  printf '%s\n' 'The pilot read the actual squash parent and confirmed it differed from the reviewed base.'
}
