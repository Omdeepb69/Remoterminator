#!/bin/bash
# Runs both end-to-end suites at once against an isolated session. usage: run.sh [DIR]
cd "$(dirname "$0")"; D=${1:-$(mktemp -d)}
./session.sh stop "$D"; sleep .5; ./session.sh start "$D" || exit 1
timeout 85 python3 test_core.py "$D" > "$D/core.out" 2>&1 & C=$!
sleep 2.5; timeout 85 python3 test_desktop.py "$D" > "$D/desktop.out" 2>&1; R=$?
wait $C || R=1
echo "== desktop"; tail -25 "$D/desktop.out"; echo "== core"; tail -25 "$D/core.out"; echo "== agent log"; tail -6 "$D/agent.log"
./session.sh stop "$D"; exit $R
