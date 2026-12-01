#!/bin/sh
# Entry of a benchmark container. Runs as root only to hand the files the runner copied in
# (docker cp creates them as root) to the agent user, then runs the agent as that user.
# After it, /bench/after.sh (usage export) runs as the same user; its output is not streamed.
chmod +x /bench/bubblepaw 2>/dev/null
chown -R bench:bench /work /bench
sh -c 'echo $$ > /tmp/agent.pid; exec setpriv --reuid=bench --regid=bench --init-groups -- "$@"' sh "$@" &
agent=$!
wait "$agent"
rc=$?
if [ -f /bench/after.sh ]; then
  setpriv --reuid=bench --regid=bench --init-groups -- sh /bench/after.sh >/dev/null 2>&1
fi
exit "$rc"
