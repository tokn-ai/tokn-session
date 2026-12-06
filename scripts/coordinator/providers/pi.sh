# Sourced by the isolated Coordinator Docker runner.
provider_setup() {
  provider_env+=(
    --env PI_CODING_AGENT_DIR=/tmp/native-pi/agent
    --env PI_CODING_AGENT_SESSION_DIR=/tmp/native-pi/sessions
    --env PI_OFFLINE=1
    --env PI_TELEMETRY=0
    --env TOKN_SESSION_PI_EXECUTABLE=/fixture/out/pi-launcher
    --env XDG_DATA_HOME=/tmp/native-pi/data
    --env XDG_CONFIG_HOME=/tmp/native-pi/config
    --env XDG_CACHE_HOME=/tmp/native-pi/cache
    --env XDG_STATE_HOME=/tmp/native-pi/state
  )
  docker exec -i "${provider_env[@]}" "$owner" sh -eu -c '
    umask 077
    mkdir -p "$PI_CODING_AGENT_DIR/extensions" "$PI_CODING_AGENT_SESSION_DIR"
    cat > "$PI_CODING_AGENT_DIR/models.json" <<JSON
{
  "providers": {
    "fixture": {
      "baseUrl": "http://127.0.0.1:7673/v1",
      "api": "openai-completions",
      "apiKey": "disposable-pi-fixture-key",
      "models": [{
        "id": "swarm-pi-fixture",
        "name": "swarm-pi-fixture",
        "reasoning": false,
        "input": ["text"],
        "contextWindow": 32768,
        "maxTokens": 1024,
        "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0}
      }]
    }
  }
}
JSON
    cat > "$PI_CODING_AGENT_DIR/settings.json" <<JSON
{
  "defaultProvider": "fixture",
  "defaultModel": "swarm-pi-fixture",
  "defaultThinkingLevel": "off",
  "compaction": {"enabled": false},
  "retry": {"enabled": false}
}
JSON
    install -m 600 /fixture/out/pi-question.ts "$PI_CODING_AGENT_DIR/extensions/pi-question.ts"
  '
  {
    printf 'pi_version='
    docker exec "${provider_env[@]}" "$owner" /fixture/out/pi-launcher --version
  } >> "$evidence_dir/provenance.txt"
  docker exec -d "$owner" sh -c 'exec /fixture/out/bun /fixture/out/pi-model.ts >/tmp/model.log 2>&1'
  wait_for 'The isolated Pi model' 40 0.25 provider_turn_count >/dev/null 2>&1
}

pi_model() {
  local route=$1 method=$2
  docker exec "$owner" /fixture/out/bun -e '
    const response = await fetch("http://127.0.0.1:7673/" + process.argv[1], { method: process.argv[2] });
    if (!response.ok) throw new Error("Pi fixture model returned " + response.status);
    console.log(await response.text());
  ' "$route" "$method"
}

provider_turn_count() {
  pi_model turns GET | jq -er length
}

provider_release() {
  pi_model "release/$1" POST >/dev/null
}

provider_transcript() {
  docker exec "$owner" /fixture/out/tokn-session show --source pi --session-dir /tmp/native-pi/sessions --format jsonl "$1"
}

pi_has_dialog() {
  local id=$1 output=$2
  project "$owner" job "$id" --local >"$output" &&
    jq -e '
      .attention.pi_dialog | .title == "SWARM_PI_PRIVATE_DIALOG_TITLE" and (.dialog_id | type == "string")
    ' "$output" >/dev/null
}

pi_shared_attention() {
  local id=$1 output=$2
  project "$reviewer" attention >"$output" &&
    jq -e --arg id "$id" 'any(.items[]; .kind == "worker_needs_input" and .job.job_id == $id)' "$output" >/dev/null
}

pi_answer_payload() {
  local dialog_id=$1
  jq -cn --arg dialog_id "$dialog_id" --arg request_id "$(new_id)" '
    {type: "pi", request_id: $request_id, dialog_id: $dialog_id, response: {value: "SWARM_PI_PRIVATE_DIALOG_ANSWER"}}
  '
}

