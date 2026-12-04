#!/bin/bash
# Run tools/parity_probe.py: a reference readsb in Docker with readsb-main's
# flags beside a fresh aggd, on loopback ports 47xxx and 48xxx.
#   tools/parity_probe.sh AGGD_BINARY RUN [GROUPS] > out.txt
# IMG overrides the reference image; W the work directory.
HERE=$(cd "$(dirname "$0")" && pwd)
IMG=${IMG:-ghcr.io/sdr-enthusiasts/docker-tar1090:latest}
W=${W:-$(mktemp -d)}
BIN=$1; RUN=${2:-0}; GRPS=${3:-ABCDEFGHIJKMR}
docker rm -f aggd-parity-ref >/dev/null 2>&1
for d in ref refhist cand candhist; do rm -rf "$W/$d"; mkdir -p "$W/$d"; chmod 777 "$W/$d"; done
# readsb dials its MLAT connector out; socat joins that to a port the probe can reach
docker run -d --rm --name aggd-parity-ref -p 127.0.0.1:47004:47004 -p 127.0.0.1:47033:47033 -p 127.0.0.1:47104:47104 \
  -v "$W/ref":/run/readsb -v "$W/refhist":/var/globe_history --entrypoint sh "$IMG" -c \
  'socat TCP-LISTEN:47105,bind=127.0.0.1,reuseaddr TCP-LISTEN:47104,reuseaddr & exec readsb --net --net-only --quiet --net-bi-port=47004 --net-sbs-in-port=47033 --net-connector=127.0.0.1,47105,sbs_in_mlat --forward-mlat --write-json=/run/readsb --write-json-every=1 --json-reliable=2 --write-globe-history=/var/globe_history --json-trace-interval=30' >/dev/null
python3 -I "$HERE/parity_probe.py" 127.0.0.1:47004 127.0.0.1:47033 127.0.0.1:47104 "$W/ref/aircraft.json" \
  127.0.0.1:48004 127.0.0.1:48033 127.0.0.1:48105 "$W/cand/aircraft.json" \
  "$(dirname "$BIN")/aggbench" "$RUN" "$GRPS" &
PP=$!
sleep 1
"$BIN" --net-bi-port 48004 --net-sbs-in-port 48033 --net-connector 127.0.0.1,48105,sbs_in_mlat --forward-mlat \
  --http-port 48080 --write-json "$W/cand" --write-json-every 1 --json-reliable 2 \
  --write-globe-history "$W/candhist" --json-trace-interval 30 > "$W/aggd.log" 2>&1 &
AP=$!
wait $PP
kill $AP
docker rm -f aggd-parity-ref >/dev/null 2>&1
