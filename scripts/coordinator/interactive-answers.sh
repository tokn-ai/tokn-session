# Drive the same text command offered by project attention on the original runner.

interactive_attention_has_input() {
  local client=$1 job=$2 output=$3
  project "$client" attention >"$output" && jq -e --arg job "$job" '
    any(.items[]; .kind == "worker_needs_input" and .job.job_id == $job)
  ' "$output" >/dev/null
}

verify_interactive_attention() {
  local runner=$1 witness=$2 job=$3 prefix=$4 private_state=$5 value
  shift 5
  wait_for 'the runner sees pending input in shared attention' 100 0.25 \
    interactive_attention_has_input "$runner" "$job" "$prefix-runner-attention.json"
  wait_for 'the teammate sees pending input in shared attention' 100 0.25 \
    interactive_attention_has_input "$witness" "$job" "$prefix-teammate-attention.json"
  jq -es --arg job "$job" '
    def action: [.items[] | select(.kind == "worker_needs_input" and .job.job_id == $job) | .next_action];
    (.[0] | action) == [{args:["project","answer",$job,"--interactive"],runner_only:true}] and
    (.[1] | action) == [{args:["project","job",$job],runner_only:false}]
  ' "$prefix-runner-attention.json" "$prefix-teammate-attention.json" >/dev/null
  SWARM_FIXTURE_PROJECT_TEXT=1 project "$runner" attention >"$prefix-runner-attention.txt"
  grep -Fq -- "On the job runner, use \`tokn-coordinator project answer $job --interactive\`" "$prefix-runner-attention.txt"
  if SWARM_FIXTURE_PROJECT_TEXT=1 SWARM_FIXTURE_PROJECT_TIMEOUT=30 project "$witness" answer "$job" --interactive \
    </dev/null >"$prefix-teammate-denied.txt" 2>"$prefix-teammate-denied.log"; then
    fail 'A teammate opened the runner’s private answer prompt.'
  fi
  test ! -s "$prefix-teammate-denied.txt"
  grep -Fq 'another local runner' "$prefix-teammate-denied.log"
  while IFS= read -r value; do
    if jq -es --arg value "$value" 'any(.[]; any(.. | strings; . == $value))' \
      "$prefix-runner-attention.json" "$prefix-teammate-attention.json" >/dev/null ||
      grep -Fq -- "$value" "$prefix-runner-attention.txt" "$prefix-teammate-denied.log"; then
      fail 'Shared attention or a teammate response exposed a private input value.'
    fi
  done < <(jq -r '.attention | [.runtime_id,.instance_id,.interactions[].interaction_id][] | select(type == "string" and length > 0)' \
    "$private_state"; if (($#)); then printf '%s\n' "$@"; fi)
}

interactive_answer_from_attention() {
  local runner=$1 job=$2 prefix=$3 arg
  local -a command=()
  while IFS= read -r arg; do command+=("$arg"); done < <(jq -r --arg job "$job" '
    .items[] | select(.kind == "worker_needs_input" and .job.job_id == $job) | .next_action.args[1:][]
  ' "$prefix-runner-attention.json")
  test "${#command[@]}" -eq 3
  SWARM_FIXTURE_PROJECT_TEXT=1 SWARM_FIXTURE_PROJECT_TIMEOUT=45 project "$runner" "${command[@]}"
}

verify_interactive_answer_receipt() {
  local runner=$1 job=$2 request=$3 output=$4
  project "$runner" answer-status "$job" --request-id "$request" >"$output" &&
    jq -e --arg request "$request" '.request_id == $request and .status == "accepted"' "$output" >/dev/null
}

submit_interactive_answer() {
  local runner=$1 job=$2 prefix=$3 choice=$4 expected_menu=$5 expected_offer=$6 request
  printf '%s\nyes\n' "$choice" | interactive_answer_from_attention "$runner" "$job" "$prefix" \
    >"$prefix-result.txt" 2>"$prefix-menu.log"
  grep -Fq -- "$expected_menu" "$prefix-menu.log"
  grep -Fq -- "$choice. $expected_offer" "$prefix-menu.log"
  grep -Fq 'Type yes to confirm' "$prefix-menu.log"
  request=$(sed -nE 's/.*Worker answer request ([a-f0-9-]{36})$/\1/p' "$prefix-menu.log")
  [[ $request =~ ^[a-f0-9-]{36}$ ]]
  wait_for 'the original runner reads the interactive answer receipt' 80 0.25 \
    verify_interactive_answer_receipt "$runner" "$job" "$request" "$prefix-receipt.json"
}
