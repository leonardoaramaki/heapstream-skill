#!/usr/bin/env bash
#
# Build libheapstream.so (Rust) for Android (arm64-v8a + x86_64 by default,
# armeabi-v7a on request).
#
# Prerequisites:
#   - Rust toolchain (rustup + cargo) with the Android targets installed
#     (the script runs `rustup target add` automatically when rustup exists)
#   - ANDROID_NDK_HOME or ANDROID_NDK set, or an NDK under the usual SDK dirs
#     (only the NDK's clang is used, as the cross-linker)
#
# Usage:
#   ./build.sh              # build arm64-v8a + x86_64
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

if ! command -v cargo >/dev/null 2>&1; then
    echo "ERROR: cargo not found. Install Rust via https://rustup.rs"
    exit 1
fi

# NDK prebuilt host tag (arm64 macs also use darwin-x86_64)
case "$(uname -s)" in
    Darwin) HOST_TAG="darwin-x86_64" ;;
    Linux)  HOST_TAG="linux-x86_64" ;;
    *) echo "ERROR: unsupported host $(uname -s)"; exit 1 ;;
esac
NDK_BIN="$NDK_DIR/toolchains/llvm/prebuilt/$HOST_TAG/bin"
if [ ! -d "$NDK_BIN" ]; then
    echo "ERROR: NDK toolchain bin not found at $NDK_BIN"
    exit 1
fi

echo "Using NDK: $NDK_DIR"
echo "Using cargo: $(cargo --version)"

API_LEVEL=26

# abi -> (rust target triple, NDK clang prefix)
triple_for_abi() {
    case "$1" in
        arm64-v8a)   echo "aarch64-linux-android" ;;
        armeabi-v7a) echo "armv7-linux-androideabi" ;;
        x86_64)      echo "x86_64-linux-android" ;;
        *) echo "" ;;
    esac
}

clang_for_abi() {
    case "$1" in
        arm64-v8a)   echo "$NDK_BIN/aarch64-linux-android${API_LEVEL}-clang" ;;
        armeabi-v7a) echo "$NDK_BIN/armv7a-linux-androideabi${API_LEVEL}-clang" ;;
        x86_64)      echo "$NDK_BIN/x86_64-linux-android${API_LEVEL}-clang" ;;
        *) echo "" ;;
    esac
}

# --- Build for each ABI ---
ABIS=("arm64-v8a" "x86_64")
if [ $# -gt 0 ]; then
    ABIS=("$1")
fi

for abi in "${ABIS[@]}"; do
    triple="$(triple_for_abi "$abi")"
    clang="$(clang_for_abi "$abi")"
    if [ -z "$triple" ]; then
        echo "ERROR: unknown ABI '$abi' (expected arm64-v8a, armeabi-v7a, or x86_64)"
        exit 1
    fi
    if [ ! -x "$clang" ]; then
        echo "ERROR: NDK clang not found at $clang"
        exit 1
    fi

    echo ""
    echo "=== Building for $abi ($triple) ==="

    if command -v rustup >/dev/null 2>&1; then
        if ! rustup target list --installed | grep -qx "$triple"; then
            echo "Installing Rust target $triple..."
            rustup target add "$triple"
        fi
    fi

    # Cargo linker env var: CARGO_TARGET_<TRIPLE>_LINKER with - -> _ upper.
    linker_var="CARGO_TARGET_$(echo "$triple" | tr 'a-z-' 'A-Z_')_LINKER"

    # 16 KiB page alignment keeps the .so loadable on Android 15+ devices.
    env "$linker_var=$clang" \
        RUSTFLAGS="${RUSTFLAGS:-} -C link-arg=-Wl,-z,max-page-size=16384" \
        cargo build --release \
        --manifest-path "$SCRIPT_DIR/Cargo.toml" \
        --target "$triple"

    out_dir="$BUILD_ROOT/$abi"
    mkdir -p "$out_dir"
    cp "$SCRIPT_DIR/target/$triple/release/libheapstream.so" "$out_dir/libheapstream.so"

    so_path="$out_dir/libheapstream.so"
    size=$(wc -c < "$so_path" | tr -d ' ')
    echo "OK: $so_path ($size bytes)"
done

echo ""
echo "Done. Libraries:"
find "$BUILD_ROOT" -name "libheapstream.so" -exec ls -lh {} \;
