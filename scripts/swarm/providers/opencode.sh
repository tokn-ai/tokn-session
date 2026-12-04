# OpenCode adapter for the isolated Swarm provider scenario.

opencode_model_audit() {
  docker exec "$owner" /fixture/out/bun -e '
    const reply = await fetch("http://127.0.0.1:7670/audit", { signal: AbortSignal.timeout(2000) });
    if (!reply.ok) process.exit(1);
    console.log(await reply.text());
  '
}

provider_setup() {
  local fixture=/tmp/opencode-fixture flag
  provider_env+=(
    --env "XDG_CONFIG_HOME=$fixture/config"
    --env "XDG_DATA_HOME=$fixture/data"
    --env "XDG_CACHE_HOME=$fixture/cache"
    --env "XDG_STATE_HOME=$fixture/state"
    --env "TOKN_SESSION_OPENCODE_EXECUTABLE=/fixture/out/opencode"
    --env "OPENCODE_TEST_HOME=$fixture/home"
    --env "OPENCODE_CONFIG=$fixture/opencode.json"
    --env "OPENCODE_MODELS_PATH=$fixture/models.json"
    --env "NO_PROXY=127.0.0.1,localhost"
  )
  for flag in OPENCODE_DISABLE_CHANNEL_DB OPENCODE_DISABLE_MODELS_FETCH OPENCODE_DISABLE_DEFAULT_PLUGINS \
    OPENCODE_DISABLE_AUTOUPDATE OPENCODE_DISABLE_EMBEDDED_WEB_UI OPENCODE_DISABLE_EXTERNAL_SKILLS \
    OPENCODE_DISABLE_LSP_DOWNLOAD OPENCODE_EXPERIMENTAL_DISABLE_FILEWATCHER OPENCODE_DISABLE_FFF \
    OPENCODE_DISABLE_FILEWATCHER OPENCODE_DISABLE_CLAUDE_CODE; do
    provider_env+=(--env "$flag=1")
  done
  docker exec -i "$owner" sh -eu -c '
    umask 077
    root=$1
    mkdir -p "$root/home" "$root/config" "$root/data" "$root/cache" "$root/state"
    printf "{}\n" > "$root/models.json"
    cat > "$root/opencode.json"
  ' sh "$fixture" <<'CONFIG'
{
  "model": "local/swarm-fixture",
  "autoupdate": false,
  "share": "disabled",
  "snapshot": false,
  "enabled_providers": ["local"],
  "provider": {
    "local": {
      "name": "Loopback",
      "npm": "@ai-sdk/openai-compatible",
      "options": { "baseURL": "http://127.0.0.1:7670/v1", "apiKey": "only-loopback" },
      "models": {
        "swarm-fixture": {
          "name": "Swarm fixture",
          "tool_call": true,
          "modalities": { "input": ["text"], "output": ["text"] },
          "limit": { "context": 32768, "output": 2048 }
        }
      }
    }
  },
  "permission": { "*": "deny", "question": "ask" }
}
CONFIG
  docker exec "${provider_env[@]}" "$owner" /fixture/out/opencode --version >>"$evidence_dir/provenance.txt"
  docker exec -d "$owner" sh -c 'exec /fixture/out/bun /fixture/out/opencode-model.ts >/tmp/model.log 2>&1'
  wait_for 'The isolated OpenCode model' 40 0.25 opencode_model_audit >/dev/null 2>&1 ||
    fail 'The OpenCode model fixture did not start.'
}

provider_turn_count() {
  opencode_model_audit | tee "$evidence_dir/opencode-model-audit.json" | jq -er '.user_turns | numbers'
}

provider_release() {
  docker exec "$owner" /fixture/out/bun -e '
    const reply = await fetch("http://127.0.0.1:7670/release/" + encodeURIComponent(process.argv[1]), { method: "POST" });
    if (!reply.ok) {
      console.error(await reply.text());
      process.exit(1);
    }
  ' "$1"
}

provider_transcript() {
  docker exec "${provider_env[@]}" "$owner" /fixture/out/tokn-session show --source opencode --format jsonl "$1"
}

opencode_input_pending() {
  local job=$1 kind=$2 evidence=$3
  project "$owner" job "$job" --local >"$evidence" 2>/dev/null &&
    jq -e --arg kind "$kind" 'any(.attention.interactions[]?; .kind == $kind and (.response_pending | not))' "$evidence" >/dev/null
}

opencode_peer_needs_input() {
  project "$reviewer" job "$1" | jq -e '.observation.needs_input == true' >/dev/null
}

