#!/bin/sh
# A stand-in for the interactive gemini: it links extensions, and when it runs it
# starts the extension's server as gemini would and makes the calls in calls.jsonl.
if [ "$1" = extensions ]; then
    case $2 in
    link)
        mkdir -p "$HOME/.gemini/extensions/gemini-rs"
        printf '{"source":"%s","type":"link"}' "$3" >"$HOME/.gemini/extensions/gemini-rs/.gemini-extension-install.json"
        printf '{"store":{"gemini-rs":{"hash":"ok","signature":"ok"}},"signature":"ok"}' >"$HOME/.gemini/extension-integrity.json"
        echo linked >>"$HOME/links"
        ;;
    uninstall) rm -rf "$HOME/.gemini/extensions/gemini-rs" ;;
    esac
    exit 0
fi
printf '%s\n' "$@" >args
cat "${GEMINI_SYSTEM_MD:-/dev/null}" >system.md
printf '%s' "$GEMINI_RS_SOCKET" >socket
printf '%s' "$GEMINI_FORCE_FILE_STORAGE" >"$HOME/force_file_storage"
previous=
for arg in "$@"; do
    [ "$previous" = --policy ] && [ -f "$arg" ] && cat "$arg" >policy.toml
    previous=$arg
done
source=$(sed 's/.*"source":"\([^"]*\)".*/\1/' "$HOME/.gemini/extensions/gemini-rs/.gemini-extension-install.json")
command=$(sed 's/.*"command":"\([^"]*\)".*/\1/' "$source/gemini-extension.json")
rm -f to from && mkfifo to from
"$command" mcp-proxy <to >from &
exec 3>to 4<from
# What comes before the answer, such as progress, has no id.
ask() {
    printf '%s\n' "$1" >&3
    while IFS= read -r answer <&4; do
        printf '%s\n' "$answer"
        case $answer in *'"id":'*) break ;; esac
    done
}
: >replies.jsonl
ask '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}' >/dev/null
ask '{"jsonrpc":"2.0","id":2,"method":"tools/list"}' >>replies.jsonl
# A line "sh ..." is run instead, as what happens around the calls: the user,
# gemini-cli's hooks. $command is gemini-rs, fd 3 and 4 its tools.
while IFS= read -r call; do
    case $call in
    'sh '*) eval "${call#sh }" ;;
    *) ask "$call" >>replies.jsonl ;;
    esac
done <calls.jsonl