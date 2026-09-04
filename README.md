# heapstream

**X-ray vision for a running Android app's memory and performance.** Stream
every allocation live, walk the heap object by object, diff what grew, watch
the managed heap march toward its OOM ceiling, and time any method in the app
to find what janks, blocks or repeats itself — with zero changes to your app.

```
allocations — 241,336 events, 24.4 MiB, 268 ev/s      sort=rate   ▲ = ≥2× own trailing rate
java heap 105.2 MiB / 192.0 MiB limit (54.8%)  ·  native 43.5 MiB
█████████████████████████████ 54.8% ░░░░░░░░░░░░░░░░░░░░░░░░░
378 MiB ┤                                    ⡠⠔⠉⠉⠒⠤⡀        anon+swap ──
        │⣀⣀⡠⠤⠔⠒⠒⠉⠉⠉⠒⠒⠤⠤⣀⣀⡠⠤⠔⠊⠉⠑⠒⠤⢄⣀⡠⠤⠒⠊⠁        ⠉⠒⠢⠤⣀     heap (java+native) ──
128 MiB ┤⠤⠤⠤⠤⠤⠤⠤⠤⠤⠤⠤⢤⣀⣀⣀⡠⠤⠤⠤⠤⠤⠔⠒⠒⠒⠒⠒⠉⠉⠉⠉⠑⠒⠒⠢⠤⠤⠤⠤⠤⠤⠤⠤⠤
        0:00                    7:30                    15:00
Class                                              Count      Bytes     Δ/s  trend
com.example.core.RowId                            89,758    1.4 MiB    3070  ▲ ×9.3
java.util.LinkedHashMap$Entry                    238,268    7.3 MiB    4514  ▲ ×20.7
com.example.ui.CellValueCellState                 24,303    1.1 MiB     923  ▲ ×2.3
java.lang.String                                 271,214    8.3 MiB    5111  ↓
 q  quit   s  sort   m  chart   ↑/↓  scroll
```

*The live TUI: allocation table with per-class rates and runaway-▲ flags, the
managed heap's distance-to-OOM as a progress bar, and a realtime memory chart.*

---

## Why

`OutOfMemoryError` stacks tell you what died, not what was allocating.
Heap dumps are minutes-later snapshots. heapstream sits **inside the running
process** (a JVMTI agent — the same ART instrumentation API Android Studio's
profiler uses) and answers the questions you actually have, live:

- *What's allocating right now, and how fast?*
- *How close is the heap to the growth limit?*
- *What grew during this flow?*
- *Who is holding this object?*
- *What's the current value of that `StateFlow`?*
- *Why does this screen jank, and which method is blocking the main thread?*
- *Which composable recomposes with unchanged inputs, and which model is unstable?*

