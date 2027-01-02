#!/usr/bin/env bash
# Local end-to-end test: starts the Pi server without a sound card
# (--null-audio) and the fakepc client on the same machine, streams for a
# few seconds and checks the latency the server measured.
#
# Usage: scripts/e2e-latency.sh [path/to/audiorelay] [seconds] [max_avg_us] [android-sim]
# With a 4th argument, the server is the Android engine simulator
# (audiorelay-android-sim) instead of the Pi service; fakepc stays the client.
set -euo pipefail
BIN=${1:-target/release/audiorelay}
SECS=${2:-8}
MAX_AVG=${3:-20000}
SIM=${4:-}
PORT=${PORT:-47950}

if [ -n "$SIM" ]; then
  LABEL="Android engine"
  AUDIORELAY_PASSWORD=ci-secret "$SIM" --port "$PORT" > server.log 2>&1 &
else
  LABEL="Pi service"
  AUDIORELAY_PASSWORD=ci-secret "$BIN" run --null-audio --no-realtime --port "$PORT" > server.log 2>&1 &
fi
SERVER=$!
trap 'kill $SERVER 2>/dev/null || true' EXIT
sleep 1

# Wrong password must be refused.
if "$BIN" fakepc --server "127.0.0.1:$PORT" --password wrong --seconds 3 --quiet | grep -q "ok=true"; then
  echo "FAIL: wrong password accepted"; exit 1
fi

OUT=$("$BIN" fakepc --server "127.0.0.1:$PORT" --password ci-secret --seconds "$SECS")
echo "$OUT"
cat server.log
RESULT=$(echo "$OUT" | grep '^RESULT')
echo "$RESULT" | grep -q "ok=true" || { echo "FAIL: no latency measured"; exit 1; }
AVG=$(echo "$RESULT" | sed -E 's/.*avg_us=([0-9]+).*/\1/')
LOST=$(echo "$RESULT" | sed -E 's/.* lost=([0-9]+).*/\1/')
echo "Average PC→receiver latency ($LABEL, software only, localhost): ${AVG} µs, lost packets: ${LOST}"
[ "$AVG" -lt "$MAX_AVG" ] || { echo "FAIL: average latency ${AVG} µs >= ${MAX_AVG} µs"; exit 1; }

# Same with compressed sound (what the PC sends when the Wi-Fi is weak):
# one packet per 10 ms, so about 10 ms more.
OUT=$("$BIN" fakepc --server "127.0.0.1:$PORT" --password ci-secret --seconds "$SECS" --compressed)
echo "$OUT" | tail -3
CRESULT=$(echo "$OUT" | grep '^RESULT')
echo "$CRESULT" | grep -q "ok=true" || { echo "FAIL: no latency measured with compressed sound"; exit 1; }
CAVG=$(echo "$CRESULT" | sed -E 's/.*avg_us=([0-9]+).*/\1/')
CLOST=$(echo "$CRESULT" | sed -E 's/.* lost=([0-9]+).*/\1/')
echo "Compressed: ${CAVG} µs, lost packets: ${CLOST}"
[ "$CAVG" -lt $((MAX_AVG + 15000)) ] || { echo "FAIL: compressed latency ${CAVG} µs too high"; exit 1; }
[ "$CLOST" -lt 50 ] || { echo "FAIL: ${CLOST} packets lost with compressed sound"; exit 1; }

# Restart asked by the PC. The Pi service must end (systemd starts it
# again, here this script does) and the sound must come back by itself;
# the Android engine must answer that it cannot.
"$BIN" fakepc --server "127.0.0.1:$PORT" --password ci-secret --seconds 12 --restart > restart.log &
FAKE=$!
if [ -n "$SIM" ]; then
  wait $FAKE || { cat restart.log; echo "FAIL: sound lost after a refused restart"; exit 1; }
  grep -q "^RESTART Refused" restart.log || { cat restart.log; echo "FAIL: restart not refused"; exit 1; }
  kill -0 $SERVER || { echo "FAIL: the Android engine stopped"; exit 1; }
else
  sleep 3.5
  if kill -0 $SERVER 2>/dev/null; then echo "FAIL: the service did not stop"; exit 1; fi
  AUDIORELAY_PASSWORD=ci-secret "$BIN" run --null-audio --no-realtime --port "$PORT" >> server.log 2>&1 &
  SERVER=$!
  wait $FAKE || { cat restart.log server.log; echo "FAIL: no sound after the restart"; exit 1; }
  grep -q "^RESTART Accepted" restart.log || { cat restart.log; echo "FAIL: restart not confirmed"; exit 1; }
fi
grep -E "^(RESTART|\[|RESULT)" restart.log
echo "### End-to-end latency, $LABEL (localhost, no sound card)" >> "${GITHUB_STEP_SUMMARY:-/dev/null}"
echo "\`$RESULT\`" >> "${GITHUB_STEP_SUMMARY:-/dev/null}"
