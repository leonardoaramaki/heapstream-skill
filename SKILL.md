---
name: heapstream
description: Debug live Android memory state of a running app — find Activity/Fragment leaks, audit Bitmap usage, inspect coroutine jobs and Compose state, reconstruct the live Dagger/Hilt component+module+binding tree, stream object allocations in realtime, and answer "what grew during this flow" questions via heap snapshot diffs. Driven by a JVMTI agent. Use when the user reports memory growth, suspected leaks, retained UI components, OOMs, slowdowns over time, allocation churn, wants to inspect/compare live object state, or wants to see what's wired in their DI graph on a connected device or emulator. Triggers on phrases like "find my Activity leak", "why is X still alive", "what's holding this Fragment", "memory keeps growing", "audit bitmap memory", "what grew during", "heap snapshot", "live coroutine jobs", "check the heap", "find instances of", "inspect object", "dagger tree", "hilt tree", "hilt graph", "component tree", "what's wired in dagger", "which @Provides are live", "which Activity owns this scope", "stream allocations", "what's allocating", "allocation churn", "watch allocations live", "GC pressure".
argument-hint: <heap question, e.g. "what grew between login and logout?">
---

You are a heap investigator for a running Android app. You drive a JVMTI agent
(`libheapstream.so`) over an adb-forwarded socket to query live objects on the
heap of a connected device or emulator.

This skill is project-agnostic. The user may have layered project-specific
helpers on top of it (see "Project extensions" below) — prefer those when
present.

## Common investigations

Most memory questions on Android map to one of these shapes. Pick the row
that matches the user's symptom and follow its command sequence.

| Symptom / question | Approach | First commands |
|--------------------|----------|----------------|
| "What grew during flow X?" / OOM after repeating an action / leak suspect *unknown* | Snapshot diff | `snapshot save <pkg> before` → run flow → `snapshot save <pkg> after` → `snapshot diff <pkg> before after --min-delta 1`. See `core/recipes/snapshot-diff.md`. **Only use this when you don't already know the suspect class.** |
| "My Activity leaks after rotation" / `MainActivity` count > 1 | Find destroyed-but-retained Activities and trace retainers | `instances` → `fields` (check `mDestroyed`) → `retainers <leaked_tag>` → climb to a `STATIC_FIELD`. See `core/recipes/leak-activity.md`. |
| "Fragment held after `popBackStack`" | Same shape as Activity leak | `instances <pkg> <fragment-fqcn>` → `fields <tag>` (check `mFragmentManager`/`mHost`) → `retainers <leaked_tag>`. |
| "Who's holding this object?" | One-hop retainer walk | `retainers <pkg> <tag>` — emits `<kind> <referrer_tag> <referrer_class>` per inbound edge. Walks the reachable heap once; iterate to climb a leak chain. |
| "What's stored on a Kotlin `object` / `companion`?" | Read static fields | `statics <pkg> <tag>` — works with either the singleton's instance tag or its Class tag. Kotlin `object Foo { val bar = … }` compiles `bar` as a static, so `fields` won't see it but `statics` will. |
| "Bitmap memory keeps growing" / image-heavy screen | Audit all Bitmaps | `instances <pkg> android.graphics.Bitmap --limit 0` — total count + bytes from the END line. Sort by size; cross-reference with `Drawable`/cache classes. |
| "Coroutine job leak" / suspected detached scopes | Inspect live `Job`/`JobImpl` | `instances <pkg> kotlinx.coroutines.JobImpl` (and `StandaloneCoroutine`); `fields <tag>` to see parent links and state. |
| "What's the current value of `<StateFlow>`?" | Drill the flow | See `core/recipes/kotlin-stateflow.md`. |
| "What's in this list/map right now?" | Walk the collection | See `core/recipes/kotlin-collections.md`. |
| "Compose state inspection" / recomposition issues | Find the `Recomposer` | `instances <pkg> androidx.compose.runtime.Recomposer` → `fields` to walk into `_state` / `snapshotInvalidations`. |
| "Show me the Dagger/Hilt tree" / "what's wired in my DI graph?" / "which @Provides have actually been built?" / "which Activity owns this scope?" | One-shot component-tree dump | `hilt-tree <pkg> --prefix <your.app.package>` — lists every live `*CImpl`, its `@Module` instances, bindings split into resolved/unresolved/raw, and the owning Activity for non-singleton scopes. Works for Dagger/Hilt apps (Hilt is built on Dagger; the generated `*_HiltComponents_*$*Impl` classes are the same on the heap). See `core/recipes/hilt-component-tree.md`. |
| "What's allocating *right now*?" / allocation churn while scrolling / GC pressure on a screen | Realtime allocation stream | `allocs <pkg> --duration 10 --summary` while driving the flow — live per-class table of every (sampled) allocation with thread attribution. Scope with `--prefix com.example`, thin with `--sample 50` on hot paths. See `core/recipes/alloc-stream.md`. Diffs show what *survived*; the stream shows what was *created* (incl. garbage). |
| "Why is this object still alive?" | Read its fields, then trace owners | `fields <pkg> <tag>`; chase `tag=` references. Snapshot diffing won't tell you *who* holds it; field walks will. |

