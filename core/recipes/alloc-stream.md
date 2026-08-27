# Realtime allocation streaming

Watch objects being allocated *live*, as the app runs — the heap-side answer
to "what is this screen churning through right now?". Complements snapshot
diffs: a diff shows what *survived* a flow, the alloc stream shows what was
*created* during it (including garbage that never survives to a snapshot).

## How it works

The agent enables JVMTI's `VMObjectAlloc` event. On ART this event is wired
to the runtime's allocation instrumentation, so it fires for essentially
**every managed allocation** (unlike HotSpot, where it only covers
VM-internal allocations). Each sampled event is resolved to
`(size, class, thread)` and pushed into a bounded ring buffer inside the
agent; the socket listener drains the ring to the client. When the ring
fills faster than it drains, events are counted as `dropped` instead of
blocking the app's allocating threads.

**Cost**: while the stream is active, ART abandons its fast-path allocators —
the whole app allocates through the slow path. Perfectly fine for a debug
session, but:

- scope with `--prefix com.example` (filtering happens agent-side), and/or
- sample with `--sample 10` … `--sample 100` on allocation-heavy paths,
- don't leave a stream running and walk away.

The instrumentation is fully removed the moment the stream stops.

## Memory footprint readout

While streaming, the agent samples its own `/proc/self/status` about once a
second and reports **Anonymous RSS + Swap vs the device's total RAM** — the
footprint that actually gets an app OOM-killed (file-backed pages can be
dropped and refetched; anonymous + swapped pages can't). It appears in the
live view's gauge, as a dim ticker line in raw mode, as `{"mem": …}` records
in jsonl, and in the final summary with a Δ since stream start:

```
anon+swap 239.2 MiB / 2.4 GiB (9.7%)  Δ+1.2 MiB
```

## CLI

`--summary` uses a full-screen TUI when the optional `textual` package is
installed (`pip install textual`): totals header, colored memory gauge,
live table; `q` quits, `s` cycles the sort. Without textual (or with
`HEAPSTREAM_PLAIN=1`) it falls back to a flicker-free ANSI table.

```bash
# Everything, live, one line per allocation; Ctrl-C for the aggregate table
python3 <skill>/heapstream.py allocs <pkg>

# Only your classes, for exactly 10 seconds
python3 <skill>/heapstream.py allocs <pkg> --prefix com.example --duration 10

# Several packages, minus a noisy SDK — both filtered inside the agent,
# so excluded events never cross the socket. Flags repeat.
python3 <skill>/heapstream.py allocs <pkg> \
    --prefix com.example --prefix com.example2 --exclude io.noisy.sdk

# htop-style live per-class table, refreshed every second.
# Sorted by current allocations/sec by default, so what's hot *now* is on
# top regardless of cumulative totals.
python3 <skill>/heapstream.py allocs <pkg> --summary --interval 1 --top 30

# Spot runaway growth: rank by acceleration against each class's own
# trailing average. ▲ ×3.2 (red) = sustained ≥2× spike; ↑/↓ = mild trend.
python3 <skill>/heapstream.py allocs <pkg> --summary --sort growth
```

The live table repaints in place (no clear-screen flicker), sorts on
exponentially smoothed rates so rows don't reshuffle every tick, and holds
each ▲ flag for a few refreshes so a one-interval spike stays catchable.
"▲ new" flags are suppressed for the first couple of intervals while
baselines form.

```bash

# Heavy screen: sample 1 in 50 allocations
python3 <skill>/heapstream.py allocs <pkg> --sample 50

# Machine-readable: one JSON object per event + final summary object
python3 <skill>/heapstream.py allocs <pkg> --format jsonl --duration 5

# "Where do these objects come from?" — capture the allocating call stack
# (up to N frames, default 12) for every streamed event. The final report
# aggregates identical stacks into a "Top allocation sites" ranking.
# Costly per event: always pair with a narrow --prefix.
python3 <skill>/heapstream.py allocs <pkg> \
    --prefix com.example.SuspectClass --stacks 16 --duration 20
```

Every mode ends with a per-class aggregate (count + bytes, sorted by bytes)
and totals including the agent's `dropped` and `seen` counters.

## Crash / quit post-mortem

If the app dies mid-stream (crash, OOM kill, force-stop, or plain quit),
the CLI doesn't just error out — it prints a post-mortem:

- whether the process is actually gone or only the agent connection dropped,
- the **last memory report received before death** (anon RSS + swap vs
  device RAM, with the Δ since stream start). If the process is gone and
  the anonymous footprint was high, it calls out an OOM kill as the likely
  cause,
- a table of the classes that **allocated the most memory during the
  stream** (already scoped to your `--prefix`/`--exclude` filters), with
  Δ/s and ▲ marking what was actively allocating at the time of death —
  the likely culprits.

In jsonl mode the final summary carries `stream_died` (the reason) and
`process_alive` instead. To hunt a reproducible crash: start
`allocs --prefix com.your.app`, drive the crashing flow, read the
post-mortem.

## Typical investigations

| Question | Command |
|----------|---------|
| "What allocates while I scroll this list?" | `allocs <pkg> --duration 10 --summary` — start it, scroll, read the table. |
| "Which class's count is climbing too fast?" | `allocs <pkg> --summary --sort growth` — each class is compared to its *own* trailing rate (EMA), so steady churn sinks and accelerating classes float up with a red ▲. |
| "Where do all these `Foo` objects come from?" | `allocs <pkg> --prefix com.example.Foo --stacks --duration 20` while driving the flow — the report ranks unique allocation call stacks by bytes, pointing at the exact code path. Frames resolve through a per-method cache, so steady-state cost is one GetStackTrace per event. |
| "Is *my* code allocating in the render loop?" | `allocs <pkg> --prefix com.example --duration 10` |
| "Which thread is allocation-heavy?" | default line mode — every line ends with `[thread-name]`. |
| "Rough allocation rate of this screen?" | `--sample 100 --duration 10`; multiply the `seen` count out. |
| "Feed a script/agent" | `--format jsonl` and parse line-by-line. |

## Python API

```python
from heapstream import AgentConnection, AllocEvent

conn.alloc_stream_start(prefix='com.example', sample=1)
try:
    for ev in conn.alloc_events(tick=0.5):   # yields None on idle ticks
        if ev is None:
            continue                          # chance to check deadlines
        print(ev.size, ev.fqcn, ev.thread)
        if some_condition:
            break
finally:
    tail, end = conn.alloc_stream_stop()      # drains stream to END
    # end == "END <sent> dropped=<n> seen=<n>"
```

Notes:

- `alloc_events()` is a generator; breaking out of it is fine, but always
  follow up with `alloc_stream_stop()` — it sends `ALLOC_STOP` and consumes
  the remaining buffered lines so the connection is usable again.
- Only one stream can be active per process at a time (`ERR allocation
  stream already active`).
- Tags are **not** assigned to streamed allocations (tagging every allocation
  would be prohibitively expensive). To inspect one of the allocated objects,
  follow up with `instances <fqcn>` once you know the class to look at.

## Wire protocol (agent side)

```
ALLOC_STREAM <sample> [filter] [stack_depth]
  -> OK streaming sample=<n> filter=<spec|(none)> stacks=<d>
  -> <size>\t<fqcn>\t<thread>[\t<frame;frame;…>]   (repeated)
  -> MEM <anon_rss_kb> <swap_kb> <total_kb> (~1/s, interleaved)
  <- ALLOC_STOP                             (client, any time)
  -> END <sent> dropped=<n> seen=<n>
```

`filter` is a comma-separated list of FQCN prefixes; a token starting with
`-` is an exclusion (e.g. `com.example,-com.example.metrics`). `seen` counts
every allocation observed while streaming (before sampling and filtering);
`dropped` counts events lost to ring-buffer overflow.
