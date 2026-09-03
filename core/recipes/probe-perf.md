# Performance probes — "where does the time go?"

Turn any Java/Kotlin method into a precise probe: every call is timed on the
thread it runs on, with wall time, CPU time, exclusive time, allocation
bytes, an argument fingerprint and, for slow calls, the caller stack. The
CLI aggregates the stream into a ranked list of bottlenecks, each classified
so the fix category is obvious.

Probes are installed at runtime with [LSPlant](https://github.com/LSPosed/LSPlant)
(ART method hooking) and removed on disconnect. Nothing ships in the APK;
the app is unmodified until the first `probe` command and again the moment
it ends. Debuggable apps or rooted devices only, like the rest of heapstream.

## Quick start

```bash
# Jank on a screen: run, then scroll/tap for 15 s
<skill>/heapstream probe <pkg> --preset jank --preset lists --duration 15 --summary

# Slow screen open: startup timeline scoped to one Activity plus I/O presets
<skill>/heapstream probe <pkg> --preset startup --preset db --preset network --duration 20

# One suspicious method, with argument capture and slow-call stacks
<skill>/heapstream probe <pkg> --target com.example.feed.FeedRepository.load --slow-ms 4 --duration 30

# What is there?
<skill>/heapstream probe <pkg> --list-presets
```

The run ends with a ranked bottleneck list. Re-run with `--target` on the top
entries (and their helpers) to get exclusive time and pin down which callee
owns the cost.

## What one event carries

| Field | Meaning | Use it for |
|---|---|---|
| `wall_us` | elapsed time of the call | the number the user feels |
| `cpu_us` | thread CPU time during the call | wall ≫ cpu ⇒ blocked (I/O, lock, binder, sleep); wall ≈ cpu ⇒ compute |
| `excl_us` | wall minus time spent in other probed callees | which probed method *owns* the time when parent and child are both probed |
| `bytes` | bytes allocated on this thread during the call (`--alloc`) | allocation-heavy paths, "2 MB per frame" |
| `main` | ran on the main thread | main-thread milliseconds are the ones that jank |
| `fp` | fingerprint of the arguments (`hashCode` of each) | high call count + few distinct fingerprints ⇒ redundant work, cache it |
| `flags` | `suspended`: a Kotlin `suspend` fn returned `COROUTINE_SUSPENDED`, so the timing covers only its synchronous prefix · `exception` · `slow` · `rendered` | trust suspend timings only for the sync part |
| `args=` | rendered arguments (the SQL string, the URL, the Message target…) for slow calls and one example per fingerprint | naming *what* was slow |
| `stack=` | caller stack, only when the call exceeded `slow_ms` | who triggered the slow call |

## Classification rules (what the report calls things)

| Class | Rule | Fix category |
|---|---|---|
| Blocking | ≥ 50 % of calls on main *and* wall p50 ≥ 1.5 × cpu p50 | move off the main thread |
| Compute | wall p50 ≤ 1.2 × cpu p50 *and* p99 ≥ slow threshold | make it faster / do less |
| Redundant | ≥ 20 calls *and* distinct fingerprints ≤ 20 % of calls | cache / dedupe |
| Allocation-heavy | bytes/call ≥ 3 × the median across probed targets and ≥ 4 KiB | reuse buffers, avoid boxing, batch |
| Compose-unstable | a parameter equal to last time but flagged changed by Compose | stabilize the model class (see `compose-perf.md`) |

Ranking: total main-thread milliseconds, then p99. A target whose median is
under 10 × the measured hook overhead is marked `!` (too fast to time) and
listed with counts only.

## Presets

Presets are TOML files embedded in the CLI (`cli/presets/*.toml`). Each
lists targets with a slow threshold, whether to fingerprint arguments and
which arguments to render. Preset targets marked `optional` are skipped when
the library is not in the app; a preset that resolves nothing fails loudly.

| Preset | Targets | Answers |
|---|---|---|
| `jank` | `Choreographer.doFrame` | frame durations, dropped frames (> 16.6 ms, > 33 ms) |
| `looper` | `Handler.dispatchMessage` | which main-looper message stalls the UI (target + callback class) |
| `coroutines` | `DispatchedTask.run` | which coroutine (by continuation class ⇒ launching function) hogs the main thread |
| `db` | Room `query`, SQLite `rawQueryWithFactory`, SharedPreferences `commit`/`apply` | slow and repeated queries, main-thread I/O |
| `network` | OkHttp `RealCall.execute`, interceptor chain | request durations by URL, repeated requests |
| `lists` | `RecyclerView.Adapter.onBindViewHolder` / `onCreateViewHolder` | expensive binds, poor recycling (bind : create ratio) |
| `compose` | `SnapshotMutableStateImpl.setValue` + your composables via `--target` | recompositions vs state writes per frame, unstable models |
| `startup` | `Application.onCreate`, `ContentProvider.onCreate`, Activity `onCreate`→`onResume`, first frame | startup timeline with the largest gaps |

Write your own for a project: same schema, load with `--preset ./path/file.toml`.
Put them under `heapstream-ext/presets/` next to your other extension helpers.

```toml
name = "feed"
description = "Feed screen hot paths"
report = "histogram"

[[target]]
class = "com.example.feed.FeedRepository"
method = "load"
label = "Feed load"
slow_ms = 4
fingerprint = true
show_args = [ { index = 1, as = "string", name = "query" } ]
```

Argument indexes: for instance methods index 0 is the receiver and parameters
start at 1; for static methods parameters start at 0. `as` is `string`
(`toString()`), `class` (runtime class name) or `tag` (heapstream tag, so you
can `fields`/`retainers` the object afterwards).

## Reading the numbers honestly

- **Debuggable builds are not release builds.** ART runs them with different
  optimizations. Rankings, ratios and percentiles within one run are
  trustworthy; absolute milliseconds compared against a release build are not.
- **Hook overhead.** Each probed call pays a fixed cost (the callback goes
  through reflection). It is measured at attach and reported as
  `overhead_us`; durations are shown net of it. Quote the overhead line when
  quoting numbers.
- **Zero hits.** A target that never fires after the flow ran was probably
  inlined into its caller by ART's AOT compiler (framework code). Find the
  caller from a stack and re-run with `--deopt-caller Class.method`.
- **Hot targets.** A probe on something called 100k times/s slows the app.
  Use `--sample N` to time every n-th call (the rest are still counted).
- **Suspend functions.** Timing covers the synchronous prefix only (flag
  `suspended`). Probe the non-suspending callee that does the work instead.

## Wire protocol (agent side)

```
PROBE_ADD <fqcn> <method> [sig=<jni-sig>] [slow_us=<n>] [fp=0|1] [argsfp=0|1]
          [stack=<depth>] [alloc=0|1] [sample=<n>] [argfmt=<index>:<str|class|tag>]... [label=<text>]
  -> OK id=<n> hooked=<k> static=<0|1> sig=<jni-sig>          | ERR <reason>
PROBE_STREAM  -> OK streaming probes=<n> overhead_us=<o>
              -> P <id> <thread> <main> <wall_us> <cpu_us> <excl_us> <bytes> <fp> <flags> [argsfp=..] [args=..] [stack=..]
              -> MEM … (~1/s)
  <- PROBE_STOP
              -> END <sent> dropped=<n> errors=<n>
PROBE_LIST    -> "<id>\t<fqcn>\t<method>\t<hooked>\t<hits>\t<label>" rows, END
PROBE_CLEAR   -> OK cleared=<n> failed=<m>
PROBE_DEOPT <fqcn> <method> -> OK deoptimized=<k>
```

Hooks are removed on `PROBE_CLEAR`, `QUIT` and whenever the client socket
drops, so a crashed CLI never leaves probes behind.
