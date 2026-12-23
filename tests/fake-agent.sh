#!/bin/sh
# Minimal ACP agent for end-to-end tests. Replies to permission requests are
# echoed back as agent text so the test can observe them.
[ "$1" = "--acp" ] || exit 64
read -r _ # initialize
echo 'startup noise that is not JSON'
echo '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1}}'
read -r _ # session/new
echo '{"jsonrpc":"2.0","id":2,"result":{"sessionId":"s1","modes":{"currentModeId":"default"}}}'
read -r _ # session/prompt
sleep "${FAKE_AGENT_DELAY:-0}"
echo '{"jsonrpc":"2.0","id":90,"method":"session/request_permission","params":{"sessionId":"s1","options":[{"optionId":"proceed_once","kind":"allow_once"},{"optionId":"cancel","kind":"reject_once"}],"toolCall":{"toolCallId":"t1","kind":"execute","title":"cargo test"}}}'
read -r answer
case "$answer" in
  *proceed_once*) verdict=approved ;;
  *cancel*) verdict=rejected ;;
  *) verdict=unknown ;;
esac
echo '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s1","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"tool was '"$verdict"'"}}}}'
echo '{"jsonrpc":"2.0","id":3,"result":{"stopReason":"end_turn"}}'
