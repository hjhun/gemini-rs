#!/bin/sh
# An agent that never answers. It notes its process id in the directory it runs
# in, and notes it too if asked to stop.
trap 'echo asked >asked; exit 0' TERM
echo $$ >pid
while :; do sleep 0.1; done
