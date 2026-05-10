# Recipe — Snapshot diff: "what grew during this flow?"

The single most-asked Android memory question is *"my heap grew during this
user flow — what got allocated and didn't get freed?"*. JVMTI lets you answer
it by aggregating per-class counts at two points in time and diffing.

## When to use

Snapshot diff is for **unknown leaks** — you don't yet know which class is
the culprit. If you already suspect one, **skip snapshots entirely** and go
straight to:

```bash
python3 $HS instances <pkg> <suspected.fqcn>      # is it on the heap?
python3 $HS fields    <pkg> <tag>                  # mDestroyed=true?
python3 $HS retainers <pkg> <tag>                  # who's holding it?
```

That path is instant — no flow repetition, no `--min-delta` tuning, no waiting
on full-heap snapshots. Use snapshot diff only when you can't name the class.

Use snapshot diff when:

- Repro: do a flow, *suspect it leaks* but don't know what (login → logout,
  open screen → close it, push a list item → pop it).
- Symptoms: monotonic memory growth on each repetition, OOM after N navigations,
  bitmap counts climbing, app feels slower over time.
- You want to compare "before flow" vs "after flow" to find what grew.

## Workflow

```bash
HS=~/.claude/skills/heapstream/heapstream.py
PKG=com.example.app

# 1. Settle the app (close all screens you'll measure against, force a GC by
#    backgrounding/foregrounding once if useful), then snapshot.
python3 $HS snapshot save $PKG before

# 2. Run the suspected flow N times. More repetitions = clearer signal.
#    e.g. login → logout × 5

# 3. Snapshot again.
python3 $HS snapshot save $PKG after

# 4. Diff.
python3 $HS snapshot diff $PKG before after
```

The diff prints classes ordered by `|Δcount|` (largest delta first):

```
FQCN                            Δcount     count   Δbytes        bytes
─────────────────────────────── ──────  ────────  ───────  ─────────────
com.example.LoginViewModel         +5      0→5    +12 KiB  0→12 KiB
android.graphics.Bitmap            +3     9→12    +1.2 MiB 3.6→4.8 MiB
com.example.OldThing               -1      5→4    -400 B   2.1→1.7 KiB
```

Reading the table:
- **Positive Δcount, no shrink elsewhere**: leaked instances per repetition.
  If you ran the flow 5×, expect Δcount divisible by 5 for the leaker.
- **Bitmap growing** with stable app-class count: image cache eviction issue or
  `Bitmap.recycle()` not called.
- **Δcount = 0 but Δbytes ≠ 0**: same instances, different sizes (a `String`
  field grew, a backing array reallocated, etc.).

## Common knobs

```bash
# Scope the snapshot to your package (much faster on a big heap):
python3 $HS snapshot save $PKG before --prefix com.example

# Sort by byte delta instead of count (find what's eating memory, not what
# leaked instance-wise):
python3 $HS snapshot diff $PKG before after --by-bytes

# Default --min-delta is 1 — every changed class shows up. ONLY raise this
# if you ran your flow many times AND the result is overwhelming. A single-
# iteration leak appears at Δcount=1; --min-delta 5 will hide it.
# Example: after a 10-iteration repro, --min-delta 5 cuts noise from
# fragments and view-models that legitimately come and go.
python3 $HS snapshot diff $PKG before after --min-delta 5

# Focus on your code only:
python3 $HS snapshot diff $PKG before after --filter '^com\.example\.'

# Pipe to other tools:
python3 $HS snapshot diff $PKG before after --format json | jq '.[].fqcn'
```

## Storage

Snapshots live at `~/.cache/heapstream/snapshots/<package>/<name>.json`
(override the base with `HEAPSTREAM_HOME`). Format is stable JSON — safe to
commit, share, or archive.

```bash
python3 $HS snapshot list                  # all packages
python3 $HS snapshot list com.example.app  # snapshots for one package
```

## Caveats

- **Tags are not stable across attaches.** The diff is class-aggregate only —
  it tells you "5 new `Foo` instances" but not *which* ones. Once a class is
  named, use `instances $PKG <fqcn>` and `fields <tag>` to find retainers.
- **Full snapshots are slow on big heaps.** Each class is one round-trip; an
  unfiltered Android app may be 10–30k classes. Use `--prefix` whenever you
  can — narrows to ~hundreds and finishes in a few seconds.
- **GC timing matters.** Force the JVM into a clean-ish state before each
  snapshot (background/foreground the app, or trigger `Runtime.gc()` from a
  debug menu) so transient allocations don't show up as "growth".
- **Some classes error on `INSTANCES`** (synthetic classes, primitive arrays
  in some VMs) — they're silently skipped. The skipped set is consistent
  between two snapshots, so it doesn't affect the diff.

## When you've found the leaker

Once `diff` names a class:

```bash
python3 $HS instances $PKG com.example.LoginViewModel --limit 10
# Pick a tag from the list, then:
python3 $HS fields $PKG <tag>
```

Field inspection from there is the same as any other heap investigation —
look for held listeners, captured `Context`, retained jobs/coroutines, etc.
