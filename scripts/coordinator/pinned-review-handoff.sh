# Exercise participant-only review pins over the existing Grok SSH scenario.

pinned_peer_project() {
  local client=$1
  shift
  SWARM_FIXTURE_FORGE_ACTOR= project "$client" peer "$@"
}

request_pinned_review() {
  local id=$1 selected_epoch=$2 head=$3 note=$4
  pinned_peer_project "$owner" request-review "$job" --to reviewer --epoch "$selected_epoch" \
    --expect-base "$base" --expect-head "$head" --note "$note" --request-id "$id"
}

verify_pinned_review_request() {
  local request_file=$1 id=$2 selected_epoch=$3 head=$4 note=$5 sampled_review=$6
  jq -e --arg id "$id" --arg sender "$pilot_id" --arg recipient "$reviewer_id" --arg job "$job" \
    --argjson epoch "$selected_epoch" --arg base "$base" --arg head "$head" --arg note "$note" \
    --slurpfile sampled "$sampled_review" '
    {id,sender,recipient,task,kind,note,revision,state,pinned_review} == {
      id:$id,sender:$sender,recipient:$recipient,task:"export-a",kind:"review",note:$note,
      revision:1,state:{status:"pending"},
      pinned_review:{job:$job,epoch:$epoch,base_sha:$base,head_sha:$head,link:$sampled[0].shared.link}
    }
  ' "$request_file" >/dev/null
}

verify_review_handoff_inbox() {
  local request_file=$1 state=$2 prefix=$3 id inbox
  id=$(jq -er .id "$request_file")
  pinned_peer_project "$owner" inbox >"$prefix-owner.json"
  pinned_peer_project "$reviewer" inbox >"$prefix-reviewer.json"
  for inbox in "$prefix-owner.json" "$prefix-reviewer.json"; do
    jq -e --arg id "$id" --arg state "$state" --slurpfile exact "$request_file" '
      [.requests[] | select(.id == $id or .note == $exact[0].note)] == $exact and .review_states[$id] == $state
    ' "$inbox" >/dev/null
  done
}

reject_review_handoff_witness() {
  local request_file=$1 prefix=$2 id note
  id=$(jq -er .id "$request_file")
  note=$(jq -er .note "$request_file")
  reject "${prefix##*/}-witness-review.log" 'no peer request|not available|not visible|forbidden' as_observer peer review "$id"
  pinned_peer_project "$observer" inbox >"$prefix-witness-inbox.json"
  as_shared_observer task export-a >"$prefix-witness-task.json"
  jq -es --arg id "$id" --arg note "$note" '
    all(.[]; tostring | (contains($id) or contains($note)) | not)
  ' "$prefix-witness-inbox.json" "$prefix-witness-task.json" >/dev/null
}

open_handoff_review() {
  local request_file=$1 sampled_review=$2 current_epoch=$3 prefix=$4 id
  id=$(jq -er .id "$request_file")
  as_shared_observer status >"$prefix-project-before.json"
  forge_json audit >"$prefix-forge-before.json"
  as_reviewer peer review "$id" >"$prefix.json"
  forge_json audit >"$prefix-forge-after.json"
  as_shared_observer status >"$prefix-project-after.json"
  jq -es --argjson current "$current_epoch" '
    .[0] as $request | .[1] as $sample | .[2] |
    .request == $request and
    (.review | .current_epoch == $current and .link == $request.pinned_review.link and
      .revision == ($sample.shared | {epoch,evidence}) and .diff == $sample.snapshot.diff)
  ' "$request_file" "$sampled_review" "$prefix.json" >/dev/null
  jq -es '
    def unchanged: {project_id,board_revision,reviews,peer_pending,job_ids:[.jobs[].id],
      activity:(.revision - ([.jobs[].revision] | add))};
    (.[0] | unchanged) == (.[1] | unchanged)
  ' "$prefix-project-before.json" "$prefix-project-after.json" >/dev/null
  jq -es '
    .[0] as $before | .[1] | .writes == $before.writes and
    any(.reads[($before.reads | length):][]; .actor == "reviewer")
  ' "$prefix-forge-before.json" "$prefix-forge-after.json" >/dev/null
}

