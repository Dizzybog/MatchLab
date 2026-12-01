#!/bin/bash
# usage: SIM=<dir with data/metadata.sqlite3> run.sh <binary> <label> <outdir>
# Cold-starts MatchLab on the snapshot, replays titles.txt twice (pass1, pass2)
# and prints the server CPU ticks spent on the load (excluding startup).
BIN=$1; L=$2; OUT=$3; HERE=$(cd "$(dirname "$0")" && pwd); cd "${SIM:?set SIM}"
if curl -s -o /dev/null 127.0.0.1:8765/health/live; then echo "port busy"; exit 1; fi
MATCHLAB_DB=$PWD/data/metadata.sqlite3 MATCHLAB_HOST=127.0.0.1:8765 \
MATCHLAB_HISTORY_DB=$PWD/data/hist-$L.sqlite3 MATCHLAB_METADATA_REFRESH_HOURS=720 \
MATCHLAB_MAX_CONCURRENT_MATCHES=4 RUST_LOG=warn "$BIN" > "$OUT/log-$L.txt" 2>&1 &
PID=$!
trap 'kill $PID 2>/dev/null; wait $PID 2>/dev/null' EXIT
until [ "$(curl -s -o /dev/null -w '%{http_code}' 127.0.0.1:8765/health/ready)" = 200 ]; do sleep 0.5; done
read -r -a st0 < /proc/$PID/stat
python3 "$HERE/load.py" http://127.0.0.1:8765 titles.txt "$OUT/$L-pass1.json" "${CONC:-4}"
python3 "$HERE/load.py" http://127.0.0.1:8765 titles.txt "$OUT/$L-pass2.json" "${CONC:-4}"
read -r -a st < /proc/$PID/stat
echo "cpu_ticks $(( ${st[13]} + ${st[14]} - ${st0[13]} - ${st0[14]} ))"