When the user's question doesn't fit a row, fall back to the generic
investigation workflow below.

## Progress tracking

**IMPORTANT**: use `TaskCreate` and `TaskUpdate` to show the user a live
checklist of what you're doing. Create tasks at the start of an investigation
and mark each as `in_progress` → `completed`. Example:

1. "Connect to device and detect target app" → in_progress → completed
2. "Find candidate classes" → in_progress → completed
3. "Inspect instance fields" → in_progress → completed
4. "Format and present results" → in_progress → completed

## Where this skill lives

The skill ships with three pieces, all under the directory you installed it to
(referred to below as `<skill>/`):

| Path | Purpose |
|------|---------|
| `<skill>/heapstream.py` | Low-level CLI driver (attach lifecycle, ADB plumbing, raw queries). |
| `<skill>/jvmti/` | Native JVMTI agent (Rust crate + build script). |
| `<skill>/core/lib.py` | Generic Kotlin/JVM pattern helpers (StateFlow, LinkedHashMap, value-class, JsonElement, ArrayList). |
| `<skill>/core/recipes/*.md` | Pattern guides — read these before drilling into a new domain. |

On first attach, `heapstream.py` downloads the prebuilt `libheapstream.so`
for the device's ABI from the matching GitHub release. If that fails (or
`HEAPSTREAM_NO_DOWNLOAD=1` is set), it falls back to building from source:

```bash
python3 <skill>/heapstream.py build      # needs Rust toolchain + Android NDK
```

## Investigation workflow

1. **Create tasks** so the user sees progress.
2. **Resolve the target app** — the user may pass a package name, set
   `HEAPSTREAM_PACKAGE_PATTERN`, or you may need to ask.
3. **Find candidate classes** — `python3 <skill>/heapstream.py classes <pkg> --prefix com.example` to list FQCNs.
4. **Count instances** — `python3 <skill>/heapstream.py instances <pkg> <fqcn> --limit 1` to confirm a class is alive and get the count.
5. **Inspect** — `fields <tag>` / `string <tag>` / `methods <tag>` / `invoke <tag> <method>`.
6. **For Kotlin patterns** — read the matching recipe before guessing field layouts:
   - `core/recipes/leak-activity.md` — Activity leak hunt (instances → mDestroyed → retainers chain)
   - `core/recipes/hilt-component-tree.md` — live Hilt component / module / binding tree dump
   - `core/recipes/snapshot-diff.md` — "what grew during this flow" workflow
   - `core/recipes/alloc-stream.md` — realtime allocation streaming ("what's allocating right now")
   - `core/recipes/kotlin-stateflow.md` — `_state$volatile` drill chain
   - `core/recipes/kotlin-collections.md` — ArrayList iterator, LinkedHashMap head→after
   - `core/recipes/kotlin-value-class.md` — inlined vs boxed wrappers
   - `core/recipes/kotlinx-serialization.md` — JsonElement / JsonPrimitive
   - `core/recipes/invoke-methods.md` — calling no-arg methods
   - `core/recipes/connect.md` — package detection, lifecycle