pi_dialog_turn() {
  local index=$1
  pi_model turns GET |
    jq -e --argjson index "$index" '.[$index] | .marker == "SWARM_PI_ASK_DIALOG" and .answered' >/dev/null
}

provider_exercise_input() {
  local id=$1 phase=$2 watch=$3 dialog_id delivery index marker response request_id
  if [[ $phase == initial ]]; then
    provider_release 0
    return
  fi
  [[ $phase == additional ]] || fail "Unknown Pi input fixture phase: $phase."

  index=$(provider_turn_count)
  project "$owner" send "$id" --prompt SWARM_PI_ASK_DIALOG >"$evidence_dir/pi-dialog-send.json" &
  delivery=$!
  wait_for 'The native Pi dialog' 80 0.25 pi_has_dialog "$id" "$evidence_dir/pi-native-dialog.json"
  dialog_id=$(jq -er '.attention.pi_dialog.dialog_id' "$evidence_dir/pi-native-dialog.json")
  wait_for 'the private watch carries the exact pending Pi dialog' 80 0.25 private_watch_event "$watch" '
    .type == "snapshot" and .receipt.provider == "pi" and
      (.attention.pi_dialog | .dialog_id == $dialog and .title == "SWARM_PI_PRIVATE_DIALOG_TITLE")
  ' --arg dialog "$dialog_id"
  [[ $(provider_turn_count) == "$index" ]] || fail 'Pi called the model before its dialog was answered.'
  wait_for 'The teammate sees worker attention' 80 0.25 pi_shared_attention "$id" "$evidence_dir/pi-teammate-attention.json"
  provider_private_values+=(
    "$dialog_id" SWARM_PI_ASK_DIALOG SWARM_PI_PRIVATE_DIALOG_TITLE
    SWARM_PI_PRIVATE_DIALOG_ANSWER SWARM_PI_PRIVATE_DIALOG_REPLY
  )
  for marker in "${provider_private_values[@]}"; do
    if grep -Fq -- "$marker" "$evidence_dir/pi-teammate-attention.json"; then
      fail 'A private Pi value appeared in shared attention.'
    fi
  done
  if pi_answer_payload "$dialog_id" |
    project "$reviewer" answer "$id" >"$evidence_dir/pi-teammate-answer-denied.log" 2>&1; then
    fail 'A teammate answered the owner-local Pi dialog.'
  fi
  grep -Fq 'This job belongs to another local runner' "$evidence_dir/pi-teammate-answer-denied.log"
  [[ $(provider_turn_count) == "$index" ]] || fail 'The rejected teammate answer reached Pi.'
  response=$(pi_answer_payload "$dialog_id")
  request_id=$(jq -er .request_id <<<"$response")
  provider_private_values+=("$request_id")
  project "$owner" answer "$id" <<<"$response" >"$evidence_dir/pi-dialog-answer.json"
  jq -e --arg id "$request_id" '. == {request_id:$id,status:"accepted"}' "$evidence_dir/pi-dialog-answer.json" >/dev/null
  wait_for 'Pi called the model after receiving the owner answer' 80 0.25 pi_dialog_turn "$index"
  project "$owner" answer-status "$id" --request-id "$request_id" >"$evidence_dir/pi-dialog-answer-status.json"
  project "$owner" answer "$id" <<<"$response" >"$evidence_dir/pi-dialog-answer-replay.json"
  cmp "$evidence_dir/pi-dialog-answer.json" "$evidence_dir/pi-dialog-answer-status.json"
  cmp "$evidence_dir/pi-dialog-answer.json" "$evidence_dir/pi-dialog-answer-replay.json"
  [[ $(provider_turn_count) == "$((index + 1))" ]] || fail 'Replaying the confirmed Pi answer ran an additional model turn.'
  provider_release "$index"
  wait "$delivery"
  jq -e '.status == "accepted"' "$evidence_dir/pi-dialog-send.json" >/dev/null
}
