# LSPlant performance probes — design

Date: 2026-09-03
Status: approved for planning
Scope: heapstream agent (`jvmti/`), CLI (`cli/`), skill (`SKILL.md`, `core/recipes/`), build and CI

## Goal

Turn heapstream from a memory inspector into a performance-bottleneck finder by
adding precise, low-overhead method probes built on LSPlant. A probe measures a
named Java method every time it runs: how often, how long in wall and CPU time,
on which thread, with what inputs, how much it allocated, and whether the work
was redundant. The CLI classifies each probed target as blocking, compute,
redundant, allocation-heavy or Compose-unstable and ranks them.

The JVMTI sampling profiler ("hotspots") is a separate follow-up spec. This
design does not depend on it.

## Non-goals

- Hooking non-debuggable apps. LSPatch or any APK repackaging is out of scope;
  heapstream stays attach-only on debuggable apps or rooted devices.
- Absolute timings comparable to release builds. Debuggable ART runs with
  different optimizations and hooked methods carry overhead. The tool reports
  ranked and relative numbers.
- A sample app in the repo. Validation runs against the user's debug build on
  the Pixel 8a AVD.
- Field writes, argument-taking `invoke`, or leak watching. Same primitive,
  different features, later.

## Constraints and decisions

- **Approach A: static link.** LSPlant, its dex builder and Dobby are built as
  static archives and linked into the existing single `libheapstream.so`
  together with static libc++. One artifact, one push, one release download.
- **Dobby as the inline hooker**, not ShadowHook: ShadowHook has no x86_64
  build and heapstream ships x86_64 for emulators. Dobby is what LSPlant's own
  test app uses. We use the LSPosed fork of Dobby: upstream's arm64 assembly
  uses Mach-O relocation syntax and does not assemble for Android ELF.
- **Rust owns everything except the shim.** A minimal C++ file exposes a C ABI
  over LSPlant's `InitInfo`, `Hook`, `UnHook`, `Deoptimize`. Everything else
  (probe state, ring, pump, protocol, CLI) is Rust.
- **Lazy init.** No LSPlant code runs until the first `PROBE_ADD`. The agent's
  "nothing happens until you ask" guarantee holds.
- **Presets are CLI data**, not agent logic. The agent only understands
  `PROBE_ADD` lines.
- **v1 ships the full preset library** (jank, looper, coroutines, db, network,
  lists, compose, startup).

## Architecture

```
cli (Rust)                         agent (Rust cdylib in-process)
 probe subcommand                   lib.rs dispatcher
 presets/*.toml (embedded)   ──►    probe.rs   ── PROBE_ADD/STREAM/STOP/CLEAR
 classification + report            │    ring buffer + pump (as alloc.rs)
 TUI (reuses allocs TUI)            │    thread-local probe stack
                                    ▼
                          native/lsplant_shim.cpp (C ABI)
                             ├─ LSPlant (static)  ── hooks ArtMethod
                             ├─ dex_builder (static)
                             └─ Dobby (static)    ── inline-hooks libart internals
                          native/bridge.dex (embedded) ── Java callback class
```

## Section 1: probe engine and event model

### Files

- `jvmti/src/probe.rs` — probe state, `PROBE_*` commands, callback dispatch,
  ring and pump. Mirrors `alloc.rs`.
- `jvmti/native/lsplant_shim.cpp`, `jvmti/native/lsplant_shim.h` — C ABI:
  `hs_lsplant_init(JNIEnv*)`, `hs_lsplant_hook(env, target, hooker, callback)`
  → backup, `hs_lsplant_unhook(env, target)`, `hs_lsplant_deoptimize(env,
  method)`, `hs_lsplant_last_error()`.
- `jvmti/native/Bridge.java` → `jvmti/native/bridge.dex` (committed) via
  `jvmti/native/gen_bridge.sh`.
- `jvmti/native/CMakeLists.txt` — builds `lsplant_static`, `dex_builder_static`,
  Dobby static, the shim; installs archives to `jvmti/target/native/<abi>/`.
- `jvmti/build.rs` — links the archives and `c++_static`; fails with a pointer
  to `build.sh` if they are missing.
