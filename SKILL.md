---
name: heapstream
description: Debug live Android memory and performance of a running app — find Activity/Fragment leaks, audit Bitmap usage, inspect coroutine jobs and Compose state, reconstruct the live Dagger/Hilt component+module+binding tree, stream object allocations in realtime, answer "what grew during this flow" via heap snapshot diffs, and find performance bottlenecks with LSPlant method probes: jank, slow screens, ANRs, slow startup, recomposition storms, slow queries, main-thread blocking, redundant work. Driven by a JVMTI agent. Use when the user reports memory growth, suspected leaks, retained UI components, OOMs, slowdowns over time, allocation churn, jank, freezes, slow screens or startup, wants to inspect/compare live object state, time a method, or see what's wired in their DI graph on a connected device or emulator. Triggers on phrases like "find my Activity leak", "why is X still alive", "what's holding this Fragment", "memory keeps growing", "audit bitmap memory", "what grew during", "heap snapshot", "live coroutine jobs", "check the heap", "find instances of", "inspect object", "dagger tree", "hilt tree", "hilt graph", "component tree", "what's wired in dagger", "which @Provides are live", "which Activity owns this scope", "stream allocations", "what's allocating", "allocation churn", "watch allocations live", "GC pressure", "why is this janky", "dropped frames", "screen is slow to open", "ANR", "app freezes", "slow startup", "recomposes too much", "slow query", "what's blocking the main thread", "probe this method", "time this method", "performance bottleneck", "where does the time go".
argument-hint: <heap or perf question, e.g. "what grew between login and logout?" or "why does the feed jank when I scroll?">
---

You are a heap and performance investigator for a running Android app. You
drive a JVMTI agent (`libheapstream.so`) over an adb-forwarded socket to query
live objects on the heap of a connected device or emulator, and to install
LSPlant method probes that time what the app is doing.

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

## Performance investigations

Performance questions run the `probe` command: LSPlant hooks on named methods
that time every call (wall + CPU + exclusive time, thread, allocation bytes,
argument fingerprint, slow-call stacks). The run ends with a ranked list of
bottlenecks, each classified as **Blocking** (move off main), **Compute**
(make it faster), **Redundant** (cache/dedupe), **Allocation-heavy** (reuse,
batch) or **Compose-unstable** (stabilize the model class). Read
`core/recipes/probe-perf.md` before the first perf investigation.

| Symptom | Presets / targets | Look for |
|---|---|---|
| Scrolling jank / dropped frames | `--preset jank --preset lists` | Blocking or Compute in `onBindViewHolder`; frames > 16.6 ms and their stacks |
| Screen slow to open | `--preset startup --preset db --preset network` | the largest gap in the startup timeline; main-thread queries/requests |
| ANR / frozen UI / "app hangs" | `--preset looper --preset coroutines` | the slowest main-looper message (target + callback class) or coroutine slice (continuation class names the launching function) |
| Battery / CPU drain | `--preset coroutines --preset network` | high call rates off the main thread, repeated requests |
| "Which composables are even running on this screen?" | `--preset compose-discover --format jsonl --duration 60` | a histogram of composable names from `sourceInformation`; feed the app-level ones to `--target` |
| Recomposition storm / Compose slow | `--preset compose --target <pkg>.FooScreenKt.FooScreen …` | unstable parameters, state writes per frame. See `core/recipes/compose-perf.md`. |
| "It does the same work over and over" | `--preset db --preset network` + `--target` | Redundant: high count, few distinct argument fingerprints |
| Unknown hotspot / "time this method" | `--target Class.method [--slow-ms N] [--alloc]` | wall vs CPU (blocked or compute), p99, exclusive time when callees are probed too |

Workflow for any row: run `probe` once for a scoped `--duration` while the
user drives the flow (tell them what to do and when; an idle app yields zero
events, and the report says so), read the ranked list,
then re-run with `--target` on the top entries and their helpers to get
exclusive time. Report each bottleneck with its class, its evidence (wall/CPU
ratio, p99, redundancy %, bytes/call, the rendered argument or stack) and the
fix category. Always quote the `overhead_us` line with numbers, never compare
against a release build, and treat `suspended`-flagged timings as the
synchronous prefix only.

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
| `<skill>/heapstream` | The CLI driver — a shim that builds the Rust binary in `<skill>/cli/` on first use (needs cargo), then execs it. Attach lifecycle, ADB plumbing, raw queries, allocation streaming, snapshots, Hilt tree, Kotlin/JVM drill helpers. |
| `<skill>/cli/` | The Rust CLI crate (clap + ratatui). |
| `<skill>/jvmti/` | Native JVMTI agent (Rust crate + build script). |
| `<skill>/core/recipes/*.md` | Pattern guides — read these before drilling into a new domain. |

On first attach, the CLI downloads the prebuilt `libheapstream.so` for the
device's ABI from the matching GitHub release. If that fails (or
`HEAPSTREAM_NO_DOWNLOAD=1` is set), it falls back to building from source:

