#!/usr/bin/env bash
#
# Build libheapstream.so (Rust) for Android (arm64-v8a + x86_64 by default,
# armeabi-v7a on request).
#
# Prerequisites:
#   - Rust toolchain (rustup + cargo) with the Android targets installed
#     (the script runs `rustup target add` automatically when rustup exists)
#   - ANDROID_NDK_HOME or ANDROID_NDK set, or an NDK under the usual SDK dirs
#     (r29 or newer: LSPlant is C++23 with C++20 modules and pins r29 itself)
#   - CMake >= 3.28 and Ninja, for the native stage (LSPlant, DexBuilder,
#     Dobby and the C shim are built as static archives and linked into the
#     Rust cdylib)
#   - git submodules initialised (the script does this when they are empty)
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

# --- Native-stage toolchain checks ---
ndk_major="$(sed -n 's/^Pkg.Revision *= *\([0-9]*\).*/\1/p' "$NDK_DIR/source.properties" 2>/dev/null || echo 0)"
if [ "${ndk_major:-0}" -lt 29 ]; then
    echo "ERROR: NDK r29 or newer is required (found r${ndk_major:-?} at $NDK_DIR)."
    echo "       LSPlant is C++23 (static lambdas, consteval) and pins NDK r29 itself."
    exit 1
fi
if ! command -v cmake >/dev/null 2>&1; then
    echo "ERROR: cmake not found (>= 3.28 required)."; exit 1
fi
cmake_ver="$(cmake --version | sed -n 's/^cmake version \([0-9.]*\).*/\1/p')"
if [ "$(printf '%s\n3.28\n' "$cmake_ver" | sort -V | head -1)" != "3.28" ]; then
    echo "ERROR: cmake >= 3.28 required (found $cmake_ver)."; exit 1
fi
if ! command -v ninja >/dev/null 2>&1; then
    echo "ERROR: ninja not found (brew install ninja / apt-get install ninja-build)."
    echo "       CMake needs the Ninja generator for C++20 modules."
    exit 1
fi
if [ ! -f "$SCRIPT_DIR/third_party/LSPlant/lsplant/src/main/jni/CMakeLists.txt" ] \
   || [ ! -f "$SCRIPT_DIR/third_party/LSPlant/lsplant/src/main/jni/external/dex_builder/CMakeLists.txt" ] \
   || [ ! -f "$SCRIPT_DIR/third_party/LSPlant/lsplant/src/main/jni/external/dex_builder/external/parallel_hashmap/CMakeLists.txt" ] \
   || [ ! -f "$SCRIPT_DIR/third_party/Dobby/CMakeLists.txt" ]; then
    echo "Initialising git submodules (LSPlant, DexBuilder, Dobby)..."
    # Not --recursive: LSPlant's test-only nested submodules use private
    # ssh URLs. Only DexBuilder is needed.
    git -C "$SCRIPT_DIR/.." submodule update --init -- jvmti/third_party/LSPlant jvmti/third_party/Dobby
    git -C "$SCRIPT_DIR/third_party/LSPlant" submodule update --init lsplant/src/main/jni/external/dex_builder
    git -C "$SCRIPT_DIR/third_party/LSPlant/lsplant/src/main/jni/external/dex_builder" submodule update --init
fi

# Local patches to third-party sources (see native/patches/*.patch for why).
# Idempotent: skip a patch that is already applied.
for p in "$SCRIPT_DIR"/native/patches/lsplant-*.patch; do
    [ -f "$p" ] || continue
    if git -C "$SCRIPT_DIR/third_party/LSPlant" apply --check --reverse "$p" >/dev/null 2>&1; then
        continue  # already applied
    fi
    echo "Applying $(basename "$p") to LSPlant"
    git -C "$SCRIPT_DIR/third_party/LSPlant" apply "$p"
done

echo "Using NDK: $NDK_DIR (r$ndk_major)"
echo "Using cargo: $(cargo --version)"
echo "Using cmake: $cmake_ver, ninja: $(ninja --version)"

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

    # --- Native stage: LSPlant + DexBuilder + Dobby + shim as static archives ---
    native_build="$SCRIPT_DIR/target/native-build/$abi"
    native_out="$SCRIPT_DIR/target/native/$abi"
    mkdir -p "$native_build"
    cmake -S "$SCRIPT_DIR/native" -B "$native_build" -G Ninja \
        -DCMAKE_TOOLCHAIN_FILE="$NDK_DIR/build/cmake/android.toolchain.cmake" \
        -DANDROID_ABI="$abi" \
        -DANDROID_PLATFORM="android-$API_LEVEL" \
        -DANDROID_STL=c++_static \
        -DCMAKE_BUILD_TYPE=Release \
        -DCMAKE_CXX_FLAGS="-fvisibility=hidden -fvisibility-inlines-hidden" \
        -DCMAKE_C_FLAGS="-fvisibility=hidden" > "$native_build.configure.log" 2>&1 \
        || { cat "$native_build.configure.log"; echo "ERROR: cmake configure failed for $abi"; exit 1; }
    cmake --build "$native_build" --target hs_archives \
        || { echo "ERROR: native stage failed for $abi"; exit 1; }
    mkdir -p "$native_out"
    cp "$native_build"/archives/*.a "$native_out/"
    echo "Native archives: $(ls "$native_out" | tr '\n' ' ')"

    # Cargo linker env var: CARGO_TARGET_<TRIPLE>_LINKER with - -> _ upper.
    linker_var="CARGO_TARGET_$(echo "$triple" | tr 'a-z-' 'A-Z_')_LINKER"

    # 16 KiB page alignment keeps the .so loadable on Android 15+ devices.
    # compiler-rt builtins (e.g. __clear_cache used by Dobby): rustc links with
    # -nodefaultlibs, so clang's implicit builtins archive must be named.
    builtins="$("$clang" -print-libgcc-file-name 2>/dev/null || true)"
    env "$linker_var=$clang" \
        HS_NATIVE_DIR="$native_out" \
        HS_BUILTINS="$builtins" \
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