- `jvmti/third_party/LSPlant`, `jvmti/third_party/Dobby` — pinned submodules.

### Initialization (first `PROBE_ADD`)

1. Shim init: a Rust ELF reader (`jvmti/src/elf_sym.rs`) resolves `libart.so` symbols
   (`.dynsym`, `.symtab`, `.gnu_debugdata`); Dobby is registered as inline
   hooker/unhooker; `lsplant::Init` runs with the agent thread's `JNIEnv`.
2. Load `bridge.dex` via `dalvik.system.InMemoryDexClassLoader` (API 26+) with
   the app's main class loader as parent (obtained from the first app class in
   the loaded-class list, falling back to the system loader).
3. `RegisterNatives` the bridge's `dispatch(long probeId, Object[] args)` to a
   Rust `extern "C"` function.
4. Measure hook overhead: probe a trivial bridge method, call it 1,000 times,
   record the median wall time as `overhead_us`. Reported in `PROBE_STREAM`'s
   `OK` line.
5. If any step fails, `PROBE_ADD` returns `ERR probe init: <reason>`; the agent
   stays fully functional for all other commands. Init is retried on the next
   `PROBE_ADD`.

Hidden-API note: the agent thread has no managed caller frame, so JNI
reflection from it is expected to pass ART's hidden-API checks. If a device
rejects it, the CLI prints the `adb shell settings put global hidden_api_policy
1` workaround and re-attaches.

### Bridge class

```java
public final class HsBridge {
    private final long probeId;
    public HsBridge(long probeId) { this.probeId = probeId; }
    // LSPlant callback signature.
    public Object callback(Object[] args) { return dispatch(probeId, args); }
    private static native Object dispatch(long probeId, Object[] args);
    // Used only for overhead calibration.
    public static Object noop(Object[] args) { return null; }
}
```

One `HsBridge` instance per probe (LSPlant forbids sharing a hooker object
across targets). The backup `Method` LSPlant returns is stored on the Rust side
as a global ref keyed by probe id.

### `PROBE_ADD`

```
PROBE_ADD <fqcn> <method> [sig=<jni-sig>] [slow_us=<n>] [fp=0|1] [stack=<depth>]
          [alloc=0|1] [sample=<n>] [argfmt=<index>:<as>]... [label=<text>]
  -> OK id=<n> hooked=<k>        (k = number of overloads hooked)
  -> ERR <reason>
```

Resolution: find the class in the loaded-class list (the same path
`INSTANCES` uses, since `FindClass` on the agent thread only sees the boot
loader); `GetClassMethods`; match by name and, if given, signature;
`ToReflectedMethod`; `hs_lsplant_hook`. Without `sig`, every overload of that
name is hooked under the same probe id. Class not loaded → `ERR class not
found` (the CLI reports it as skipped for preset targets). Limit: 256 probes.

Options: `alloc=1` enables per-call allocation bytes (turns on the alloc
listener while the probe exists); `sample=<n>` records every n-th call and
only counts the rest, for very hot targets; `argfmt` selects arguments to
render on slow events (see Section 2). `PROBE_DEOPT <fqcn> <method>` calls
LSPlant's `Deoptimize` on a caller so an inlined probe target starts hitting.

### Callback path (runs on the calling thread)

1. `t0_wall = clock_gettime(CLOCK_MONOTONIC)`, `t0_cpu =
   clock_gettime(CLOCK_THREAD_CPUTIME_ID)`, `a0 = thread_alloc_bytes`.
2. Push `probe_id` on the thread-local probe stack; record child-time
   accumulator = 0.
3. If `fp=1`: fingerprint = FNV-1a over `hashCode()` of each argument (null →
   0). Uses JNI `CallIntMethod` on `Object.hashCode`; exceptions cleared and
   fingerprint set to 0.
4. Invoke backup: `Method.invoke(receiver, restArgs)` via JNI. Capture
   `exception` flag; rethrow to the caller after recording.
5. `t1_*`, pop the stack; add own wall time to parent's child accumulator.
   `exclusive_us = wall_us - child_us`.
