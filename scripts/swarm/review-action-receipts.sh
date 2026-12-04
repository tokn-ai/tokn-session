# Sourced inside the Grok review fixture with the project and forge helpers available.
historical_review_note=SWARM_REVIEW_RECEIPT_HISTORICAL_COMMENT
historical_review_event=comment
historical_review_state=COMMENTED
if [[ $reported_review_decisions == 1 ]]; then
  historical_review_note=SWARM_REVIEW_RECEIPT_HISTORICAL_REQUEST_CHANGES
  historical_review_event=request-changes
  historical_review_state=CHANGES_REQUESTED
fi
approval_review_note=SWARM_REVIEW_RECEIPT_EXACT_APPROVAL

verify_review_action_status() {
  local evidence=$1 request=$2 head=$3 event=$4 status=$5 review_id=$6 historical=$7
  jq -e --arg request "$request" --arg job "$job" --arg base "$base" --arg head "$head" --arg event "$event" \
    --arg status "$status" --argjson review_id "$review_id" --argjson historical "$historical" '
    .request_id == $request and .job == $job and .repository == "fixture-owner/swarm-reviews" and .pull_number == 7 and
    .base_sha == $base and .head_sha == $head and
    (.event | ascii_downcase | gsub("_"; "-")) == $event and .status == $status and
    .review_id == $review_id and .historical == $historical and
    (has("body") or has("note") or has("body_digest") or has("user") or has("author") or has("author_id") | not)
  ' "$evidence" >/dev/null
}

