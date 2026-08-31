# heapstream-skill

A Claude Code skill that gives the assistant fast, targeted access to the live
heap of a running Android app via a JVMTI agent. Ask it questions like *"how
many `MyService` objects are alive?"* or *"what's the current value of the
`session.userId` `StateFlow`?"* and it walks the live heap to answer.

Project-agnostic: works with any debuggable Android app on API 26+. Layer your
own per-project helpers on top via the extension pattern below.

## How it works — and why your app needs no changes

heapstream attaches a JVMTI (JVM Tool Interface) agent to your running app via
`adb shell am attach-agent`. JVMTI is the same instrumentation API used by
Android Studio's profiler and debuggers — it's part of ART, the Android
runtime, on every device with API 26+.

**You add nothing to your app:**

- No Gradle dependency.
- No SDK init in `Application.onCreate`.
- No manifest entry, plugin, or build flag.
- Nothing ships in your APK.

The only requirement is that the build is **debuggable**
(`android:debuggable="true"`, set automatically for any `debug` variant) or
the device is rooted. JVMTI attach is blocked on release builds for the same
reason debuggers are: ART refuses to expose its internals to instrumentation
on production-signed apps.

What happens when you run a query:

1. The `heapstream` CLI pushes `libheapstream.so` to the app's `code_cache`.
2. `am attach-agent <pkg> <path>` tells ART to load the agent into the
   running process. The agent opens a Unix socket; the CLI reaches it via
   `adb forward`.
3. Each command (`instances`, `fields`, `retainers`, …) maps to a JVMTI
   primitive (`IterateThroughHeap`, `GetObjectsWithTags`, `GetFieldValue`,
   `FollowReferences`). The agent sees exactly what the GC sees — every
   reachable object with its real class, fields, and identity hash. No
   bytecode rewriting, no sampling, no probes.
4. The agent stays loaded for the lifetime of the process; subsequent queries
   reuse the existing socket. When the process is killed, it's gone — no
   persistent footprint on the device, nothing baked into your build.

Because the agent loads at attach time, **the first query after launching the
app is the first time anything related to heapstream runs inside your
process** — your app behaves identically whether heapstream exists or not
until you point a query at it.

## Install

```bash
npx skills add github:leonardoaramaki/heapstream-skill
```

That's the whole install. The native JVMTI agent (`libheapstream.so`) is
fetched from the matching GitHub release on first attach — **no NDK setup
required.** Prebuilts ship for `arm64-v8a`, `armeabi-v7a`, and `x86_64`, so
both physical devices and the standard Android emulator are covered.

Manual clone (equivalent):

```bash
git clone https://github.com/leonardoaramaki/heapstream-skill.git \
  ~/.claude/skills/heapstream
```

## Prerequisites at query time

- `adb` in `PATH` with a connected device or emulator.
- The target app is **debuggable** (debug build) or the device is rooted —
  JVMTI attach requires one of the two.
- Android **8.0+ (API 26)** on the device.

(That's it. The CLI is a Rust binary built once on first use — cargo is the
only tool requirement. No NDK, no Python, no Java/Kotlin install.)

## How `libheapstream.so` gets there

First time you query a device, the CLI looks for a cached
`jvmti/build/<abi>/libheapstream.so`. If missing, it tries — in order:

1. **Download** the prebuilt for the device's ABI from
   `https://github.com/leonardoaramaki/heapstream-skill/releases/download/v<version>/heapstream-prebuilt-v<version>.tar.gz`
   (owner/repo and version are read from `package.json`, so forks work
   without modification).
2. **Build from source** via `jvmti/build.sh` if the download fails. The
   agent is a Rust crate; the fallback build needs a Rust toolchain
   (rustup/cargo) plus an Android NDK (used only as the cross-linker).

Set `HEAPSTREAM_NO_DOWNLOAD=1` to skip step 1 entirely (offline or air-gapped
environments where you want the NDK build path deterministic).

You can also pre-warm the cache explicitly:

```bash
# Force a from-source build for both ABIs (Rust toolchain + NDK):
~/.claude/skills/heapstream/heapstream build

# Or pull the prebuilts manually:
curl -L https://github.com/leonardoaramaki/heapstream-skill/releases/latest/download/heapstream-prebuilt-v0.2.0.tar.gz \
  | tar -xz -C ~/.claude/skills/heapstream/jvmti/build --strip-components=1
```

## Usage

Ask Claude Code anything heap-shaped. The skill auto-loads on phrases like:
- *"check the heap for …"*
- *"how many `Foo` instances are alive?"*
- *"what's the current value of the `Bar` flow?"*
- *"find instances of …"*
- *"inspect object …"*

Or invoke explicitly: `/heapstream how many MyService objects are alive?`

### CLI (no AI loop)

