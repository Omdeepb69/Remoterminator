#!/bin/bash
# Runs the app's own code and screens against a real agent. usage: [AGENT=binary] app.sh DIR
cd "$(dirname "$0")"; D=${1:?usage: app.sh DIR}; BIN=${AGENT:-$PWD/../agent/target/release/remoterminator}
G=${GRADLE:-../android/gradlew}
for n in 1 2; do
  mkdir -p "$D/a$n/config"; echo "{\"bind\":[\"127.0.0.1\"],\"port\":4792$n,\"name\":\"HP Laptop\",\"keep_awake_on_ac\":false}" > "$D/a$n/config/config.json"
  RT_HOME=$D/a$n "$BIN" run > "$D/a$n/log" 2>&1 & PIDS[$n]=$!
done
trap 'kill -CONT ${PIDS[2]}; kill ${PIDS[1]} ${PIDS[2]}' EXIT
sleep 1.2
for n in 1 2; do RT_HOME=$D/a$n "$BIN" pair > "$D/a$n/pair" & done
sleep .5; mkdir -p "$D/shots"
export RT_LINK=$(grep ^remoterminator: "$D/a1/pair") RT_LINK2=$(grep ^remoterminator: "$D/a2/pair") RT_PID=${PIDS[2]} RT_SHOTS=$D/shots
"$G" -p ../android -q --console=plain :app:testDebugUnitTest --rerun; R=$?
grep -hoE '<testsuite name="[^"]*" tests="[0-9]+" skipped="[0-9]+" failures="[0-9]+" errors="[0-9]+"' ../android/app/build/test-results/testDebugUnitTest/*.xml
exit $R