6. `suspended` flag = return value is `kotlin.coroutines.intrinsics.
   CoroutineSingletons.COROUTINE_SUSPENDED` (resolved once at init; if the app
   has no Kotlin, the check is skipped).
7. If `wall_us > slow_us` and `stack > 0`: `GetStackTrace(current thread,
   depth)` using the frame cache from `alloc.rs`.
8. Push `ProbeEvent` into the ring. Ring full → `dropped += 1`.

Everything in the callback is non-blocking and never panics: the Rust entry
point is wrapped so any error increments `callback_errors` (reported in `END`)
and the original method still runs.

### Per-thread allocation counter

`alloc.rs` gains a thread-local `alloc_bytes` counter incremented in the
`VMObjectAlloc` handler. The handler is enabled while either an alloc stream or
at least one probe with the allocation option is active. `bytes` on an event is
`a1 - a0`. When no probe requests allocation bytes, the event has `bytes=-1`
and the alloc listener stays off.

### Event

```
P <id> <thread> <main:0|1> <wall_us> <cpu_us> <excl_us> <bytes> <fp:hex|-> <flags> [<stack>]
flags: bitset  1=suspended 2=exception 4=slow
stack: ';'-joined frames, present only when slow and depth>0
```

### Stream commands

```
PROBE_STREAM                 -> OK streaming probes=<n> overhead_us=<o>
                             -> P … (repeated)
                             -> MEM … (~1/s, same as ALLOC_STREAM)
  <- PROBE_STOP              -> END <sent> dropped=<n> errors=<n>
PROBE_CLEAR                  -> OK cleared=<n> failed=<m>
PROBE_LIST                   -> one line per probe: <id> <fqcn> <method> <hooked> <hits>
```

`QUIT` and socket drop imply `PROBE_STOP` then `PROBE_CLEAR`. Probe ids reset
on clear so a reconnect starts clean.

## Section 2: presets as data

### Format (`cli/presets/<name>.toml`, embedded with `include_str!`)

```toml
name = "db"
description = "Database and preferences work, especially on the main thread"
report = "histogram"            # histogram | timeline

[[target]]
class  = "androidx.room.RoomDatabase"
method = "query"
label  = "Room query"
slow_ms = 8
fingerprint = true
show_args = [ { index = 0, as = "string", name = "sql" } ]
optional = true                  # skip silently if the class is not loaded

[[target]]
class  = "android.database.sqlite.SQLiteDatabase"
method = "rawQueryWithFactory"
label  = "SQLite raw query"
slow_ms = 8
fingerprint = true
show_args = [ { index = 1, as = "string", name = "sql" } ]
```

`show_args` tells the CLI which arguments to render for slow calls and
redundancy examples. Rendering is done by the agent on request: the CLI passes
`argfmt=<index>:<as>` in `PROBE_ADD`; the callback stringifies that argument
only for slow events (`as = string | class | toString`), never on the hot path
otherwise.

A preset with zero resolved targets after `optional` filtering fails the
command with `no targets from preset <name> resolved in this app`.

### v1 library

| Preset | Targets | Captured | Report |
|---|---|---|---|
| `jank` | `android.view.Choreographer.doFrame` | frame wall time | frame timeline, dropped frames (>16.6 ms, >33 ms buckets) |
| `looper` | `android.os.Handler.dispatchMessage` | `Message.target` class, `Message.callback` class | slow main-thread messages table |
| `coroutines` | `kotlinx.coroutines.DispatchedTask.run` | continuation class (names the launching function) | main-thread slice table |
| `db` | Room `RoomDatabase.query`, `SQLiteDatabase.rawQueryWithFactory`, `SharedPreferencesImpl$EditorImpl.commit/apply` | SQL string | histogram + redundancy |
| `network` | `okhttp3.internal.connection.RealCall.execute`, `RealCall.getResponseWithInterceptorChain` | URL from `request().url()` | histogram + redundancy |
| `lists` | `androidx.recyclerview.widget.RecyclerView$Adapter.onBindViewHolder`, `onCreateViewHolder` | view type | bind/create histograms, bind-to-create ratio |
| `compose` | user composables via `--target`, `androidx.compose.runtime.SnapshotMutableStateImpl.setValue` | `$changed` int, argument fingerprints, state holder tag | recompositions vs state writes per frame, unstable-model list |
| `startup` | `Application.onCreate`, `ContentProvider.onCreate`, `Activity.onCreate/onStart/onResume`, first `Choreographer.doFrame` after each `onResume` | Activity class | ordered timeline with gaps |