The CLI is a native Rust binary with a [ratatui](https://ratatui.rs) TUI.
`heapstream` at the repo root is a shim that builds it on first use (cargo
required once), then execs it:

```bash
HS=~/.claude/skills/heapstream/heapstream
PKG=$(adb shell ps -A | grep com.example.app | awk '{print $NF}' | head -1)

$HS classes   $PKG --prefix com.example
$HS instances $PKG com.example.MyClass --limit 100
$HS fields    $PKG <tag>
$HS string    $PKG <tag>
$HS methods   $PKG <tag>
$HS invoke    $PKG <tag> toString

# Kotlin/JVM drills (arrays/maps aren't directly readable via JVMTI)
$HS list-elements $PKG <list_tag>     # iterator() walk: tag per element
$HS map-entries   $PKG <map_tag>      # LinkedHashMap head→after walk
$HS stateflow     $PKG <flow_tag>     # _state$volatile deref
$HS json-element  $PKG <tag>          # kotlinx JsonElement → text

# "What grew during this flow?" — snapshot diff
$HS snapshot save $PKG before --prefix com.example
# …run the suspected flow a few times…
$HS snapshot save $PKG after  --prefix com.example
$HS snapshot diff $PKG before after

# "What's allocating right now?" — realtime allocation stream
$HS allocs $PKG                          # every allocation, live; Ctrl-C to stop
$HS allocs $PKG --prefix com.example     # only your classes (filtered in-process)
$HS allocs $PKG --exclude io.noisy.sdk   # drop a noisy package (repeatable)
$HS allocs $PKG --summary --duration 10  # live per-class table for 10s
$HS allocs $PKG --sample 50 --format jsonl   # 1-in-50 sample, machine-readable
```

Every `allocs` run also writes a **Markdown report** with mermaid charts —
memory/heap consumption over time (with the OOM ceiling drawn in), the
allocation-rate curve, size and rate percentiles (p50/p90/p99), bytes-by-class
pie, per-class growth timelines for the fastest-growing classes, thread
attribution, and top allocation sites (with `--stacks`). Default path is
`./heapstream-report-<timestamp>.md`; choose one with `--report PATH` or skip
with `--no-report`.

Every mode also reports the app's **Anonymous RSS + Swap vs total device
RAM** (the OOM-relevant footprint), sampled in-process ~1/s, with a Δ since
stream start. On a terminal, `--summary` is a full TUI with a heap gauge
(managed-heap growth toward its effective limit — `dalvik.vm.heapgrowthlimit`,
or `dalvik.vm.heapsize` when the app sets `android:largeHeap` — i.e. distance
to OutOfMemoryError),
a realtime memory chart (anon+swap over time, y-axis hugged to the
observed range so rises *and* dips stay visible), and key bindings
(`q` quit, `s` cycle sort, `m` toggle chart, `↑/↓` scroll); set
`HEAPSTREAM_PLAIN=1` (or pipe the output) for the flicker-free ANSI table
instead.

`allocs` taps JVMTI `VMObjectAlloc` events — on ART these fire for every
managed allocation — and streams `(size, class, thread)` rows over the
socket, ending with a per-class aggregate. While a stream is active the
runtime leaves its fast-path allocators, so the app runs slower; scope with
`--prefix`/`--sample` and keep sessions short. The instrumentation is fully
removed the moment the stream stops. See `core/recipes/alloc-stream.md`.

### Scripting

Every object reference prints as `tag=N` and every command accepts a tag, so
drills compose in any language by chaining CLI calls
(`fields → string/invoke/class-of/retainers`). For machine-readable output use
`allocs --format jsonl` and `snapshot diff --format json`.

See `core/recipes/00-overview.md` for the pattern reference.

## Project extensions

The generic skill knows nothing about your app's class names. For repeat
investigations, layer a thin extension on top:

```
my-android-app/
└── .claude/skills/myapp-heap/
    ├── SKILL.md          # auto-triggers on "what's the active session?"
    ├── scripts/          # one script per common query (any language)
    │   ├── current_user.sh
    │   └── …
    └── recipes/          # markdown notes on your app's class layouts
        └── session.md
```

Each extension script pins the package name and chains CLI calls:

```bash
#!/usr/bin/env bash
# Show the current logged-in user.
HS=~/.claude/skills/heapstream/heapstream
PKG=com.example.myapp

TAG=$($HS instances $PKG com.example.myapp.session.SessionManager --limit 1 \
      | sed -n '3p' | awk '{print $1}')
$HS fields $PKG "$TAG"          # → drill from here (stateflow / string / …)
```

When a user asks Claude Code a project-specific heap question, it'll prefer
running your extension scripts over improvising drills.

## What this is built on

- **JVMTI agent** (`jvmti/` — a Rust cdylib) — attaches to the app process
  via `am attach-agent`, exposes a tiny socket protocol (`PING /
  LIST_CLASSES / INSTANCES / FIELDS / STRING / METHODS / INVOKE / RETAINERS /
  STATICS / ALLOC_STREAM / QUIT`). The JVMTI FFI surface is hand-written in
  `jvmti/src/jvmti.rs`, transcribed from the `jvmti.h` kept in-repo as the
  ABI reference.
- **`cli/`** — the Rust CLI (clap + ratatui): pushes/loads the agent, sets
  up the adb forward, wraps the protocol, and layers the Kotlin/JVM pattern
  helpers on top (StateFlow drill, LinkedHashMap traversal, `JsonElement`
  reads). `heapstream` at the repo root builds and execs it.
- **`core/recipes/`** — markdown guides documenting these patterns matched to
  source-level Kotlin idioms.

## Limitations

- **No-arg methods only** for `invoke`. Methods with parameters can't be called
  via JVMTI without bytecode generation.
- **`Object[]` arrays** don't expose elements via `fields` — you must iterate
  via `iterator()` (`heapstream list-elements` handles this).
- **`HashMap`** has no insertion-order chain; only `LinkedHashMap` (and Kotlin's
  default `mapOf` / `mutableMapOf`) can be traversed cheaply.
- **`SharedFlow`** (without the `State` prefix) doesn't expose a current value
  — refactor producers to `StateFlow` for cheap heap visibility.

See `core/recipes/` for full pattern coverage.

## License

MIT — see [`LICENSE`](LICENSE).
