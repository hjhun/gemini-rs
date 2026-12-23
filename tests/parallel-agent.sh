#!/bin/sh
# ACP agent for the parallel tests: writes its first prompt into the worktree
# unless the prompt says to change nothing, then answers retries without acting.
read -r _
echo '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1}}'
read -r _
echo '{"jsonrpc":"2.0","id":2,"result":{"sessionId":"s","modes":{"currentModeId":"default"}}}'
read -r prompt
case "$prompt" in
  *nothing*) ;;
  *)
    printf '%s\n' "$prompt" >result.txt
    echo '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s","update":{"sessionUpdate":"tool_call_update","status":"completed","kind":"edit"}}}'
    ;;
esac
id=3
echo '{"jsonrpc":"2.0","id":3,"result":{"stopReason":"end_turn"}}'
while read -r _; do
  id=$((id + 1))
  echo '{"jsonrpc":"2.0","id":'$id',"result":{"stopReason":"end_turn"}}'
done