begin_pinned_review_handoff() {
  local prefix="$evidence_dir/pinned-review-initial" id before note=SWARM_PINNED_REVIEW_INITIAL_PRIVATE
  id=$(new_id)
  before=$(forge_json audit | jq -er .request_count)
  request_pinned_review "$id" "$epoch" "$old" "$note" >"$prefix.json"
  verify_pinned_review_request "$prefix.json" "$id" "$epoch" "$old" "$note" "$evidence_dir/failed-review.json"
  verify_review_handoff_inbox "$prefix.json" current "$prefix-inbox"
  reject_review_handoff_witness "$prefix.json" "$prefix"
  test "$(forge_json audit | jq -er .request_count)" -eq "$before"
  open_handoff_review "$prefix.json" "$evidence_dir/failed-review.json" "$epoch" "$prefix-open"
}

replay_initial_review_handoff() {
  local phase=${1:-restarted} prefix="$evidence_dir/pinned-review-initial" id note before
  id=$(jq -er .id "$prefix.json")
  note=$(jq -er .note "$prefix.json")
  before=$(forge_json audit | jq -er .request_count)
  request_pinned_review "$id" "$epoch" "$old" "$note" >"$prefix-$phase-replay.json"
  jq -es '.[0] == .[1]' "$prefix.json" "$prefix-$phase-replay.json" >/dev/null
  test "$(forge_json audit | jq -er .request_count)" -eq "$before"
}

advance_pinned_review_handoff() {
  local initial="$evidence_dir/pinned-review-initial" prefix="$evidence_dir/pinned-review-revised"
  local id old_id stale_id selected_epoch revision before note=SWARM_PINNED_REVIEW_REVISED_PRIVATE
  local reply=SWARM_PINNED_REVIEW_RESPONSE_PRIVATE
  selected_epoch=$(jq -er .shared.epoch "$evidence_dir/passing-review.json")
  id=$(new_id)
  old_id=$(jq -er .id "$initial.json")
  stale_id=$(new_id)
  before=$(forge_json audit | jq -er .request_count)
  replay_initial_review_handoff superseded
  reject pinned-review-stale.log 'The review revision changed. Read its current epoch and commits' \
    request_pinned_review "$stale_id" "$epoch" "$old" SWARM_PINNED_REVIEW_STALE_PRIVATE
  reject pinned-review-id-conflict.log 'This peer request ID is already used' \
    request_pinned_review "$old_id" "$selected_epoch" "$revised" "$note"
  request_pinned_review "$id" "$selected_epoch" "$revised" "$note" >"$prefix.json"
  verify_pinned_review_request "$prefix.json" "$id" "$selected_epoch" "$revised" "$note" "$evidence_dir/passing-review.json"
  verify_review_handoff_inbox "$initial.json" superseded "$initial-superseded-inbox"
  verify_review_handoff_inbox "$prefix.json" current "$prefix-inbox"
  jq -e --arg stale "$stale_id" '
    all(.requests[]; .id != $stale) and .review_states[$stale] == null
  ' "$prefix-inbox-reviewer.json" >/dev/null
  reject_review_handoff_witness "$prefix.json" "$prefix"
  test "$(forge_json audit | jq -er .request_count)" -eq "$before"
  open_handoff_review "$initial.json" "$evidence_dir/failed-review.json" "$selected_epoch" "$initial-retained-open"
  open_handoff_review "$prefix.json" "$evidence_dir/passing-review.json" "$selected_epoch" "$prefix-open"

  before=$(forge_json audit | jq -er .request_count)
  revision=$(jq -er .revision "$prefix.json")
  pinned_peer_project "$reviewer" reply "$id" --at "$revision" --outcome answered --summary "$reply" --shared-job "$job" \
    >"$prefix-result.json"
  jq -es --arg reply "$reply" --arg job "$job" '
    .[0] as $request | .[1] == ($request | .revision += 1 |
      .state = {status:"answered",result:{summary:$reply,shared_job:$job}})
  ' "$prefix.json" "$prefix-result.json" >/dev/null
  reject pinned-review-reply-stale.log 'Peer request changed. Read its current revision and retry' \
    pinned_peer_project "$reviewer" reply "$id" --at "$revision" --outcome declined --summary SWARM_PINNED_REVIEW_WRONG_REPLY
  pinned_peer_project "$owner" show "$id" >"$prefix-sender-result.json"
  jq -es '.[0] == .[1]' "$prefix-result.json" "$prefix-sender-result.json" >/dev/null
  pinned_peer_project "$observer" inbox >"$prefix-witness-after-reply.json"
  jq -e --arg id "$id" --arg reply "$reply" 'tostring | (contains($id) or contains($reply)) | not' \
    "$prefix-witness-after-reply.json" >/dev/null
  test "$(forge_json audit | jq -er .request_count)" -eq "$before"
  printf '%s\n' 'The reviewer opened the retained failing and current passing pins over SSH. Exact replay kept one handoff per revision and the reply kept its original pin.'
}
