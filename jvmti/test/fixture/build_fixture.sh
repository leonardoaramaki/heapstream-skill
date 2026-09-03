#!/usr/bin/env bash
# Build and install the debuggable fixture app (no Gradle: aapt2 + javac + d8
# + apksigner from the Android SDK). Usage: build_fixture.sh [serial]
set -euo pipefail
HERE="$(cd "$(dirname "$0")" && pwd)"
SDK="${ANDROID_HOME:-${ANDROID_SDK_ROOT:-$HOME/Library/Android/sdk}}"
BT="$SDK/build-tools/$(ls -1 "$SDK/build-tools" | sort -V | tail -1)"
PLATFORM="$SDK/platforms/$(ls -1 "$SDK/platforms" | sort -V | tail -1)"
OUT="$HERE/build"; rm -rf "$OUT"; mkdir -p "$OUT/classes"
KS="$OUT/debug.keystore"

"$BT/aapt2" link -o "$OUT/base.apk" --manifest "$HERE/AndroidManifest.xml" -I "$PLATFORM/android.jar" \
    --min-sdk-version 26 --target-sdk-version 34
javac --release 8 -cp "$PLATFORM/android.jar" -d "$OUT/classes" "$HERE"/src/dev/heapstream/fixture/*.java
"$BT/d8" --release --min-api 26 --lib "$PLATFORM/android.jar" --output "$OUT" "$OUT"/classes/dev/heapstream/fixture/*.class
(cd "$OUT" && zip -q -j base.apk classes.dex)
"$BT/zipalign" -p -f 4 "$OUT/base.apk" "$OUT/aligned.apk"
keytool -genkeypair -keystore "$KS" -alias fixture -keyalg RSA -keysize 2048 -validity 10000 \
    -storepass fixture -keypass fixture -dname "CN=heapstream fixture" >/dev/null 2>&1
"$BT/apksigner" sign --ks "$KS" --ks-pass pass:fixture --key-pass pass:fixture --out "$OUT/fixture.apk" "$OUT/aligned.apk"
echo "OK: $OUT/fixture.apk"
ADB=(adb); [ -n "${1:-}" ] && ADB=(adb -s "$1")
"${ADB[@]}" install -r "$OUT/fixture.apk"
"${ADB[@]}" shell am start -W -n dev.heapstream.fixture/.MainActivity | grep -E 'Status|Error' || true