### Compose specifics

- **Unstable model detection.** For a probed composable, the fingerprint of
  each parameter (via `equals`/`hashCode`) is kept per call site. When
  parameter *i* is equal to its previous value but `$changed` marks it changed,
  the CLI records `unstable(param=i, class=<fqcn>)`. The report lists each
  unstable parameter class once with its recomposition count.
- **State writes.** `SnapshotMutableStateImpl.setValue` events carry the state
  holder's JVMTI tag (assigned on first sight) and thread. The report
  correlates writes per frame with recompositions per frame; tags let the user
  run `retainers` on a state holder to find the owning model.
- **Model-layer timing.** Any view model or repository method passed via
  `--target` is a normal probe and appears in the same ranked list.
- Caveat recorded in the recipe: works on debuggable builds only, where
  composables are not inlined and skipping behaves as in source.

### Extension presets

`--preset ./path/to/file.toml` loads a user file with the same schema, matching
the project-extension convention in `SKILL.md`.

## Section 3: CLI and report

### Command

```
heapstream probe <pkg> [--preset NAME|PATH]... [--target Class.method[:sig]]...
    [--slow-ms N] [--duration S] [--summary] [--top N] [--alloc] [--sample N]
    [--deopt-caller Class.method]...
    [--sort rate|p99|main|redundant] [--format text|jsonl] [--report [PATH]]
heapstream probe <pkg> --list-presets
```

Lifecycle: attach → init check (`CAPS` + a `PROBE_LIST` to detect stale
agents) → `PROBE_ADD` per resolved target → `PROBE_STREAM` → drive → on
Ctrl-C or `--duration`: `PROBE_STOP`, drain to `END`, `PROBE_CLEAR`. `--target`
without a signature probes all overloads.

### Live view (`--summary`)

Reuses the allocs TUI frame, memory gauge and chart. Table rows are probe
targets:

`label · count · calls/s · p50 · p99 · cpu% · main% · redundant% · bytes/call · flags`

`flags`: `B` blocked (wall > 1.5 × cpu), `S` suspend-prefix-only, `!` too fast
to time (median < 10 × overhead). A lower pane shows the last 10 slow calls
with thread, duration, rendered args and stack.

### Classification (in `cli/src/classify.rs`)

Evaluated per target on the final aggregate:

| Class | Rule | Evidence shown |
|---|---|---|
| Blocking | main% ≥ 50 and wall_p50 ≥ 1.5 × cpu_p50 | wall/cpu ratio, top slow stack |
| Compute | wall_p50 ≤ 1.2 × cpu_p50 and p99 ≥ slow_ms | p99, top slow stack |
| Redundant | count ≥ 20 and distinct fingerprints ≤ 20% of count | redundancy %, most repeated rendered arg |
| Allocation-heavy | bytes/call ≥ 3 × median bytes/call across probed targets and ≥ 4 KiB | bytes/call |
| Compose-unstable | any `unstable(param, class)` recorded | param index, class, recomposition count |

A target may carry several classes. Ranking key: main-thread milliseconds
total, then p99. Targets marked `!` are listed at the bottom with counts only.

### Report

Text report sections, in order: hook overhead line; ranked bottleneck list
(class, evidence, fix category); preset sections (`jank` timeline, `looper`
slow messages, `startup` timeline, `compose` recompositions vs state writes and
unstable models); per-target aggregate table. Fix categories: move off main
thread · cache/dedupe · reduce recomposition scope · batch I/O · stabilize
model class.

`--report` writes Markdown mirroring `report.rs`: mermaid `xychart-beta` for
the frame timeline and per-target rate curves, tables for the rest.