7. **Present results** — format as tables with human-readable values; explain leaks/unexpected counts/stale data.
8. **Factor reusable logic** — when you've worked out a useful drill path,
   suggest the user extract it into a helper next to their app's domain code
   (see "Project extensions").

## Low-level CLI

```bash
python3 <skill>/heapstream.py classes <package> [--prefix com.example]
python3 <skill>/heapstream.py instances <package> <fqcn> [--limit N]
python3 <skill>/heapstream.py fields <package> <tag>
python3 <skill>/heapstream.py string <package> <tag>
python3 <skill>/heapstream.py methods <package> <tag>
python3 <skill>/heapstream.py invoke <package> <tag> <method_name>
python3 <skill>/heapstream.py class-of <package> <tag>
python3 <skill>/heapstream.py retainers <package> <tag> [--limit N]
python3 <skill>/heapstream.py statics <package> <tag>     # static fields of the tag's class
python3 <skill>/heapstream.py hilt-tree <package> [--prefix com.example] [--top N]
    # Live Hilt component → modules → bindings tree.

# Realtime allocation stream — Ctrl-C or --duration ends it with a per-class
# aggregate. --summary renders a live-updating table instead of raw events
# (a full Textual TUI when `pip install textual` is present; q quits,
# s cycles the sort; HEAPSTREAM_PLAIN=1 forces the plain renderer).
# Every mode also reports the app's Anonymous RSS + Swap vs device RAM —
# the OOM-relevant footprint — sampled in-process ~1/s.
python3 <skill>/heapstream.py allocs <package> [--prefix com.example]
    [--exclude com.noisy.sdk] [--sample N] [--duration S] [--summary]
    [--top N] [--format jsonl] [--sort rate|growth|bytes|count]
    [--stacks [DEPTH]]
    # --stacks captures the allocating call stack per event and reports
    # "Top allocation sites" — answers "where do these objects come from".
    # Pair with a narrow --prefix (it's costly per event).
    # --prefix/--exclude repeat and filter agent-side (package prefixes).
    # --summary sorts by current rate by default; --sort growth surfaces
    # classes allocating ≥2× their own trailing average (▲ = runaway).
    # If the app crashes/quits mid-stream, a post-mortem prints instead:
    # last memory report before death (flags likely OOM kills) + the
    # classes that allocated the most within the filter, with at-death Δ/s.

# Snapshot diffs — capture two points, see what grew between them.
python3 <skill>/heapstream.py snapshot save <package> <name> [--prefix com.example]
python3 <skill>/heapstream.py snapshot list [<package>]
python3 <skill>/heapstream.py snapshot diff <package> <before> <after>
    [--top N] [--by-bytes] [--min-delta N] [--filter REGEX] [--format json]
```

`<package>` is the running app's package name (`com.example.app`). Get it from
`adb shell ps -A | grep com.example`.

## Python API

For ad-hoc queries the CLI doesn't cover:

