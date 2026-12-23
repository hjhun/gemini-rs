#!/bin/sh
# ACP agent whose turn never ends unless it is cancelled.
read -r _
echo '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1}}'
read -r _
echo '{"jsonrpc":"2.0","id":2,"result":{"sessionId":"s","modes":{"currentModeId":"default"}}}'
while read -r line; do
  case "$line" in
    *session/cancel*) echo '{"jsonrpc":"2.0","id":3,"result":{"stopReason":"cancelled"}}' ;;
  esac
done
