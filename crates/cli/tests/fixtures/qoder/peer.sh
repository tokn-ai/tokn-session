#!/bin/sh
printf '%s\n' "$@" > "$TOKN_QODER_ARGS"
printf '%s\n' "$QODER_CONFIG_DIR" > "$TOKN_QODER_STORAGE"
while IFS= read -r line; do
  printf '%s\n' "$line" >> "$TOKN_QODER_CAPTURE"
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":1,"agentInfo":{"name":"qoder","version":"1.1.94"},"agentCapabilities":{"loadSession":true}}}\n' "$id"
      ;;
    *'"method":"session/new"'*)
      if [ "$TOKN_QODER_CASE" = auth ]; then
        printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32000,"message":"Authentication required"}}\n' "$id"
      else
        printf '{"jsonrpc":"2.0","id":%s,"result":{"sessionId":"@SESSION@"}}\n' "$id"
      fi
      ;;
    *'"method":"session/load"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{}}\n' "$id"
      ;;
    *'"method":"session/prompt"'*)
      prompt_id=$id
      if [ "$TOKN_QODER_CASE" = disconnect ]; then exit 0; fi
      if [ "$TOKN_QODER_CASE" = permission ]; then
        printf '{"jsonrpc":"2.0","id":"permission-fixture","method":"session/request_permission","params":{"sessionId":"@SESSION@","toolCall":{"toolCallId":"tool-fixture","title":"Disposable fixture permission","kind":"execute","rawInput":{"command":"fixture only"},"_meta":{"qoder":{"toolName":"Bash"}}},"options":[{"optionId":"allow-fixture","name":"Allow once","kind":"allow_once"},{"optionId":"deny-fixture","name":"Deny","kind":"reject_once"}]}}\n'
      else
        if [ "$TOKN_QODER_CASE" = normal ]; then
          printf '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"@SESSION@","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"ACP fixture response"}}}}\n'
        fi
        reason=end_turn
        if [ "$TOKN_QODER_CASE" = cancelled ]; then reason=cancelled; fi
        if [ "$TOKN_QODER_CASE" = refusal ]; then reason=refusal; fi
        printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"%s"}}\n' "$prompt_id" "$reason"
      fi
      ;;
    *'"id":"permission-fixture"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"cancelled"}}\n' "$prompt_id"
      ;;
  esac
done
