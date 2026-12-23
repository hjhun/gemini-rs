#!/bin/sh
# ACP agent for the subagent test: asks to write, then reports the answer.
read -r _
echo '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1}}'
read -r _
echo '{"jsonrpc":"2.0","id":2,"result":{"sessionId":"s","modes":{"currentModeId":"default"}}}'
read -r _ # set_mode
echo '{"jsonrpc":"2.0","id":3,"result":{}}'
read -r _ # prompt
echo '{"jsonrpc":"2.0","id":90,"method":"session/request_permission","params":{"options":[{"optionId":"go","kind":"allow_once"},{"optionId":"cancel","kind":"reject_once"}],"toolCall":{"kind":"edit","title":"write"}}}'
read -r answer
case "$answer" in *cancel*) verdict=cancel ;; *) verdict=allowed ;; esac
echo '{"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"found it; write was '"$verdict"'"}}}}'
echo '{"jsonrpc":"2.0","id":4,"result":{"stopReason":"end_turn"}}'