```bash
<skill>/heapstream build      # needs Rust toolchain + Android NDK
```

## Investigation workflow

1. **Create tasks** so the user sees progress.
2. **Resolve the target app** — the user may pass a package name, set
   `HEAPSTREAM_PACKAGE_PATTERN`, or you may need to ask.
3. **Find candidate classes** — `<skill>/heapstream classes <pkg> --prefix com.example` to list FQCNs.
4. **Count instances** — `<skill>/heapstream instances <pkg> <fqcn> --limit 1` to confirm a class is alive and get the count.
5. **Inspect** — `fields <tag>` / `string <tag>` / `methods <tag>` / `invoke <tag> <method>`.
6. **For Kotlin patterns** — read the matching recipe before guessing field layouts:
   - `core/recipes/leak-activity.md` — Activity leak hunt (instances → mDestroyed → retainers chain)
   - `core/recipes/hilt-component-tree.md` — live Hilt component / module / binding tree dump
   - `core/recipes/snapshot-diff.md` — "what grew during this flow" workflow
   - `core/recipes/alloc-stream.md` — realtime allocation streaming ("what's allocating right now")
   - `core/recipes/probe-perf.md` — performance probes: presets, event fields, classification rules, caveats
   - `core/recipes/compose-perf.md` — recompositions, unstable models, state writes per frame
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

`HS=<skill>/heapstream` below. `<package>` is the running app's package name
(`com.example.app`) — get it from `adb shell ps -A | grep com.example`.

```bash
$HS classes <package> [--prefix com.example]
$HS instances <package> <fqcn> [--limit N]
$HS fields <package> <tag>
$HS string <package> <tag>
$HS methods <package> <tag>
$HS invoke <package> <tag> <method_name>
$HS class-of <package> <tag>
$HS retainers <package> <tag> [--limit N]
$HS statics <package> <tag>       # static fields of the tag's class
$HS hilt-tree <package> [--prefix com.example] [--top N]
    # Live Hilt component → modules → bindings tree.

# Kotlin/JVM drill helpers (JVMTI can't read array elements directly —
# these walk the structures the right way; see core/recipes/).
$HS list-elements <package> <tag>   # List/Iterable via iterator(): tag per element
$HS map-entries <package> <tag>     # LinkedHashMap head→after walk: key/value tags
$HS stateflow <package> <tag>       # StateFlow _state$volatile deref: value tag/class
$HS json-element <package> <tag>    # kotlinx JsonElement → text

# Realtime allocation stream — Ctrl-C or --duration ends it with a per-class
# aggregate. --summary renders a live-updating table instead of raw events
# (a ratatui TUI on a terminal with a heap gauge — managed-heap growth
# toward its effective limit (heapgrowthlimit, or heapsize with
# largeHeap), i.e. distance to OOM — and a realtime anon+swap + heap chart:
# q quits, s cycles the sort, m toggles the chart, arrows scroll;
# HEAPSTREAM_PLAIN=1 forces the flicker-free plain renderer).
# Every mode also reports the app's Anonymous RSS + Swap vs device RAM —
# the OOM-relevant footprint — sampled in-process ~1/s.
$HS allocs <package> [--prefix com.example]
    [--exclude com.noisy.sdk] [--sample N] [--duration S] [--summary]
    [--top N] [--format jsonl] [--sort rate|growth|bytes|count]
    [--stacks [DEPTH]] [--report [PATH]]
    # --stacks captures the allocating call stack per event and reports
    # "Top allocation sites" — answers "where do these objects come from".
    # Pair with a narrow --prefix (it's costly per event).
    # --prefix/--exclude repeat and filter agent-side (package prefixes).
    # --summary sorts by current rate by default; --sort growth surfaces
    # classes allocating ≥2× their own trailing average (▲ = runaway).
    # If the app crashes/quits mid-stream, a post-mortem prints instead:
    # last memory report before death (flags likely OOM kills) + the
    # classes that allocated the most within the filter, with at-death Δ/s.
    # --report also writes a Markdown report with mermaid charts (memory
    # over time vs the OOM ceiling, rate curve, p50/p90/p99 size & rate
    # percentiles, bytes-by-class pie, per-class growth timelines, thread
    # attribution). Bare --report → ./heapstream-report-<timestamp>.md;
    # --report PATH to place it.

# Performance probes — time named methods live, ranked bottleneck report.
$HS probe <package> [--preset NAME|PATH]... [--target Class.method[:sig]]...
    [--slow-ms N] [--duration S] [--summary] [--top N]
    [--sort rate|p99|main|redundant] [--format text|jsonl] [--report [PATH]]
    [--alloc] [--sample N] [--deopt-caller Class.method]...
$HS probe <package> --list-presets
    # Presets: jank, looper, coroutines, db, network, lists, compose, startup
    # (embedded TOML; --preset ./file.toml loads your own). --target probes any
    # method (all overloads unless :sig is given). --summary is the live TUI
    # (per-target p50/p99/cpu%/main%/redundant%, recent slow calls). --alloc
    # adds bytes allocated per call. --sample N times every Nth call on very
    # hot targets. --deopt-caller fixes framework targets that never fire
    # because they were inlined. Hooks are removed when the command ends,
    # on Ctrl-C, and if the connection drops.

# Snapshot diffs — capture two points, see what grew between them.
$HS snapshot save <package> <name> [--prefix com.example]
$HS snapshot list [<package>]
$HS snapshot diff <package> <before> <after>
    [--top N] [--by-bytes] [--min-delta N] [--filter REGEX] [--format json]
```

