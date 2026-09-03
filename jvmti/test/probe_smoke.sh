#!/usr/bin/env bash
# Device smoke test for the probe engine. Needs a booted emulator/device with
# a debuggable target app (or root) in the foreground, and the CLI built.
#
#   jvmti/test/probe_smoke.sh <package> [serial]
#
# Talks the raw protocol over the adb-forwarded socket so it exercises the
# agent independently of the CLI's probe command:
#   attach → PROBE_ADD Choreographer.doFrame → PROBE_STREAM 5 s → expect ≥ 1
#   event → PROBE_STOP → PROBE_CLEAR → PING → app still responsive.
set -euo pipefail
PKG="${1:?usage: probe_smoke.sh <package> [serial]}"
SERIAL="${2:-${ANDROID_SERIAL:-}}"
ADB=(adb); [ -n "$SERIAL" ] && ADB=(adb -s "$SERIAL")
HERE="$(cd "$(dirname "$0")/../.." && pwd)"
PORT="${HEAPSTREAM_PORT:-19876}"

echo "== attach"
# Self-contained attach (mirrors the CLI, without depending on it): push the
# freshly built agent into the app's code_cache via run-as, attach-agent.
ABI="$("${ADB[@]}" shell getprop ro.product.cpu.abi | tr -d '\r')"
SO="$HERE/jvmti/build/$ABI/libheapstream.so"
[ -f "$SO" ] || { echo "missing $SO (run jvmti/build.sh $ABI)"; exit 1; }
PID="$("${ADB[@]}" shell pidof "$PKG" | tr -d '\r' | awk '{print $1}')"
[ -n "$PID" ] || { echo "$PKG is not running"; exit 1; }
"${ADB[@]}" forward "tcp:$PORT" localabstract:heapstream >/dev/null
if ! (exec 3<>"/dev/tcp/127.0.0.1/$PORT" && printf 'PING\n' >&3 && IFS= read -r -t 2 l <&3 && [ "$l" = PONG ]) 2>/dev/null; then
  "${ADB[@]}" push "$SO" /data/local/tmp/libheapstream.so >/dev/null
  "${ADB[@]}" shell run-as "$PKG" cp /data/local/tmp/libheapstream.so "/data/data/$PKG/code_cache/libheapstream.so.staging"
  "${ADB[@]}" shell run-as "$PKG" chmod 755 "/data/data/$PKG/code_cache/libheapstream.so.staging"
  "${ADB[@]}" shell run-as "$PKG" mv "/data/data/$PKG/code_cache/libheapstream.so.staging" "/data/data/$PKG/code_cache/libheapstream.so"
  "${ADB[@]}" shell cmd activity attach-agent "$PID" "/data/data/$PKG/code_cache/libheapstream.so"
  sleep 1
fi

# Poor man's client: bash /dev/tcp with a fixed dialogue.
exec 3<>"/dev/tcp/127.0.0.1/$PORT"
send() { printf '%s\n' "$1" >&3; }
recv() { local l; IFS= read -r -t "${2:-10}" l <&3 || { echo "TIMEOUT waiting for $1"; exit 1; }; printf '%s\n' "$l"; }

send PING; r=$(recv PING); [ "$r" = PONG ] || { echo "bad PING: $r"; exit 1; }

echo "== PROBE_ADD Choreographer.doFrame"
send "PROBE_ADD android.view.Choreographer doFrame slow_us=16000 stack=8 label=frame"
r=$(recv PROBE_ADD 30); echo "   $r"; [[ "$r" == OK* ]] || exit 1

echo "== PROBE_STREAM (5 s; touch the screen if nothing arrives)"
send PROBE_STREAM
r=$(recv PROBE_STREAM); echo "   $r"; [[ "$r" == OK* ]] || exit 1
events=0; end=$((SECONDS+5))
# Make sure frames happen: a couple of swipes in the background.
( for i in 1 2 3; do "${ADB[@]}" shell input swipe 500 1500 500 700 300 >/dev/null 2>&1; sleep 1; done ) &
while [ $SECONDS -lt $end ]; do
  if IFS= read -r -t 1 l <&3; then
    case "$l" in P*) events=$((events+1));; MEM*) ;; *) echo "   $l";; esac
  fi
done
send PROBE_STOP
while IFS= read -r -t 10 l <&3; do
  case "$l" in P*) events=$((events+1));; END*) echo "   $l"; break;; esac
done
echo "   events=$events"
[ "$events" -ge 1 ] || { echo "FAIL: no probe events (is $PKG in the foreground and drawing?)"; exit 1; }

echo "== PROBE_CLEAR"
send PROBE_CLEAR; r=$(recv PROBE_CLEAR 30); echo "   $r"; [[ "$r" == OK* ]] || exit 1
send PING; [ "$(recv PING)" = PONG ] || exit 1
send QUIT; recv QUIT >/dev/null || true
exec 3>&-

echo "== app still responsive"
"${ADB[@]}" shell dumpsys activity top 2>/dev/null | grep -q "$PKG" && echo "   $PKG still on top" || echo "   (could not confirm foreground app; check manually)"
echo "OK"