`--format jsonl`: one object per `P` event (`{"id","thread","main","wall_us",
"cpu_us","excl_us","bytes","fp","flags","stack"?,"args"?}`), `{"mem":…}`
objects, and a final `{"summary":{"overhead_us","targets":[…],"ranked":[…],
"presets":{…}}}`.

## Section 4: skill changes

- **Frontmatter**: description gains "find performance bottlenecks: jank, slow
  screens, ANRs, slow startup, recomposition storms, slow queries, main-thread
  blocking"; triggers add "why is this janky", "screen is slow to open",
  "ANR", "app freezes", "slow startup", "recomposes too much", "slow query",
  "what's blocking the main thread", "probe this method", "time this method".
- **New table "Performance investigations"** in `SKILL.md`:

| Symptom | Presets / targets | Look for |
|---|---|---|
| Scrolling jank | `jank` + `lists` | Blocking or Compute in bind |
| Screen slow to open | `startup` + `db` + `network` (scoped to the Activity) | largest timeline gap |
| ANR / frozen UI | `looper` + `coroutines` | slowest main-thread message or slice |
| Battery / CPU drain | `coroutines` + `network` | high off-main call rates |
| Recomposition storm | `compose` + user composables | unstable models, writes per frame |
| Repeated work | `db` + `network` + user targets | Redundant |
| Unknown hotspot | `--target` from a stack or a sampler | any |

- **Workflow**: run once for a scoped `--duration` while the user drives the
  flow; read the ranked list; re-run with `--target` on the top entries for
  exclusive time; translate each class to its fix category; always state the
  overhead line when quoting numbers; never compare across builds.
- **Recipes**: `core/recipes/probe-perf.md` (primitive, event fields,
  classification rules, suspend and inlining caveats, preset TOML schema) and
  `core/recipes/compose-perf.md` (unstable-model check, state-write
  correlation, choosing composables to target).
- **README**: title line becomes memory *and* performance; quick start gains
  `./heapstream probe com.example.app --preset jank --summary`; "How it works"
  gains one sentence on LSPlant probes being installed on demand and removed on
  disconnect; the "no probes" phrasing is replaced with "probes are opt-in and
  in-memory".
- **Error table rows**: `ERR probe init` → `adb logcat -s heapstream`, hidden-API
  workaround; target with 0 hits → likely inlined into caller, suggest
  `--deopt-caller Class.method`; preset resolved zero targets → library not in
  this app; LSPlant unsupported device → ART version outside LSPlant's range.

## Section 5: build, CI and distribution

- **Submodules**: `jvmti/third_party/LSPlant`, `jvmti/third_party/Dobby`,
  pinned. CI checks out with `submodules: recursive`. The CLI's from-source
  fallback runs `git submodule update --init` if the directories are empty.
- **`jvmti/build.sh`**: per ABI, before Cargo: `cmake -G Ninja` on
  `jvmti/native/CMakeLists.txt` with the NDK toolchain file,
  `-DLSPLANT_BUILD_SHARED=OFF -DANDROID_STL=c++_static`, build
  `lsplant_static dex_builder_static dobby hs_shim`, install archives to
  `jvmti/target/native/<abi>/`. Then Cargo as today.
- **`jvmti/build.rs`**: reads `HS_NATIVE_DIR` (set by the script, default
  `target/native/<abi>`), emits `rustc-link-search` and `rustc-link-lib=static`
  for the four archives plus `c++_static`, `c++abi`, `log`. Missing directory →
  compile error with instructions.
- **Toolchain floor**: NDK r29 (what LSPlant pins; the r27 clang rejects its
  C++23), CMake ≥ 3.28, Ninja. Checked by `build.sh` with clear messages.
  CI: `ndk-version: r29`, `apt-get install ninja-build`.
- **Bridge dex**: `gen_bridge.sh` = `javac --release 8` + `d8 --min-api 26`;
  output committed as `jvmti/native/bridge.dex`. CI regenerates and `cmp`s to
  catch drift.
- **Size**: expected +~1 MiB per ABI. 16 KiB page alignment flag unchanged.
- **Versions**: agent and CLI to 0.5.0. Stale-agent detection: `PROBE_LIST`
  returning `ERR unknown command` → existing rebuild/re-attach hint.

