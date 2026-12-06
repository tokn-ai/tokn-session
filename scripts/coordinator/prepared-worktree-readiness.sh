# Exercise readiness using the existing revocation-check worker and its passive SSH reviewer.

verify_prepared_worktree_redaction() {
  local source=$1 checkout=$2 request=$3 fingerprint=$4
  shift 4
  if grep -Fq -e "$source" -e "$checkout" -e "$request" -e "$fingerprint" -- "$@"; then
    fail 'A shared prepared worktree exposed a private path, receipt ID, or target fingerprint.'
  fi
}

run_prepared_worktree_readiness() {
  local task=$1 source=/tmp/swarm-revocable-worker checkout=/tmp/swarm-revocable-prepared
  local prefix="$evidence_dir/prepared-worktree" repository=fixture-owner/swarm-reviews
  local base member board request fingerprint publication_revision dispatch_request field
  as_pilot add "$task" --assignee observer --prompt 'Summarize this isolated fixture.' >/dev/null
  docker exec "$observer" sh -eu -c '
    git init -q -b dev "$1"
    git -C "$1" -c user.name=Fixture -c user.email=fixture@example.invalid \
      -c commit.gpgsign=false -c core.hooksPath=/dev/null commit -qm fixture --allow-empty
    git -C "$1" remote add origin "ssh://git@github.com/$2.git"
  ' sh "$source" "$repository"
  base=$(docker exec "$observer" git -C "$source" rev-parse refs/heads/dev)
  wait_for 'the reviewer has the revocation task baseline' 20 0.25 as_reviewer status >"$prefix-before.json"
  member=$(jq -er '.members[] | select(.name == "observer") | .id' "$prefix-before.json")
  local -a prepare=(prepare-worktree "$task" --from "$source" --destination "$checkout" --base dev --branch "$task" --remote origin)
  as_observer "${prepare[@]}" --preview >"$prefix-preview-private.json"
  board=$(jq -er '.board_revision | numbers' "$prefix-preview-private.json")
  request=$(jq -er .request_id "$prefix-preview-private.json")
  fingerprint=$(jq -er .target_fingerprint "$prefix-preview-private.json")
  as_observer "${prepare[@]}" --request-id "$request" --at "$board" --expect-target "$fingerprint" >"$prefix-prepared-private.json"
  jq -e --arg task "$task" --arg checkout "$checkout" --arg request "$request" --arg base "$base" '
    .task == $task and .request_id == $request and .remote == "origin" and
    (.target | .worktree == $checkout and .branch == $task and .head == $base and
      .base_ref == "refs/heads/dev" and .base_head == $base and .dirty == false)
  ' "$prefix-prepared-private.json" >/dev/null
  test "$(docker exec "$observer" git -C "$checkout" rev-parse --path-format=absolute --git-common-dir)" = "$source/.git"

  local -a share=(share-prepared-worktree "$task" --request-id "$request")
  reject prepared-worktree-wrong-profile.log 'assigned to observer|no finalized worktree preparation.*profile' \
    as_reviewer "${share[@]}"
  docker exec "$observer" sh -eu -c 'test ! -e "$1"; : >"$1"' sh "$checkout/.fixture-dirty"
  reject prepared-worktree-dirty.log 'prepared worktree.*saved clean Git checkout|dirty' as_observer "${share[@]}"
  docker exec "$observer" rm -- "$checkout/.fixture-dirty"
  test -z "$(docker exec "$observer" git -C "$checkout" status --porcelain)"
  as_reviewer status >"$prefix-unpublished.json"
  jq -e --arg task "$task" '
    all(.jobs[]; .task != $task) and all((.prepared_worktrees // [])[]; .task != $task)
  ' "$prefix-unpublished.json" >/dev/null

  stop_swarm_ssh_tunnel "$reviewer" project
  if SWARM_FIXTURE_PROJECT_TIMEOUT=10 as_reviewer task "$task" >"$prefix-offline.json" 2>"$prefix-offline.log"; then
    fail 'The reviewer read the prepared worktree task with its project SSH forward down.'
  fi
  test ! -s "$prefix-offline.json"
  grep -Fq 'Could not confirm the local project request' "$prefix-offline.log"
  swarm_ssh_tunnel_ready "$reviewer" fixture 7670 7671

  as_observer "${share[@]}" >"$prefix-published.json"
  jq -e --slurpfile before "$prefix-unpublished.json" --arg task "$task" --arg member "$member" --arg request "$request" \
    --arg base "$base" --arg repo "$repository" '
    .task == $task and .owner == $member and .linked_job == null and .revision > $before[0].revision and
    .publication_id != $request and (.publication_id | test("^[a-f0-9]{8}(-[a-f0-9]{4}){3}-[a-f0-9]{12}$")) and
    (.verified_at | type == "number" and . > 0) and
    .target == {repository:$repo,branch:$task,head:$base,base_ref:"refs/heads/dev",base_head:$base,dirty:false}
  ' "$prefix-published.json" >/dev/null
  publication_revision=$(jq -er '.revision | numbers' "$prefix-published.json")
  stop_project
  serve
  as_observer "${share[@]}" >"$prefix-replayed.json"
  cmp "$prefix-published.json" "$prefix-replayed.json"
  start_swarm_ssh_tunnel "$reviewer" project

  wait_for 'the reviewer reads the retained project readiness on reconnect' 20 0.25 as_reviewer status >"$prefix-shared.json"
  jq -e --slurpfile published "$prefix-published.json" --arg task "$task" --argjson board "$board" '
    .board_revision == $board and .revision >= $published[0].revision and
    ([.prepared_worktrees[] | select(.task == $task)] == $published) and all(.jobs[]; .task != $task)
  ' "$prefix-shared.json" >/dev/null
  wait_for 'the reviewer reads the retained prepared checkout on reconnect' 20 0.25 as_reviewer task "$task" >"$prefix-task.json"
  jq -e --slurpfile published "$prefix-published.json" --arg task "$task" --arg member "$reviewer_id" --argjson board "$board" '
    .task.id == $task and .member_id == $member and .board_revision == $board and .jobs == [] and
    .prepared_worktrees == $published and .revision >= $published[0].revision
  ' "$prefix-task.json" >/dev/null
  SWARM_FIXTURE_PROJECT_TEXT=1 as_reviewer task "$task" >"$prefix-task.txt"
  for field in 'Prepared worktree' 'owner observer' "revision $publication_revision" "$repository" \
    "Branch      $task" 'refs/heads/dev' "$base"; do
    grep -Fq -- "$field" "$prefix-task.txt"
  done
  verify_prepared_worktree_redaction "$source" "$checkout" "$request" "$fingerprint" \
    "$prefix-published.json" "$prefix-replayed.json" "$prefix-shared.json" "$prefix-task.json" "$prefix-task.txt" \
    "$prefix-wrong-profile.log"

  local -a dispatch=(dispatch "$task" --source grok --cwd "$checkout" --base dev --remote origin --prepared "$request")
  reject prepared-worktree-unconfirmed-dispatch.log 'confirm it with --expect-target' as_observer "${dispatch[@]}"
  as_reviewer task "$task" >"$prefix-unconfirmed-task.json"
  jq -e --slurpfile published "$prefix-published.json" '
    .jobs == [] and .prepared_worktrees == $published
  ' "$prefix-unconfirmed-task.json" >/dev/null
  as_observer "${dispatch[@]}" --preview >"$prefix-dispatch-preview-private.json"
  jq -e --arg task "$task" --arg checkout "$checkout" --arg base "$base" --argjson revision "$publication_revision" '
    .task == $task and .provider == "grok" and .preparation_revision == $revision and
    (.target | .worktree == $checkout and .head == $base and .base_head == $base and .dirty == false)
  ' "$prefix-dispatch-preview-private.json" >/dev/null
  dispatch_request=$(jq -er .request_id "$prefix-dispatch-preview-private.json")
  jq -e --arg job "$dispatch_request" '.publication_id != $job' "$prefix-published.json" >/dev/null
  board=$(jq -er '.board_revision | numbers' "$prefix-dispatch-preview-private.json")
  fingerprint=$(jq -er .target_fingerprint "$prefix-dispatch-preview-private.json")
  dispatch+=(--request-id "$dispatch_request" --at "$board" --expect-target "$fingerprint")
  if [[ $observer_outage == 1 ]]; then
    source "$scenario_dir/first-worker-report.sh"
    exercise_first_worker_report "$task" "$dispatch_request" "$member" "$prefix-dispatched.json" "${dispatch[@]}"
  else
    as_observer "${dispatch[@]}" >"$prefix-dispatched.json"
  fi
  jq -e --slurpfile published "$prefix-published.json" --arg job "$dispatch_request" '
    .id == $job and .task == $published[0].task and .owner == $published[0].owner and .provider == "grok" and
    .preparation_revision == $published[0].revision and .target == $published[0].target
  ' "$prefix-dispatched.json" >/dev/null
}

verify_linked_prepared_worktree() {
  local task=$1 job_id=$2 prefix="$evidence_dir/prepared-worktree"
  local request source checkout fingerprint daemon_id native key
  request=$(jq -er .request_id "$prefix-prepared-private.json")
  source=$(jq -er .target.source "$prefix-preview-private.json")
  checkout=$(jq -er .target.worktree "$prefix-prepared-private.json")
  fingerprint=$(jq -er .target_fingerprint "$prefix-preview-private.json")
  daemon_id=$(jq -er .receipt.request_id "$evidence_dir/revocable-job.json")
  native=$(jq -er .receipt.session_id "$evidence_dir/revocable-job.json")
  key=$(jq -er .receipt.session_key "$evidence_dir/revocable-job.json")
  jq -e --arg job "$job_id" --arg checkout "$checkout" --arg daemon "$daemon_id" '
    .run.managed.request_id == $job and .run.managed.daemon_request_id == $daemon and
    .run.managed.target.worktree == $checkout and .worktree.worktree == $checkout
  ' "$evidence_dir/revocable-job.json" >/dev/null
  wait_for 'the reviewer reads the linked worker and readiness' 20 0.25 as_reviewer task "$task" >"$prefix-linked-task.json"
  jq -e --slurpfile published "$prefix-published.json" --arg job "$job_id" '
    $published[0] as $ready |
    .prepared_worktrees == [($ready + {linked_job:$job})] and
    (.jobs | length == 1 and (.[0] | .id == $job and .owner == $ready.owner and
      .preparation_revision == $ready.revision and .target == $ready.target))
  ' "$prefix-linked-task.json" >/dev/null
  wait_for 'the reviewer reads the linked worker detail' 20 0.25 as_reviewer job "$job_id" >"$prefix-linked-job.json"
  jq -e --slurpfile published "$prefix-published.json" --arg job "$job_id" '
    $published[0] as $ready |
    .id == $job and .task == $ready.task and .owner == $ready.owner and
    .preparation_revision == $ready.revision and .target == $ready.target
  ' "$prefix-linked-job.json" >/dev/null
  verify_prepared_worktree_redaction "$source" "$checkout" "$request" "$fingerprint" \
    "$prefix-linked-task.json" "$prefix-linked-job.json"
  if grep -Fq -e "$daemon_id" -e "$native" -e "$key" -- \
    "$prefix-published.json" "$prefix-linked-task.json" "$prefix-linked-job.json"; then
    fail 'The prepared worktree link exposed the worker’s private daemon receipt.'
  fi
  printf '%s\n' 'The SSH reviewer recovered the same prepared worktree publication and traced the exact job launched from it.'
}

verify_revoked_prepared_worktree() {
  local task=$1 job_id=$2 prefix="$evidence_dir/prepared-worktree"
  wait_for 'the reviewer reads the revoked member’s task' 20 0.25 as_reviewer task "$task" >"$prefix-revoked-task.json"
  jq -e --slurpfile published "$prefix-published.json" --arg job "$job_id" '
    (.prepared_worktrees // []) == [] and
    any(.jobs[]; .id == $job and .owner == $published[0].owner and .preparation_revision == $published[0].revision)
  ' "$prefix-revoked-task.json" >/dev/null
}
