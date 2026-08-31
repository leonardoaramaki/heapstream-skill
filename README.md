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

1. `heapstream.py` pushes `libheapstream.so` to `/data/local/tmp/<pkg>/`.
2. `am attach-agent <pkg> <path>` tells ART to load the agent into the
   running process. The agent opens a Unix socket; the Python driver reaches
   it via `adb forward`.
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

(That's it. No NDK, no Python deps beyond stdlib, no Java/Kotlin install.)

## How `libheapstream.so` gets there

First time you query a device, `heapstream.py` looks for a cached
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
python3 ~/.claude/skills/heapstream/heapstream.py build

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

```bash
HS=~/.claude/skills/heapstream/heapstream.py
PKG=$(adb shell ps -A | grep com.example.app | awk '{print $NF}' | head -1)

python3 $HS classes   $PKG --prefix com.example
python3 $HS instances $PKG com.example.MyClass --limit 100
python3 $HS fields    $PKG <tag>
python3 $HS string    $PKG <tag>
python3 $HS methods   $PKG <tag>
python3 $HS invoke    $PKG <tag> toString

# "What grew during this flow?" — snapshot diff
python3 $HS snapshot save $PKG before --prefix com.example
# …run the suspected flow a few times…
python3 $HS snapshot save $PKG after  --prefix com.example
python3 $HS snapshot diff $PKG before after

# "What's allocating right now?" — realtime allocation stream
python3 $HS allocs $PKG                          # every allocation, live; Ctrl-C to stop
python3 $HS allocs $PKG --prefix com.example     # only your classes (filtered in-process)
python3 $HS allocs $PKG --exclude io.noisy.sdk   # drop a noisy package (repeatable)
python3 $HS allocs $PKG --summary --duration 10  # live per-class table for 10s
python3 $HS allocs $PKG --sample 50 --format jsonl   # 1-in-50 sample, machine-readable
```

`allocs` also ships as a native Rust binary with a [ratatui](https://ratatui.rs)
TUI — same flags, same protocol, no Python needed at stream time:

```bash
cargo build --release --manifest-path cli/Cargo.toml
./cli/target/release/heapstream allocs $PKG --summary --duration 10
```

Every mode also reports the app's **Anonymous RSS + Swap vs total device
RAM** (the OOM-relevant footprint), sampled in-process ~1/s, with a Δ since
stream start. On a terminal, `--summary` is a full TUI with a memory gauge
and key bindings (`q` quit, `s` cycle sort, `↑/↓` scroll); set
`HEAPSTREAM_PLAIN=1` (or pipe the output) for the flicker-free ANSI table
instead. The Python `--summary` equally falls back from its optional
`textual` TUI to the ANSI table.

`allocs` taps JVMTI `VMObjectAlloc` events — on ART these fire for every
managed allocation — and streams `(size, class, thread)` rows over the
socket, ending with a per-class aggregate. While a stream is active the
runtime leaves its fast-path allocators, so the app runs slower; scope with
`--prefix`/`--sample` and keep sessions short. The instrumentation is fully
removed the moment the stream stops. See `core/recipes/alloc-stream.md`.

### Python API

```python
import sys
sys.path.insert(0, '/path/to/heapstream-skill')
from core.lib import connect, traverse_linked_hash_map

conn, package = connect(package_pattern='com.example')
try:
    classes = conn.list_classes(prefix='com.example')
    instances, total, total_bytes = conn.instances('com.example.Foo', limit=100)
    for inst in instances:
        fields = conn.fields(inst.tag)
        # …
finally:
    conn.close()
    conn.cleanup_forward()
```

See `core/recipes/00-overview.md` for the full helper reference.

## Project extensions

The generic skill knows nothing about your app's class names. For repeat
investigations, layer a thin extension on top:

```
my-android-app/
└── .claude/skills/myapp-heap/
    ├── SKILL.md          # auto-triggers on "what's the active session?"
    ├── _lib.py           # imports core.lib + adds get_active_session(), …
    ├── scripts/          # one .py per common query
    │   ├── current_user.py
    │   └── …
    └── recipes/          # markdown notes on your app's class layouts
        └── session.md
```

`_lib.py` boilerplate:

```python
import sys
from pathlib import Path

# Point at the installed heapstream-skill (adjust the path if installed elsewhere).
HEAPSTREAM = Path.home() / '.claude' / 'skills' / 'heapstream'
sys.path.insert(0, str(HEAPSTREAM))

from core.lib import connect as _core_connect
from core.lib import (                # re-export so scripts can `from _lib import …`
    list_elements, read_string_list, read_string_wrapper_list,
    read_stateflow_string, read_stateflow_map_tag,
    traverse_linked_hash_map, read_json_element,
)
from heapstream import AgentConnection

PACKAGE_PATTERN = 'com.example.myapp'

def connect():
    """Auto-detect the running app and attach the agent."""
    return _core_connect(package_pattern=PACKAGE_PATTERN)

def get_active_session(conn: AgentConnection) -> dict:
    """Project-specific drill into MyApp.SessionManager.current."""
    insts, _, _ = conn.instances('com.example.myapp.session.SessionManager', limit=1)
    if not insts:
        return {}
    fields = {f.name: f for f in conn.fields(insts[0].tag)}
    # … your drill logic here, leaning on read_stateflow_string / …
    return {}
```

Each extension script:

```python
#!/usr/bin/env python3
"""Show the current logged-in user."""
import sys
from pathlib import Path
sys.path.insert(0, str(Path(__file__).parent))
from _lib import connect, get_active_session

def main():
    conn, _ = connect()
    try:
        print(get_active_session(conn))
    finally:
        conn.close(); conn.cleanup_forward()

if __name__ == '__main__':
    main()
```

When a user asks Claude Code a project-specific heap question, it'll prefer
running your extension scripts over inline Python.

## What this is built on

- **JVMTI agent** (`jvmti/` — a Rust cdylib) — attaches to the app process
  via `am attach-agent`, exposes a tiny socket protocol (`PING /
  LIST_CLASSES / INSTANCES / FIELDS / STRING / METHODS / INVOKE / RETAINERS /
  STATICS / ALLOC_STREAM / QUIT`). The JVMTI FFI surface is hand-written in
  `jvmti/src/jvmti.rs`, transcribed from the `jvmti.h` kept in-repo as the
  ABI reference.
- **`heapstream.py`** — Python driver that pushes/loads the agent, sets up
  the adb forward, and wraps the protocol as `AgentConnection`.
- **`core/lib.py`** — Kotlin/JVM pattern helpers built on top of
  `AgentConnection` (StateFlow drill, LinkedHashMap traversal, value-class
  wrapper drilling, `JsonElement` reads).
- **`core/recipes/`** — markdown guides documenting these patterns matched to
  source-level Kotlin idioms.

## Limitations

- **No-arg methods only** for `invoke`. Methods with parameters can't be called
  via JVMTI without bytecode generation.
- **`Object[]` arrays** don't expose elements via `fields` — you must iterate
  via `iterator()` (the `list_elements` helper handles this).
- **`HashMap`** has no insertion-order chain; only `LinkedHashMap` (and Kotlin's
  default `mapOf` / `mutableMapOf`) can be traversed cheaply.
- **`SharedFlow`** (without the `State` prefix) doesn't expose a current value
  — refactor producers to `StateFlow` for cheap heap visibility.

See `core/recipes/` for full pattern coverage.

## License

MIT — see [`LICENSE`](LICENSE).