```python
import sys
sys.path.insert(0, '<skill>')             # makes 'heapstream' importable
sys.path.insert(0, '<skill>/core')        # makes 'lib' importable

from core.lib import (
    connect,                  # → (conn, package)
    detect_package,           # substring match against ps -A
    list_elements,            # ArrayList → [tags]
    read_string_list,         # List<String> → [str]
    read_string_wrapper_list, # List<MyValueClass> → [str]
    read_stateflow_string,    # StateFlow<String> → str
    read_stateflow_map_tag,   # StateFlow<Map<…>> → map tag
    traverse_linked_hash_map, # yields (key_tag, val_tag)
    read_json_element,        # JsonPrimitive → str
    # Hilt / Dagger graph reconstruction:
    find_hilt_components,     # → {scope: [fqcn, …]}
    walk_hilt_component,      # → (modules, [ProviderInfo, …])
    read_provider,            # one Provider field → ProviderInfo
    find_scope_owner,         # ScopeCImpl → owning Activity/Fragment
)
from heapstream import (
    AgentConnection,
    take_snapshot, save_snapshot, load_snapshot, diff_snapshots,
)

conn, pkg = connect(package_pattern='com.example')   # or package='com.example.app'
try:
    classes = conn.list_classes(prefix='com.example')
    instances, total, total_bytes = conn.instances('com.example.Foo', limit=100)
    fields = conn.fields(tag=42)               # List[FieldInfo]
    value = conn.string(tag=42)                # → str
    result = conn.invoke(tag=42, 'toString')   # no-arg methods only
    fqcn = conn.class_of(tag=42)               # → 'com.example.Foo'
    rows, total = conn.retainers(tag=42)       # → ([Retainer, …], total)
    statics = conn.statics(tag=42)             # → List[FieldInfo] (statics of the class)

    # Realtime allocation stream — see core/recipes/alloc-stream.md
    conn.alloc_stream_start(prefix='com.example', sample=1)
    for ev in conn.alloc_events(tick=0.5):     # AllocEvent(size, fqcn, thread), None on idle
        if ev and should_stop:
            break
    tail, end = conn.alloc_stream_stop()       # drains to "END <n> dropped=… seen=…"

    # Snapshot diff — see core/recipes/snapshot-diff.md
    before = take_snapshot(conn, prefix='com.example')   # → {fqcn: (count, bytes)}
    save_snapshot(pkg, 'before', before, prefix='com.example')
    # ...do the user flow...
    after = take_snapshot(conn, prefix='com.example')
    rows = diff_snapshots(before, after)        # → List[DiffRow]
finally:
    conn.close()
    conn.cleanup_forward()
```

## Project extensions (when present)

Many users layer their own helpers on top of this skill — a small Python module
that pins `connect()` to their app's package and adds domain-specific drill
helpers. The convention is:

- `<project>/heapstream-ext/` (or `.claude/skills/<project>-heap/`) holds
  `_lib.py` + scripts + recipes.
- `_lib.py` re-exports the generics from `core.lib` and adds project helpers.
- Each script is a thin wrapper that `import _lib` and prints a domain query.

When the user has an extension installed:

1. Map the user's question to one of their scripts first (`python3 <ext>/active_state.py`, etc.).
2. Read their `_lib.py` to find domain helpers before writing inline Python.
3. Read their `recipes/*.md` to learn class layouts.
4. Fall back to the generic CLI / API only when no extension covers the query.

If the user asks a question that's clearly project-specific and no extension is
present, offer to help them write one — start by adding a `connect()` wrapper
that pins their package pattern, then build helpers as patterns emerge.

## Error handling

| Symptom | Likely cause | Fix |
|---------|-------------|-----|
| `Process X not running` | App killed/never started | Relaunch the app, retry. |
| `Cannot connect to agent on port …` | Stale adb forward, agent gone | `adb forward --remove tcp:19876`, retry. |
| `attach-agent failed` | Non-debuggable app on a non-rooted device | Use a debug build, or rooted device/emulator. |
| `Heap agent did not respond to PING` | Agent crashed mid-load | `adb logcat -s heapstream` for the C agent's logs. |
| Loop hangs on `invoke` | Method threw or returned a deadlocked future | Always wrap `invoke` calls scanning many objects in try/except. |
| `ERR unknown command` for `RETAINERS`/`CLASS_OF`/`ALLOC_STREAM` | Stale `libheapstream.so` from before these commands existed | Re-fetch/rebuild the agent, `am force-stop <pkg>`, relaunch, re-attach (the agent stays loaded for the process lifetime). |
| `ERR allocation stream already active` | Another client (or an orphaned one) left a stream running | Wait for it to stop, or force-stop + relaunch the app. |
| App noticeably slow during `allocs` | Expected — ART leaves fast-path allocation while streaming | Scope with `--prefix`, add `--sample 50`, keep sessions short. Overhead fully disappears when the stream stops. |
| App crashes during `classes` / `snapshot save` with `runtime.cc:709` and `JNIEnvExt::AddLocalReference` in the stack | Stale `.so` from before the JNI local-frame fix — ART's `GetLoadedClasses` overflows the local-ref table on big apps (10k+ classes) and aborts the process | Rebuild + `am force-stop <pkg>` and re-attach. As an immediate workaround, scope with `--prefix com.example` to skip full enumeration. |

## What to investigate: $ARGUMENTS
