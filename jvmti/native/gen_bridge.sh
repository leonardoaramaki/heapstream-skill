#!/usr/bin/env bash
# Regenerate bridge.dex from java/dev/heapstream/HsBridge.java.
# Needs javac (JDK 8+) and d8 from the Android SDK build-tools.
# The committed bridge.dex must define the same classes/methods as this
# script's output; CI checks that with check_bridge.sh.
set -euo pipefail
HERE="$(cd "$(dirname "$0")" && pwd)"

find_d8() {
    if command -v d8 >/dev/null 2>&1; then command -v d8; return; fi
    for sdk in "${ANDROID_HOME:-}" "${ANDROID_SDK_ROOT:-}" "$HOME/Library/Android/sdk" "$HOME/Android/Sdk"; do
        [ -n "$sdk" ] && [ -d "$sdk/build-tools" ] || continue
        latest=$(ls -1 "$sdk/build-tools" | sort -V | tail -1)
        [ -x "$sdk/build-tools/$latest/d8" ] && { echo "$sdk/build-tools/$latest/d8"; return; }
    done
    echo ""
}
D8="$(find_d8)"
[ -n "$D8" ] || { echo "ERROR: d8 not found (install Android build-tools)"; exit 1; }
command -v javac >/dev/null || { echo "ERROR: javac not found"; exit 1; }

TMP="$(mktemp -d)"; trap 'rm -rf "$TMP"' EXIT
javac --release 8 -g:none -d "$TMP/classes" "$HERE/java/dev/heapstream/HsBridge.java"
mkdir -p "$TMP/out"
"$D8" --release --min-api 26 --output "$TMP/out" "$TMP/classes/dev/heapstream/HsBridge.class"
cp "$TMP/out/classes.dex" "$HERE/bridge.dex"
echo "OK: $HERE/bridge.dex ($(wc -c < "$HERE/bridge.dex" | tr -d ' ') bytes)"