Nothing ships in your APK: no Gradle dependency, no SDK init, no manifest
entry. The agent attaches at runtime to any **debuggable** app (or any app on
a rooted device) on **Android 8.0+ (API 26)**, and detaches its overhead the
moment you stop. Performance probes are opt-in, installed in memory with
[LSPlant](https://github.com/LSPosed/LSPlant) on the first `probe` command,
and removed when it ends or the connection drops.

## Quick start

```bash
git clone https://github.com/leonardoaramaki/heapstream-skill.git ~/.claude/skills/heapstream
cd ~/.claude/skills/heapstream

./heapstream allocs com.example.app --summary        # live allocation TUI
./heapstream probe  com.example.app --preset jank --summary   # live frame/probe TUI
```

That's the whole setup. `./heapstream` is a shim that builds the Rust CLI on
first use (needs [cargo](https://rustup.rs) once); the native agent
(`libheapstream.so`) is fetched from the matching GitHub release on first
attach — prebuilts ship for `arm64-v8a`, `armeabi-v7a`, and `x86_64`. No NDK,
no Python, no Java tooling. (`HEAPSTREAM_NO_DOWNLOAD=1` forces a local
`./heapstream build` instead, which needs NDK r29, CMake ≥ 3.28, Ninja and the
git submodules — LSPlant is C++23 with C++20 modules.)

Installed as a **Claude Code skill**, it also works hands-free: ask *"why is
my Activity leaking?"* or *"what grew during login?"* and the assistant drives
these commands for you.

## The commands

One binary, four kinds of question:

### 1. "What's allocating?" — the live stream

```bash
./heapstream allocs <pkg> --summary                  # live TUI (shown above)
./heapstream allocs <pkg> --prefix com.example       # only your classes
./heapstream allocs <pkg> --stacks --duration 20     # + allocation call stacks
./heapstream allocs <pkg> --sample 50 --format jsonl # machine-readable
./heapstream allocs <pkg> --summary --report run.md  # + Markdown report
```

Every mode tracks the app's **anon RSS + swap** (the OOM-kill-relevant
footprint) and its **managed-heap growth toward the limit ART actually
enforces** — `dalvik.vm.heapgrowthlimit`, or `dalvik.vm.heapsize` when the
manifest sets `android:largeHeap`. If the app dies mid-stream you get a
post-mortem instead: last memory report plus the classes that were allocating
hardest at the moment of death.

With `--report`, the run ends with a Markdown report whose charts render
right on GitHub. Real output from a 20-second run while scrolling a list:

```mermaid
xychart-beta
    title "Memory (MiB) over elapsed seconds"
    x-axis [0.0, 1.0, 2.0, 3.1, 4.2, 5.4, 6.5, 7.5, 8.5, 9.6, 10.6, 11.6, 12.6, 13.6, 14.7, 15.7, 16.7, 17.7, 18.8, 19.8]
    y-axis "MiB" 0 --> 376
    line [338.3, 339.0, 339.0, 339.0, 342.5, 347.7, 347.2, 347.2, 347.2, 347.3, 347.5, 347.5, 347.4, 347.4, 347.4, 347.6, 347.6, 347.6, 347.5, 347.5]
    line [134.0, 134.4, 134.4, 134.4, 136.8, 144.2, 144.4, 144.4, 144.4, 144.6, 144.6, 144.6, 144.7, 144.7, 144.7, 144.9, 144.9, 144.9, 145.0, 145.0]
    line [95.7, 95.7, 95.7, 95.7, 97.3, 102.7, 102.9, 102.9, 102.9, 103.1, 103.1, 103.1, 103.2, 103.2, 103.2, 103.4, 103.4, 103.4, 103.5, 103.5]
    line [192.0, 192.0, 192.0, 192.0, 192.0, 192.0, 192.0, 192.0, 192.0, 192.0, 192.0, 192.0, 192.0, 192.0, 192.0, 192.0, 192.0, 192.0, 192.0, 192.0]
```

*Top to bottom: anon+swap footprint · java+native heap · managed heap · the
192 MiB growth limit (the flat line the managed heap must not cross).*

```mermaid
pie showData
    title Bytes by class (top 8)
    "[Ljava/lang/Object;" : 497872
    "[I" : 320688
    "[C" : 283240
    "RowId" : 226400
    "[B" : 218520
    "ArrayList" : 84216
    "[J" : 77104
    "ArrayList$Itr" : 68928
    "(other)" : 1866120
```

Reports also include the allocation-rate curve, **p50/p90/p99** size and rate
percentiles, per-class growth timelines for the fastest-growing classes,
per-thread attribution, and the top allocation call sites (with `--stacks`).

### 2. "Where does the time go?" — performance probes

```bash
./heapstream probe <pkg> --preset jank --preset lists --duration 15 --summary
./heapstream probe <pkg> --preset startup --preset db --preset network
./heapstream probe <pkg> --target com.example.feed.FeedRepository.load --slow-ms 4 --alloc
./heapstream probe <pkg> --preset compose --target com.example.FeedScreenKt.FeedScreen
./heapstream probe <pkg> --list-presets
```

A probe turns a named method into a measurement point: every call is timed on
the thread it runs on with wall time, CPU time, exclusive time, bytes
allocated, an argument fingerprint and, for slow calls, the caller stack. The
run ends with a **ranked bottleneck list**, each entry classified as
*Blocking* (wall ≫ CPU on the main thread: move it off), *Compute* (make it
faster), *Redundant* (same arguments over and over: cache it),
*Allocation-heavy*, or *Compose-unstable* (a model class Compose cannot
skip). Presets cover the usual suspects — frame timing, main-looper messages,
coroutine slices, Room/SQLite, OkHttp, RecyclerView binds, Compose state
writes, startup — and `--target` probes anything else. Debuggable builds
only; numbers are relative to the build you probe, not to release.

Two habits make probe sessions productive. Run a **discovery pass** before
targeting Compose code: `--preset compose-discover` lists every composable as
it composes, by function and file, so the second pass targets the ones that
actually run. And **drive the app during the window**: a probe records what
the app does, so an idle screen yields zero events; start the command, then
scroll, open, switch. The report says so when nothing was exercised.

Everything a probe can tell you is measured on the way *out* of a call, so a
slow-call stack names who called it, not what it did inside. To split a slow
frame, probe the callees (measure, layout, draw, recompose) in a second run.

### 3. "What grew during this flow?" — snapshot diffs

```bash
./heapstream snapshot save <pkg> before --prefix com.example
# …run the suspected flow…
./heapstream snapshot save <pkg> after  --prefix com.example
./heapstream snapshot diff <pkg> before after
```

Per-class `(count, bytes)` deltas, sorted by what grew. The classic leak-hunt
opener when you don't yet know the suspect.

### 4. "Why is this object alive?" — heap queries

Every object reference prints as `tag=N`, and every command accepts a tag —
drills compose by chaining:

| Command | Answers |
|---|---|
| `classes <pkg> --prefix p` | which classes are loaded |
| `instances <pkg> <fqcn>` | live count + bytes + tags for a class |
| `fields <pkg> <tag>` / `statics <pkg> <tag>` | an object's (or class's) fields |
| `string <pkg> <tag>` / `invoke <pkg> <tag> <m>` | a String's value / call a no-arg method |
| `retainers <pkg> <tag>` | who holds this object (one-hop, iterate to climb) |
| `class-of <pkg> <tag>` | what type a tag is |
| `list-elements` / `map-entries` | walk a List / LinkedHashMap the JVMTI-safe way |
| `stateflow <pkg> <tag>` / `json-element <pkg> <tag>` | a StateFlow's current value / a JsonElement as text |
| `hilt-tree <pkg> --prefix p` | the live Dagger/Hilt component→module→binding graph, incl. which scope each Activity owns |
| `attach <pkg>` | raw-protocol REPL |

The typical Activity-leak hunt is three commands: `instances` (count > expected?)
→ `fields` (is `mDestroyed` true?) → `retainers` (climb to the `STATIC_FIELD`
that pins it). Pattern guides for Kotlin idioms live in
[`core/recipes/`](core/recipes/00-overview.md).

## How it works

```mermaid
sequenceDiagram
    participant CLI as heapstream (Rust CLI)
    participant ART as your app (ART, API 26+)
    CLI->>ART: adb: push libheapstream.so + am attach-agent
    Note over ART: agent loads in-process,<br/>opens a local socket
    CLI->>ART: PING / INSTANCES / FIELDS / ALLOC_STREAM …
    ART-->>CLI: rows over adb-forwarded socket
    Note over ART: streaming taps JVMTI VMObjectAlloc —<br/>fired for every managed allocation
    CLI->>ART: PROBE_ADD Choreographer.doFrame … / PROBE_STREAM
    Note over ART: LSPlant hooks the method in memory;<br/>every call is timed on its own thread
    ART-->>CLI: P <id> <thread> <wall> <cpu> … events
    CLI->>ART: PROBE_STOP / PROBE_CLEAR / QUIT
    Note over ART: hooks removed, instrumentation off —<br/>agent idles until next query
```

The agent sees exactly what the GC sees — every reachable object with its
real class, fields, and references. Queries map to JVMTI primitives
(`IterateThroughHeap`, `FollowReferences`, `GetObjectsWithTags`, …). The
first heapstream code that ever runs in your process is your first query;
until then the app behaves as if heapstream didn't exist.

**Honest overhead note:** while an allocation stream is active, ART leaves
its fast-path allocators and the app runs noticeably slower. Scope with
`--prefix`, thin with `--sample`, keep sessions short. The overhead vanishes
completely when the stream stops. Probes cost a fixed few microseconds per
probed call (measured at attach and reported as `overhead_us`); unprobed code
is untouched, and every hook is removed when the command ends.

## Using it from Claude Code

This repo is a [Claude Code](https://claude.com/claude-code) skill: with it
installed under `~/.claude/skills/heapstream`, memory questions in plain
English — *"find my Activity leak"*, *"what's holding this Fragment"*,
*"stream allocations while I scroll"*, *"show me the Hilt tree"* — trigger
the skill, and the assistant runs the right command sequence and interprets
the results. `SKILL.md` is the playbook it follows.

For repeat project-specific questions, add a thin extension: a script that
pins your package name and chains CLI calls (any language — the CLI is the
API). See "Project extensions" in [`SKILL.md`](SKILL.md).

## Repo map

| Path | What |
|---|---|
| `heapstream` | CLI shim — builds `cli/` on first use, then execs it |
| `cli/` | Rust CLI (clap + [ratatui](https://ratatui.rs)) — every command above |
| `jvmti/` | the native agent — Rust cdylib over a hand-written JVMTI FFI, plus LSPlant/Dobby (git submodules under `jvmti/third_party/`) linked in statically for probes |
| `cli/presets/` | probe presets (TOML): jank, looper, coroutines, db, network, lists, compose, compose-discover, startup |
| `jvmti/test/` | device smoke test for the probe engine and a Gradle-free debuggable fixture app (`fixture/build_fixture.sh`) |
| `core/recipes/` | pattern guides: leaks, StateFlow, collections, Hilt, serialization, performance probes, Compose |
| `SKILL.md` | the Claude Code playbook |

## Limitations

- `invoke` is **no-arg methods only** (JVMTI can't synthesize arguments).
- Array elements aren't readable via field queries — use `list-elements`
  (iterator walk) for collections; that's an ART/JVMTI constraint.
- Plain `HashMap` has no cheap traversal; `LinkedHashMap` (Kotlin's default
  `mapOf`/`mutableMapOf`) walks in insertion order via `map-entries`.
- `SharedFlow` exposes no "current value" — only `StateFlow` does.
- Release builds refuse JVMTI attach unless the device is rooted — by design,
  the same rule debuggers follow.
- Probe timings are for the build you probe. Debuggable ART runs with
  different optimizations, so compare rankings and ratios, not absolute
  milliseconds against release. Kotlin `suspend` functions are timed for
  their synchronous prefix only.
- LSPlant is LGPL-3.0 and Dobby Apache-2.0; both are linked into the
  prebuilt `libheapstream.so`. heapstream itself stays MIT.
- Probes are removed when the command ends. On a device where the agent
  cannot install its jmethodID remapping hook (it says so in `adb logcat -s
  heapstream`), hooks are left in place as disabled pass-throughs until the
  app restarts, because removing them would crash the app.
- One probed app per device at a time: the agent listens on a single
  abstract socket name, so a second app with the agent loaded cannot bind.
  Force-stop the first app (the fixture, typically) before attaching to
  another.
- Framework methods that ART inlined into their callers never fire; the
  report lists them under "no hits". Re-run with `--deopt-caller
  Class.method` on the caller a stack shows.
- Building the agent from source needs NDK r29, CMake ≥ 3.28 and Ninja
  (LSPlant is C++23 with C++20 modules). Prebuilts from releases avoid all
  of it.
