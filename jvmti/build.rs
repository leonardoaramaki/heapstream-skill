//! Links the static native archives (LSPlant, DexBuilder, Dobby, hs_shim)
//! produced by native/CMakeLists.txt into the agent cdylib.
//!
//! build.sh runs the CMake stage first and points HS_NATIVE_DIR at the
//! archive directory. A bare `cargo build --target <android>` without that
//! stage fails on purpose: an agent without probes must never be produced
//! silently. Host builds (unit tests) skip all of this.

use std::env;
use std::path::PathBuf;

fn main() {
    println!("cargo:rerun-if-env-changed=HS_NATIVE_DIR");
    println!("cargo:rerun-if-changed=native/lsplant_shim.cpp");
    println!("cargo:rerun-if-changed=native/lsplant_shim.h");
    println!("cargo:rerun-if-changed=native/bridge.dex");

    let target = env::var("TARGET").unwrap_or_default();
    if !target.contains("android") {
        return;
    }
    // `HS_SKIP_NATIVE=1 cargo check --target ...` type-checks the Rust side
    // without the native stage. Never used for real builds.
    println!("cargo:rerun-if-env-changed=HS_SKIP_NATIVE");
    if env::var("HS_SKIP_NATIVE").map_or(false, |v| v == "1") {
        println!("cargo:warning=HS_SKIP_NATIVE=1: not linking LSPlant archives (check-only build)");
        return;
    }

    let abi = match target.as_str() {
        "aarch64-linux-android" => "arm64-v8a",
        "armv7-linux-androideabi" => "armeabi-v7a",
        "x86_64-linux-android" => "x86_64",
        "i686-linux-android" => "x86",
        other => panic!("unsupported Android target {other}"),
    };

    let dir = env::var("HS_NATIVE_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| {
            PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap())
                .join("target")
                .join("native")
                .join(abi)
        });

    // Link order matters for static archives: dependents first.
    let archives = ["hs_shim", "lsplant_static", "dex_builder_static", "dobby"];
    let missing: Vec<_> = archives
        .iter()
        .filter(|a| !dir.join(format!("lib{a}.a")).exists())
        .collect();
    if !missing.is_empty() {
        panic!(
            "\n\nheapstream agent: native archives missing in {}: {:?}\n\
             Run jvmti/build.sh (it runs the CMake stage that builds LSPlant, \
             DexBuilder, Dobby and the shim, then invokes cargo).\n\
             Requires CMake >= 3.28, Ninja and NDK r29+.\n\n",
            dir.display(),
            missing
        );
    }

    println!("cargo:rustc-link-search=native={}", dir.display());
    for a in archives {
        println!("cargo:rustc-link-lib=static={a}");
    }
    // C++ runtime (static, so the app needs no libc++_shared.so) and the
    // system libs the archives depend on.
    for lib in ["c++_static", "c++abi", "z", "log", "dl", "m"] {
        println!("cargo:rustc-link-lib={lib}");
    }
    // clang's compiler-rt builtins (Dobby needs __clear_cache). rustc passes
    // -nodefaultlibs, so the driver won't add them; build.sh resolves the
    // archive with `clang -print-libgcc-file-name`.
    println!("cargo:rerun-if-env-changed=HS_BUILTINS");
    match env::var("HS_BUILTINS") {
        Ok(p) if !p.is_empty() && std::path::Path::new(&p).exists() => {
            println!("cargo:rustc-link-arg={p}");
        }
        _ => println!(
            "cargo:warning=HS_BUILTINS not set: libheapstream.so may fail to dlopen \
             (undefined __clear_cache). Build through jvmti/build.sh."
        ),
    }
    // Keep LSPlant's default-visibility API and the C++ runtime out of the
    // agent's export table; only Agent_OnAttach should be visible.
    println!("cargo:rustc-link-arg=-Wl,--exclude-libs,ALL");
}