opencode_reject_stale_interactive_permission() {
  local job=$1 permission=$2 interaction=$3 response=$4 choice terminal_pid status=0
  local prefix="$evidence_dir/opencode-interactive-stale" question="$evidence_dir/opencode-interactive-replacement.json"
  choice=$(jq -er --arg id "$interaction" '
    .attention.interactions[] | select(.interaction_id == $id) | .permission_decisions | index("allow_once") | numbers | . + 1
  ' "$permission")
  verify_interactive_attention "$owner" "$reviewer" "$job" "$prefix" "$permission"
  mkfifo "$prefix-input"
  interactive_answer_from_attention "$owner" "$job" "$prefix" <"$prefix-input" \
    >"$prefix-result.txt" 2>"$prefix-menu.log" &
  terminal_pid=$!
  {
    printf '%s\n' "$choice" >&8
    wait_for 'the private terminal confirmation is waiting' 80 0.25 grep -Fq 'Type yes to confirm' "$prefix-menu.log"
    grep -Fq -- "$choice. Allow once" "$prefix-menu.log"
    project "$owner" answer "$job" <<<"$response" >"$evidence_dir/opencode-permission-receipt.json"
    jq -e '.status == "accepted" or .status == "pending"' "$evidence_dir/opencode-permission-receipt.json" >/dev/null
    wait_for 'the native question replaces the permitted callback' 80 0.25 opencode_input_pending "$job" question "$question"
    printf '%s\n' yes >&8
  } 8>"$prefix-input"
  rm -- "$prefix-input"
  wait "$terminal_pid" || status=$?
  if [[ $status == 0 ]]; then fail 'The terminal submitted an answer for a replaced native permission.'; fi
  test ! -s "$prefix-result.txt"
  grep -Eq 'This interaction is no longer pending|The live runtime changed' "$prefix-menu.log"
  if grep -Fq 'Swarm worker answer request' "$prefix-menu.log"; then
    fail 'The stale terminal prompt reserved a new answer.'
  fi
  opencode_input_pending "$job" question "$prefix-after.json"
  jq -es '
    def question: first(.attention.interactions[] | select(.kind == "question" and (.response_pending | not)));
    (.[0] | question) == (.[1] | question)
  ' "$question" "$prefix-after.json" >/dev/null
}

opencode_cancel_interactive_question() {
  local job=$1 question=$2 interaction=$3 prefix=$4 prompt=$5 choice=$6
  printf '%s\n' q | interactive_answer_from_attention "$owner" "$job" "$prefix" \
    >"$prefix-cancel-result.txt" 2>"$prefix-cancel-menu.log"
  grep -Fq 'Worker questions' "$prefix-cancel-menu.log"
  grep -Fq -- "$prompt" "$prefix-cancel-menu.log"
  grep -Fq -- "$choice" "$prefix-cancel-menu.log"
  test ! -s "$prefix-cancel-result.txt"
  if grep -Fq 'Swarm worker answer request' "$prefix-cancel-menu.log"; then
    fail 'Cancelling the terminal prompt reserved an answer.'
  fi
  opencode_input_pending "$job" question "$prefix-after-cancel.json"
  jq -es --arg id "$interaction" '
    def question: first(.attention.interactions[] | select(.interaction_id == $id and (.response_pending | not)));
    (.[0] | question) == (.[1] | question)
  ' "$question" "$prefix-after-cancel.json" >/dev/null
}

provider_exercise_input() {
  local job=$1 phase=$2 watch=$3
  if [[ "$phase" == additional ]]; then return 0; fi
  [[ "$phase" == initial ]] || fail 'Unexpected OpenCode input phase.'
  local permission="$evidence_dir/opencode-permission.json" question="$evidence_dir/opencode-question.json"
  local permission_id permission_response permission_request question_interaction question_id runtime_id instance_id response
  local prompt_canary=OPENCODE_PRIVATE_QUESTION_MARKER choice_canary=OPENCODE_PRIVATE_SELECTED_OPTION

  wait_for 'Native OpenCode permission' 180 0.25 opencode_input_pending "$job" permission "$permission"
  permission_id=$(jq -er 'first(.attention.interactions[] | select(.kind == "permission" and (.response_pending | not)))
    | select((.title | test("question"; "i")) and (.permission_decisions | index("allow_once"))) | .interaction_id' "$permission")
  wait_for 'The teammate’s OpenCode input indicator' 80 0.25 opencode_peer_needs_input "$job"

  runtime_id=$(jq -er '.attention.runtime_id' "$permission")
  instance_id=$(jq -er '.attention.instance_id' "$permission")
  wait_for 'the private watch carries the exact pending OpenCode permission' 80 0.25 private_watch_event "$watch" '
    .type == "snapshot" and .receipt.provider == "opencode" and
      (.attention | .runtime_id == $runtime and .instance_id == $instance and
        any(.interactions[]?; .kind == "permission" and .interaction_id == $permission and (.response_pending | not)))
  ' --arg runtime "$runtime_id" --arg instance "$instance_id" --arg permission "$permission_id"
  response=$(jq -cn --arg id "$(new_id)" --arg runtime "$runtime_id" --arg instance "$instance_id" --arg interaction "$permission_id" '
    {type:"rpc",request_id:$id,runtime_id:$runtime,instance_id:$instance,interaction_id:$interaction,
      response:{type:"permission",decision:"allow_once"}}')
  if project "$reviewer" answer "$job" <<<"$response" >"$evidence_dir/opencode-peer-answer.log" 2>&1; then
    fail 'The teammate profile accepted the owner’s native OpenCode permission.'
  fi
  if [[ ${SWARM_FIXTURE_INTERACTIVE_ANSWERS:-0} == 1 ]]; then
    opencode_reject_stale_interactive_permission "$job" "$permission" "$permission_id" "$response"
  else
    project "$owner" answer "$job" <<<"$response" |
      tee "$evidence_dir/opencode-permission-receipt.json" | jq -e '.status == "accepted" or .status == "pending"' >/dev/null
  fi
  permission_response=$response

  wait_for 'Native OpenCode question' 180 0.25 opencode_input_pending "$job" question "$question"
  question_interaction=$(jq -er 'first(.attention.interactions[] | select(.kind == "question" and (.response_pending | not))) | .interaction_id' "$question")
  question_id=$(jq -er --arg interaction "$question_interaction" --arg prompt "$prompt_canary" --arg choice "$choice_canary" '
    .attention.interactions[] | select(.interaction_id == $interaction) | .questions
    | select(length == 1) | .[0] | select(.prompt == $prompt and any(.options[]; .label == $choice)) | .question_id' "$question")
  wait_for 'the private watch carries the exact pending OpenCode question' 80 0.25 private_watch_event "$watch" '
    .type == "snapshot" and .receipt.provider == "opencode" and
      any(.attention.interactions[]?; .kind == "question" and .interaction_id == $interaction and (.response_pending | not)
        and any(.questions[]?; .question_id == $question and .prompt == $prompt))
  ' --arg interaction "$question_interaction" --arg question "$question_id" --arg prompt "$prompt_canary"
  local interactive_prefix="$evidence_dir/opencode-interactive-question"
  if [[ ${SWARM_FIXTURE_INTERACTIVE_ANSWERS:-0} == 1 ]]; then
    verify_interactive_attention "$owner" "$reviewer" "$job" "$interactive_prefix" "$question" \
      "$question_id" "$prompt_canary" "$choice_canary"
    opencode_cancel_interactive_question "$job" "$question" "$question_interaction" "$interactive_prefix" \
      "$prompt_canary" "$choice_canary"
  fi
  response=$(jq -cn --arg id "$(new_id)" --arg runtime "$(jq -er '.attention.runtime_id' "$question")" \
    --arg instance "$(jq -er '.attention.instance_id' "$question")" --arg interaction "$question_interaction" \
    --arg question "$question_id" --arg choice "$choice_canary" '
    {type:"rpc",request_id:$id,runtime_id:$runtime,instance_id:$instance,interaction_id:$interaction,
      response:{type:"answers",answers:[{question_id:$question,answers:[$choice]}]}}')
  if [[ ${SWARM_FIXTURE_ANSWER_RECEIPTS:-0} == 1 ]]; then
    local prefix="$evidence_dir/opencode-question"
    permission_request=$(jq -er .request_id <<<"$permission_response")
    project "$owner" answer-status "$job" --request-id "$permission_request" >"$prefix-prior-permission-status.json"
    verify_answer_result "$prefix-prior-permission-status.json" "$permission_request" accepted
    project "$owner" answer "$job" <<<"$permission_response" >"$prefix-prior-permission-replay.json"
    verify_answer_result "$prefix-prior-permission-replay.json" "$permission_request" accepted
    opencode_input_pending "$job" question "$prefix-after-permission-replay.json"
    jq -e --arg interaction "$question_interaction" --arg question "$question_id" '
      any(.attention.interactions[]; .interaction_id == $interaction and (.response_pending | not) and
        any(.questions[]; .question_id == $question))
    ' "$prefix-after-permission-replay.json" >/dev/null
    wait_for 'the teammate still sees the separate question waiting' 40 0.25 opencode_peer_needs_input "$job"
    exercise_answer_receipts "$owner" "$reviewer" "$job" "$response" "$prefix"
    wait_for 'the original OpenCode question receives one native result' 80 0.25 opencode_question_answered "$prefix-model.json"
    provider_private_values+=("$(jq -er .request_id "$prefix-recovered.json")" "$(jq -er .request_id "$prefix-missing-status.json")")
  elif [[ ${SWARM_FIXTURE_INTERACTIVE_ANSWERS:-0} == 1 ]]; then
    local choice
    choice=$(jq -er --arg id "$question_id" --arg label "$choice_canary" '
      .attention.interactions[].questions[]? | select(.question_id == $id) | [.options[].label] | index($label) | numbers | . + 1
    ' "$question")
    submit_interactive_answer "$owner" "$job" "$interactive_prefix" "$choice" 'Worker questions' "$choice_canary"
    wait_for 'the interactive OpenCode question receives one native answer' 80 0.25 \
      opencode_question_answered "$interactive_prefix-model.json"
    provider_private_values+=("$(jq -er .request_id "$interactive_prefix-receipt.json")")
  else
    project "$owner" answer "$job" <<<"$response" |
      tee "$evidence_dir/opencode-question-receipt.json" | jq -e '.status == "accepted" or .status == "pending"' >/dev/null
  fi
  provider_private_values+=("$runtime_id" "$instance_id" "$permission_id" "$question_interaction" "$question_id" "$prompt_canary" "$choice_canary")
  printf '%s\n' 'The owner answered the native OpenCode permission and question.'
}

opencode_question_answered() {
  opencode_model_audit >"$1" && jq -e '.native_questions == 1 and .answered_questions == 1' "$1" >/dev/null
}

opencode_prove_worker_creation() {
  local job=$1 replayed=$2 first=$3 reply=$4 receipt native model="$evidence_dir/opencode-creation-model.json"
  receipt=$(jq -ce '
    .receipt | select(.provider == "opencode" and .status == "idle" and .creation_phase == "ready" and
      .creation_input_state == "accepted") | {session_id,session_key,request_id}
  ' <<<"$replayed")
  native=$(jq -er '.session_id | select(startswith("ses_"))' <<<"$receipt")
  jq -e --arg job "$job" --argjson exact "$receipt" '
    .run.managed.request_id == $job and .run.managed.daemon_request_id == $exact.request_id and
    (.receipt | .provider == "opencode" and {session_id,session_key,request_id} == $exact)
  ' "$evidence_dir/opencode-permission.json" >/dev/null
  provider_transcript "$native" | jq -es --arg first "$first" --arg reply "$reply" '
    def count($role; $text): [ .[] | select(.type == "message" and .role == $role and
      (.text // "" | contains($text))) ] | length;
    count("user"; $first) == 1 and count("assistant"; $reply) == 1
  ' >/dev/null
  opencode_model_audit >"$model"
  jq -e --arg job "$job" '
    select(.user_turns == 1 and .native_questions == 1 and .answered_questions == 1) |
    {provider:"opencode", job:$job, creation_phase:"ready", first_input:"accepted", first_model_requests:.user_turns,
      native_questions, answered_questions, same_native_session:true, exact_dispatch_replay:true}
  ' "$model" >"$evidence_dir/opencode-creation-proof.json"
  printf '%s\n' 'OpenCode accepted the initial input once and replayed dispatch on the original native worker without another model turn.'
}

opencode_creation_diagnostics() {
  local watch="$evidence_dir/direct-private-watch.jsonl"
  [[ -s "$watch" ]] || return 0
  tail -n 32 "$watch" | jq -Rn '
    [inputs | fromjson? | .receipt | select(.provider == "opencode") |
      {revision,status,creation_phase,creation_input_state,
        native_session_bound:(.session_id != null and .session_key != null),
        message:((.message // "")[:300]),last_turn_error:((.last_turn_error // "")[:300])}
    ] | {recent_worker_receipts: (unique_by(.revision) | .[-8:])}
  ' >"$evidence_dir/opencode-creation-at-failure.json"
}
