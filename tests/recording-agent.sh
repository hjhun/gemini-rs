#!/bin/sh
# ACP agent that accepts every request and keeps a copy of it in requests.log.
# A prompt containing "break" damages the worktree, one containing "fail" errors
# and one containing "die" makes the agent exit.
id=0
while IFS= read -r line; do
  id=$((id + 1))
  printf '%s\n' "$line" >>requests.log
  case "$line" in
    *'"session/prompt"'*break*) echo garbage >.git ;;
    *'"session/prompt"'*die*) exit 1 ;;
    *'"session/prompt"'*fail*)
      echo '{"jsonrpc":"2.0","id":'$id',"error":{"code":500,"message":"boom"}}'
      continue
      ;;
  esac
  echo '{"jsonrpc":"2.0","id":'$id',"result":{"sessionId":"s9","stopReason":"end_turn","modes":{"currentModeId":"default"}}}'
done