begin_lost_review_action() {
  local prefix=$1 head=$2 event=$3 note=$4 request review_id
  if as_reviewer review-action "$job" --expect-base "$base" --expect-head "$head" --event "$event" --note "$note" \
    >"$prefix-lost.json" 2>"$prefix-lost.log"; then
    fail 'Swarm confirmed the review before it had a readable forge response.'
  fi
  test ! -s "$prefix-lost.json"
  request=$(sed -nE 's/^GitHub review request ([a-f0-9-]{36})$/\1/p' "$prefix-lost.log")
  [[ $request =~ ^[a-f0-9-]{36}$ ]]
  printf '%s\n' "$request" >"$prefix-request.txt"
  forge_json audit >"$prefix-saved-audit.json"
  review_id=$(jq -er --arg request "$request" --arg head "$head" --arg event "$event" --arg note "$note" '
    . as $audit | select(.lost_review_responses[-1] == $request and .held_reviews == [$request]) |
    .reviews[] | select(.body | endswith("<!-- tokn-swarm-review:" + $request + " -->")) |
    select(.user.id == 102 and .actor == "reviewer" and .commit_id == $head and (.body | startswith($note))) |
    . as $saved | select([$audit.writes[] | select(.method == "POST" and
      .endpoint == "repos/fixture-owner/swarm-reviews/pulls/7/reviews" and .input.body == $saved.body) |
      {actor,input}] == [{actor:"reviewer",input:{commit_id:$head,event:($event | ascii_upcase | gsub("-"; "_")),body:$saved.body}}]) |
    .id | numbers
  ' "$prefix-saved-audit.json")
  printf '%s\n' "$review_id" >"$prefix-review-id.txt"
  as_reviewer review-action-status "$job" "$request" >"$prefix-unknown.json"
  verify_review_action_status "$prefix-unknown.json" "$request" "$head" "$event" unknown null false
  reject "${prefix##*/}-unconfirmed-replay.log" 'no confirmed match for review request' \
    as_reviewer review-action "$job" --expect-base "$base" --expect-head "$head" --event "$event" --note "$note" \
    --request-id "$request"
}

as_reviewer_with_other_forge() { SWARM_FIXTURE_FORGE_ACTOR=observer project "$reviewer" "$@"; }
as_other_member_with_reviewer_forge() { SWARM_FIXTURE_FORGE_ACTOR=reviewer project "$owner" "$@"; }

reject_review_action_mismatches() {
  local prefix=$1 request wrong_request
  request=$(cat "$prefix-request.txt")
  local -a approval_action=(review-action "$job" --request-id "$request")
  local mismatch='different revision, event, or body'
  local scope='No private review request matches this ID and job'
  local account='original GitHub account'
  reject review-action-wrong-account-status.log "$account" \
    as_reviewer_with_other_forge review-action-status "$job" "$request"
  reject review-action-wrong-account.log "$account" as_reviewer_with_other_forge "${approval_action[@]}" \
    --expect-base "$base" --expect-head "$revised" --event approve --note "$approval_review_note"
  reject review-action-wrong-member-status.log "$scope" \
    as_other_member_with_reviewer_forge review-action-status "$job" "$request"
  reject review-action-wrong-member.log "$scope" as_other_member_with_reviewer_forge "${approval_action[@]}" \
    --expect-base "$base" --expect-head "$revised" --event approve --note "$approval_review_note"
  reject review-action-wrong-body.log "$mismatch" as_reviewer "${approval_action[@]}" \
    --expect-base "$base" --expect-head "$revised" --event approve --note "$approval_review_note changed"
  reject review-action-wrong-event.log "$mismatch" as_reviewer "${approval_action[@]}" \
    --expect-base "$base" --expect-head "$revised" --event request-changes --note "$approval_review_note"
  reject review-action-wrong-head.log "$mismatch" as_reviewer "${approval_action[@]}" \
    --expect-base "$base" --expect-head "$old" --event approve --note "$approval_review_note"
  reject review-action-wrong-base.log "$mismatch" as_reviewer "${approval_action[@]}" \
    --expect-base "$old" --expect-head "$revised" --event approve --note "$approval_review_note"
  wrong_request=$(new_id)
  reject review-action-wrong-request.log "$scope" as_reviewer review-action "$job" --request-id "$wrong_request" \
    --expect-base "$base" --expect-head "$revised" --event approve --note "$approval_review_note"
}

release_review_action() {
  local prefix=$1 request
  request=$(cat "$prefix-request.txt")
  forge_json "review-readback/$request/release" POST | jq -e --arg request "$request" '.released == $request' >/dev/null
}

recover_review_action() {
  local prefix=$1 head=$2 event=$3 note=$4 historical=$5 request review_id
  request=$(cat "$prefix-request.txt")
  review_id=$(cat "$prefix-review-id.txt")
  as_reviewer review-action-status "$job" "$request" >"$prefix-status.json"
  verify_review_action_status "$prefix-status.json" "$request" "$head" "$event" submitted "$review_id" "$historical"
  as_reviewer review-action "$job" --expect-base "$base" --expect-head "$head" --event "$event" --note "$note" \
    --request-id "$request" >"$prefix-replay.json"
  jq -es --arg head "$head" --arg note "$note" --argjson review_id "$review_id" '
    (.[0].reviews[] | select(.id == $review_id)) as $saved | .[1] |
    .id == $saved.id and .commit_id == $head and .html_url == $saved.html_url and .body == $note and
    (has("user") | not) and
    .state == $saved.state
  ' "$prefix-saved-audit.json" "$prefix-replay.json" >/dev/null
}

verify_review_action_forge_audit() {
  local audit=$1 historical_request approval_request
  historical_request=$(cat "$historical_review-request.txt")
  approval_request=$(cat "$approval_review-request.txt")
  jq -e --arg old "$old" --arg revised "$revised" --arg historical "$historical_request" \
    --arg approval "$approval_request" --arg historical_event "$historical_review_event" \
    --arg historical_state "$historical_review_state" '
    def marker($request): "<!-- tokn-swarm-review:" + $request + " -->";
    .lost_review_responses == [$historical, $approval] and .held_reviews == [] and
    (.reviews | length == 2 and .[0].state == $historical_state and .[0].commit_id == $old and
      (.[0].body | endswith(marker($historical))) and .[1].state == "APPROVED" and .[1].commit_id == $revised and
      (.[1].body | endswith(marker($approval))) and all(.[]; .actor == "reviewer" and .user.id == 102)) and
    .approval == .reviews[1] and
    ([.writes[] | select(.method == "POST" and .endpoint == "repos/fixture-owner/swarm-reviews/pulls/7/reviews") |
      [.actor, .input.event, .input.commit_id, .input.body]] ==
      [["reviewer", ($historical_event | ascii_upcase | gsub("-"; "_")), $old, .reviews[0].body],
       ["reviewer", "APPROVE", $revised, .reviews[1].body]])
  ' "$audit" >/dev/null
}

verify_shared_review_action_privacy() {
  local command
  for command in status attention; do
    as_shared_observer "$command" >"$evidence_dir/review-action-shared-$command.json"
  done
  for command in task timeline; do
    as_shared_observer "$command" export-a >"$evidence_dir/review-action-shared-$command.json"
  done
  if grep -Fq -e "$historical_review_note" -e "$approval_review_note" \
    -f "$historical_review-request.txt" -f "$approval_review-request.txt" \
    "$evidence_dir"/review-action-shared-*.json; then
    fail 'A private forge review action appeared in a shared project view.'
  fi
}