## Section 6: error handling and testing

### Agent

- Typed `ERR` lines: `probe init: <reason>`, `class not found`, `method not
  found`, `already probed`, `hook failed: <reason>`, `probe limit (256)`.
- Callback never panics or blocks; failures increment `callback_errors` and the
  original call proceeds.
- `PROBE_CLEAR` reports `failed=<m>`; a target that fails to unhook keeps its
  backup so the app keeps working, and is logged.
- Hooks are removed on `PROBE_CLEAR`, `QUIT`, and socket drop.

### Unit tests

- Rust (`jvmti`): ring semantics, thread-local probe stack and exclusive-time
  math, fingerprint hashing, flag encoding, event line formatting.
- Rust (`cli`): every committed preset parses; classification rules against
  synthetic aggregates; ranking order; jsonl summary schema.

### Device tests

- `jvmti/test/probe_smoke.sh <pkg>`: attach, `PROBE_ADD
  android.view.Choreographer doFrame`, `PROBE_STREAM` 5 s while the app is in
  the foreground, assert ≥ 1 `P` line, `PROBE_STOP`, `PROBE_CLEAR`, `PING`,
  and confirm the app still responds via `adb shell dumpsys activity top`.
- Preset validation on the user's debug build on the Pixel 8a AVD, one preset
  per run; `compose` last since it needs the user's composable names.
- Overhead sanity: `overhead_us` reported at init should be single-digit
  microseconds on arm64; if it is not, the calibration or backup path is wrong.

## Findings from the first device bring-up (2026-09-03, Pixel 8a AVD, API 36)

- **jmethodIDs under JVMTI.** With an agent attached ART uses index-based
  jmethodIDs. `EncodeGenericId` computes a method's index inside its declaring
  class; LSPlant's backup methods live in a generated class but carry the
  target's declaring class, so encoding one (LSPlant's own `UnHook`, or a
  `GetStackTrace` through a backup frame) segfaults. LSPlant's remapping hook
  on `EncodeGenericId` did not install in this configuration, so the shim
  installs heapstream's own (`hs_jni_id_hook_install`) and the agent registers
  every backup→target pair. `Runtime::SetJniIdType(kPointer)` is not an
  option: ART only allows the switch from the swapable state, and JVMTI has
  already moved to indices.
- **LSPlant `UnHook` ordering.** It erased the backup mapping before calling
  `FromReflectedMethod(backup)`. Carried as
  `jvmti/native/patches/lsplant-unhook-jni-id.patch`, applied by `build.sh`.
- **Dobby.** Upstream's arm64 `.asm` uses Mach-O `@PAGE` relocations and does
  not assemble for Android; the LSPosed fork does. `__clear_cache` from
  compiler-rt must be linked explicitly (`HS_BUILTINS`) because rustc links
  with `-nodefaultlibs`.
- **LSPlant flips the runtime to non-Java-debuggable** at the end of `Init`
  (its workaround for inlined `ShouldUseInterpreterEntrypoint`). Existing
  JVMTI features kept working in testing; noted in case a JVMTI capability
  that checks debuggability regresses.
- **Measured overhead**: ~160–170 ns per probed call on the arm64 emulator,
  reported as `overhead_us≈0.2–0.3`.
- If the id-remap hook cannot be installed, `PROBE_CLEAR` leaves hooks in
  place (disabled, pass-through) instead of crashing the app, and says so.

## Open risks

- C++20 modules in LSPlant make the CMake stage sensitive to NDK and CMake
  versions. Mitigation: pin the submodule and the toolchain floor; prebuilts
  from CI are the normal path.
- Hidden-API enforcement may block reflection from the agent thread on some
  ART versions. Mitigation: documented `hidden_api_policy` workaround; the
  bridge dex itself is made trusted via LSPlant's `MakeDexFileTrusted`.
- Framework methods inlined into AOT callers produce zero hits. Mitigation:
  zero-hit detection in the CLI and `--deopt-caller`.
- Probing very hot methods (>100k calls/s) slows the app. Mitigation: after the
  first second the CLI warns and offers `--sample N` per target.
