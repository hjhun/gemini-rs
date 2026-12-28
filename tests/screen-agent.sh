#!/bin/sh
# A stand-in for gemini-cli's screen: it draws a footer, writes a great deal,
# waits to be resized and ends at once.
if [ "$1" = extensions ]; then
    mkdir -p "$HOME/.gemini/extensions/gemini-rs"
    printf '{"source":"%s","type":"link"}' "$3" >"$HOME/.gemini/extensions/gemini-rs/.gemini-extension-install.json"
    printf '{"store":{"gemini-rs":{"hash":"ok","signature":"ok"}},"signature":"ok"}' >"$HOME/.gemini/extension-integrity.json"
    exit 0
fi
[ -t 1 ] && [ -t 2 ] || echo "not a terminal"
i=0
while [ $i -lt 3000 ]; do
    echo "line $i ........................................"
    i=$((i + 1))
done
size=$(stty size)
printf '\033[?2026h\r\n /model             context\r\n gemini-3.8-flash   34%% used\r\n\033[2A\033[?2026l'
printf '\033[2B\nready %s\n' "$size" >&2
n=0
while [ "$(stty size)" = "$size" ] && [ $n -lt 100 ]; do
    sleep 0.1
    n=$((n + 1))
done
echo "resized $(stty size)"
echo "the end"
