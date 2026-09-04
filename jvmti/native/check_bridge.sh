#!/usr/bin/env bash
# Verify that the committed bridge.dex matches java/dev/heapstream/HsBridge.java.
#
# Different d8/javac versions produce byte-different dex files for the same
# source (header checksum, string/map ordering), so instead of a byte compare
# this regenerates the dex and diffs the *definitions* — package, class,
# fields, methods and signatures — as printed by dexdump's XML listing.
set -euo pipefail
HERE="$(cd "$(dirname "$0")" && pwd)"

find_tool() {
    local name="$1"
    if command -v "$name" >/dev/null 2>&1; then command -v "$name"; return; fi
    for sdk in "${ANDROID_HOME:-}" "${ANDROID_SDK_ROOT:-}" "$HOME/Library/Android/sdk" "$HOME/Android/Sdk"; do
        [ -n "$sdk" ] && [ -d "$sdk/build-tools" ] || continue
        latest=$(ls -1 "$sdk/build-tools" | sort -V | tail -1)
        [ -x "$sdk/build-tools/$latest/$name" ] && { echo "$sdk/build-tools/$latest/$name"; return; }
    done
    echo ""
}
DEXDUMP="$(find_tool dexdump)"
[ -n "$DEXDUMP" ] || { echo "ERROR: dexdump not found (install Android build-tools)"; exit 1; }

TMP="$(mktemp -d)"; trap 'rm -rf "$TMP"' EXIT
cp "$HERE/bridge.dex" "$TMP/committed.dex"
# Regenerate into a scratch copy of the source tree so the committed file is untouched.
mkdir -p "$TMP/native"
cp -R "$HERE/java" "$TMP/native/java"
cp "$HERE/gen_bridge.sh" "$TMP/native/gen_bridge.sh"
"$TMP/native/gen_bridge.sh" >/dev/null
"$DEXDUMP" -l xml "$TMP/committed.dex" > "$TMP/committed.xml"
"$DEXDUMP" -l xml "$TMP/native/bridge.dex" > "$TMP/regenerated.xml"
if diff -u "$TMP/committed.xml" "$TMP/regenerated.xml"; then
    echo "OK: bridge.dex definitions match HsBridge.java"
else
    echo "ERROR: jvmti/native/bridge.dex is stale: run jvmti/native/gen_bridge.sh and commit"
    exit 1
fi
