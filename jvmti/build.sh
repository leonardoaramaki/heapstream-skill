#!/usr/bin/env bash
#
# Build libheapstream.so for Android (arm64-v8a + x86_64).
#
# Prerequisites:
#   - ANDROID_NDK_HOME or ANDROID_NDK set, or ndk-build on PATH
#   - cmake 3.10+
#
# Usage:
#   ./build.sh              # build both ABIs
#   ./build.sh arm64-v8a    # build one ABI
#
# Output:
#   build/<abi>/libheapstream.so

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
BUILD_ROOT="$SCRIPT_DIR/build"

# --- Locate NDK ---
find_ndk() {
    if [ -n "${ANDROID_NDK_HOME:-}" ] && [ -d "$ANDROID_NDK_HOME" ]; then
        echo "$ANDROID_NDK_HOME"
        return
    fi
    if [ -n "${ANDROID_NDK:-}" ] && [ -d "$ANDROID_NDK" ]; then
        echo "$ANDROID_NDK"
        return
    fi
    # Try common SDK locations
    for sdk_dir in \
        "$HOME/Library/Android/sdk" \
        "$HOME/Android/Sdk" \
        "${ANDROID_HOME:-/nonexistent}"; do
        if [ -d "$sdk_dir/ndk" ]; then
            # Pick the latest installed NDK version
            latest=$(ls -1 "$sdk_dir/ndk" 2>/dev/null | sort -V | tail -1)
            if [ -n "$latest" ]; then
                echo "$sdk_dir/ndk/$latest"
                return
            fi
        fi
    done
    echo ""
}

NDK_DIR="$(find_ndk)"
if [ -z "$NDK_DIR" ]; then
    echo "ERROR: Cannot find Android NDK."
    echo "Set ANDROID_NDK_HOME or install via Android Studio SDK Manager."
    exit 1
fi

TOOLCHAIN="$NDK_DIR/build/cmake/android.toolchain.cmake"
if [ ! -f "$TOOLCHAIN" ]; then
    echo "ERROR: NDK toolchain not found at $TOOLCHAIN"
    exit 1
fi

echo "Using NDK: $NDK_DIR"

# --- Build for each ABI ---
ABIS=("arm64-v8a" "x86_64")
if [ $# -gt 0 ]; then
    ABIS=("$1")
fi

for abi in "${ABIS[@]}"; do
    echo ""
    echo "=== Building for $abi ==="
    build_dir="$BUILD_ROOT/$abi"
    mkdir -p "$build_dir"

    cmake -S "$SCRIPT_DIR" -B "$build_dir" \
        -DCMAKE_TOOLCHAIN_FILE="$TOOLCHAIN" \
        -DANDROID_ABI="$abi" \
        -DANDROID_PLATFORM=android-26 \
        -DCMAKE_BUILD_TYPE=Release

    cmake --build "$build_dir" --parallel

    so_path="$build_dir/libheapstream.so"
    if [ -f "$so_path" ]; then
        size=$(wc -c < "$so_path" | tr -d ' ')
        echo "OK: $so_path ($size bytes)"
    else
        echo "ERROR: build failed for $abi"
        exit 1
    fi
done

echo ""
echo "Done. Libraries:"
find "$BUILD_ROOT" -name "libheapstream.so" -exec ls -lh {} \;
