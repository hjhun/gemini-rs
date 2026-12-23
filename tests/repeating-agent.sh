#!/bin/sh
# Asks to run the same command twice in one turn and reports both answers.
read -r _
echo '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1}}'
read -r _
echo '{"jsonrpc":"2.0","id":2,"result":{"sessionId":"s","modes":{"currentModeId":"default"}}}'
read -r _
ask() {
  echo '{"jsonrpc":"2.0","id":'"$1"',"method":"session/request_permission","params":{"options":[{"optionId":"once","kind":"allow_once"},{"optionId":"no","kind":"reject_once"}],"toolCall":{"toolCallId":"t","kind":"execute","title":"make test"}}}'
  read -r answer
  case "$answer" in *once*) verdict="$verdict yes$1" ;; *) verdict="$verdict no$1" ;; esac
}
verdict=
ask 90
ask 91
echo '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"answers:'"$verdict"'"}}}}'
echo '{"jsonrpc":"2.0","id":3,"result":{"stopReason":"end_turn"}}'
