#!/bin/sh
# A stand-in for gemini that really uses the MCP server it is given: on a prompt
# it makes the one call in call.json and keeps the reply in reply.json.
printf '%s\n' "$@" >args
cat "${GEMINI_SYSTEM_MD:-/dev/null}" >system.md
ask() {
    printf '%s\n' "$1" >&3
    read -r answer <&4
}
while read -r line; do
    id=$(printf '%s' "$line" | sed 's/.*"id":\([0-9]*\).*/\1/')
    case $line in
    *'"method":"session/new"'*)
        socket=$(printf '%s' "$line" | sed 's/.*"mcp-proxy","\([^"]*\)".*/\1/')
        command=$(printf '%s' "$line" | sed 's/.*"command":"\([^"]*\)".*/\1/')
        rm -f to from && mkfifo to from
        "$command" mcp-proxy "$socket" <to >from &
        exec 3>to 4<from
        ask '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}'
        ask '{"jsonrpc":"2.0","id":2,"method":"tools/list"}'
        printf '{"id":%s,"result":{"sessionId":"s"}}\n' "$id"
        ;;
    *'"method":"session/prompt"'*)
        ask "$(cat call.json)"
        printf '%s\n' "$answer" >reply.json
        printf '{"id":%s,"result":{"stopReason":"end_turn"}}\n' "$id"
        ;;
    *) printf '{"id":%s,"result":{}}\n' "$id" ;;
    esac
done