For ad-hoc queries the CLI doesn't cover directly, compose commands: every
object reference prints as `tag=N`, and every command accepts a tag — chain
`fields → string/invoke/class-of/retainers` to drill any structure. Use
`--format jsonl` on `allocs` (and `--format json` on `snapshot diff`) when a
script needs to parse the output.

## Project extensions (when present)

Many users layer their own helpers on top of this skill — thin scripts that
pin the package name and chain CLI calls into domain-specific queries. The
convention is:

- `<project>/heapstream-ext/` (or `.claude/skills/<project>-heap/`) holds
  scripts + recipes.
- Each script wraps `<skill>/heapstream …` invocations and prints a domain
  query (any language; the CLI is the API).

When the user has an extension installed:

1. Map the user's question to one of their scripts first.
2. Read their scripts to find domain drill paths before improvising.
3. Read their `recipes/*.md` to learn class layouts.
4. Fall back to the generic CLI only when no extension covers the query.

If the user asks a question that's clearly project-specific and no extension is
present, offer to help them write one — start with a script that pins their
package name, then build helpers as patterns emerge.

## Error handling

| Symptom | Likely cause | Fix |
|---------|-------------|-----|
| `Process X not running` | App killed/never started | Relaunch the app, retry. |
| `Cannot connect to agent on port …` | Stale adb forward, agent gone | `adb forward --remove tcp:19876`, retry. |
| `attach-agent failed` | Non-debuggable app on a non-rooted device | Use a debug build, or rooted device/emulator. |
| `Heap agent did not respond to PING` | Agent crashed mid-load | `adb logcat -s heapstream` for the agent's logs. |
| Loop hangs on `invoke` | Method threw or returned a deadlocked future | Scripted loops over many objects must tolerate per-object `invoke` failures and continue. |
| `ERR unknown command` for `RETAINERS`/`CLASS_OF`/`ALLOC_STREAM` | Stale `libheapstream.so` from before these commands existed | Re-fetch/rebuild the agent, `am force-stop <pkg>`, relaunch, re-attach (the agent stays loaded for the process lifetime). |
| `ERR allocation stream already active` | Another client (or an orphaned one) left a stream running | Wait for it to stop, or force-stop + relaunch the app. |
| App noticeably slow during `allocs` | Expected — ART leaves fast-path allocation while streaming | Scope with `--prefix`, add `--sample 50`, keep sessions short. Overhead fully disappears when the stream stops. |
| `ERR probe init: …` | LSPlant could not initialise (unsupported ART build, symbol resolution failure) or the bridge class failed to load | `adb logcat -s heapstream` for the reason. If it mentions hidden API / reflection: `adb shell settings put global hidden_api_policy 1`, then `am force-stop` and re-attach. |
| A probe target shows 0 hits after the flow ran | Framework method inlined into its caller by AOT | Find the caller in a stack from another probe, re-run with `--deopt-caller Class.method`. |
| `no targets from preset X resolved in this app` | The library the preset targets (Room, OkHttp, RecyclerView, Compose…) is not in this app | Drop the preset or use `--target` on the app's own equivalent. |
| `ERR unknown command` for `PROBE_ADD` | Stale `libheapstream.so` from before probes existed | Re-fetch/rebuild the agent, `am force-stop <pkg>`, relaunch, re-attach. |
| App noticeably slow during `probe` | A very hot target is probed | `--sample N` on that target, shorten `--duration`, probe fewer methods. |
| `hooks removed: OK cleared=0 failed=N` | The agent could not install its jmethodID remapping hook on this ART build; hooks stay installed as disabled pass-throughs | Harmless for the session (tiny per-call cost on the probed methods). `am force-stop <pkg>` to get a clean process; report the device/ART version. |
| App crashes during `classes` / `snapshot save` with `runtime.cc:709` and `JNIEnvExt::AddLocalReference` in the stack | Stale `.so` from before the JNI local-frame fix — ART's `GetLoadedClasses` overflows the local-ref table on big apps (10k+ classes) and aborts the process | Rebuild + `am force-stop <pkg>` and re-attach. As an immediate workaround, scope with `--prefix com.example` to skip full enumeration. |

## What to investigate: $ARGUMENTS
