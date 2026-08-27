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

## CLI

```bash
# Everything, live, one line per allocation; Ctrl-C for the aggregate table
python3 <skill>/heapstream.py allocs <pkg>

# Only your classes, for exactly 10 seconds
python3 <skill>/heapstream.py allocs <pkg> --prefix com.example --duration 10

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
```

Every mode ends with a per-class aggregate (count + bytes, sorted by bytes)
and totals including the agent's `dropped` and `seen` counters.

## Typical investigations

| Question | Command |
|----------|---------|
| "What allocates while I scroll this list?" | `allocs <pkg> --duration 10 --summary` — start it, scroll, read the table. |
| "Which class's count is climbing too fast?" | `allocs <pkg> --summary --sort growth` — each class is compared to its *own* trailing rate (EMA), so steady churn sinks and accelerating classes float up with a red ▲. |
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
ALLOC_STREAM <sample> [prefix]
  -> OK streaming sample=<n> prefix=<p|(none)>
  -> <size>\t<fqcn>\t<thread>      (repeated)
  <- ALLOC_STOP                     (client, any time)
  -> END <sent> dropped=<n> seen=<n>
```

`seen` counts every allocation observed while streaming (before sampling and
prefix filtering); `dropped` counts events lost to ring-buffer overflow.
