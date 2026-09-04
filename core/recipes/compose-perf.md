# Compose performance — recompositions, unstable models, state writes

Jetpack Compose performance problems are almost always one of three things:
a composable recomposing more often than its inputs change, a model class
Compose cannot prove stable (so every recomposition re-runs everything that
reads it), or state being written more often than the screen can render.
The `compose` preset plus probes on your own composables show all three.

## Find the composables first

You rarely know which composable functions matter on a screen you didn't
write. Debuggable Compose builds call
`androidx.compose.runtime.ComposerKt.sourceInformation(composer, info)` for
every composable as it composes, with `info` shaped like
`C(FunctionName)P(params)…:File.kt#hash`. Probing that one method for a
minute gives a histogram of what is really on screen:

```bash
<skill>/heapstream probe <pkg> --preset compose-discover --format jsonl --duration 60 > discover.jsonl
```

Group the `args` text by its `C(...)` name (or by `argsfp`) and count; the
file name after the colon maps to the `…Kt` class (`Foo.kt` → `…FooKt`) for
the `--target` list of the second pass. Compose's own internals (LazyLayout
item factories, `CompositionLocalProvider`, `AnimatedVisibility`) will top
the list; skip those and take the app-level entries. This is the "which
composables are hot" answer; the targeted pass below answers "why".

## Run it

```bash
<skill>/heapstream probe <pkg> --preset compose \
    --target com.example.feed.FeedScreenKt.FeedScreen \
    --target com.example.feed.FeedScreenKt.FeedRow \
    --duration 20 --summary
```

Composables compile to static methods on the file's `…Kt` class, with two or
three trailing parameters the source never shows: `Composer $composer`,
`int $changed` and, when the function has default arguments, `int $default`.
The CLI recognises that signature shape from the `sig=` the agent returns and
treats such targets as composables automatically.

Under `--preset compose`, composable targets get argument fingerprinting on,
so every recomposition carries a per-parameter `hashCode` list. Compose's
`SnapshotMutableStateImpl.setValue` is probed too, with the state holder
tagged.

## What the report shows

**Recompositions per target**, per second and per frame, with the share
whose parameters were all equal to the previous call. A composable that
recomposes with identical inputs is either being called from a parent that
recomposes too much, or reads state it does not need.

**Unstable parameters.** For each parameter position the CLI compares the
fingerprint with the previous call and reads the matching 3-bit slice of
`$changed`. Equal value but "changed" bits means Compose could not skip:
the parameter's class is not stable. The report names the position and,
when rendered, the class. Typical culprits: a data class holding a `List`
or `Map` (interfaces are unstable), a class from another module without
`@Stable`/`@Immutable`, a lambda capturing unstable state. Fix by using
`kotlinx.collections.immutable` types, annotating with `@Immutable`, or
enabling the Compose compiler's strong-skipping mode and stability config.

**State writes vs recompositions per frame.** `setValue` events are bucketed
by frame alongside recompositions. Many writes per frame to the same state
holder (its tag repeats) with a recomposition storm following it points at
a producer writing faster than the UI can consume, for example a collector
setting state on every emission instead of debouncing or using
`collectAsStateWithLifecycle` with distinct values. Use the tag to find the
owner:

```bash
<skill>/heapstream retainers <pkg> <tag>     # who holds this MutableState
<skill>/heapstream fields <pkg> <tag>        # its current value
```

**Model-layer time.** Add `--target` on view-model or repository functions
that run per emission (mappers, sorters, formatters). They appear in the same
ranked list with wall/CPU time and exclusive time, so "the mapper runs 60
times a second and takes 3 ms" is visible next to the recompositions it
causes.

## Caveats

- Debuggable builds only. Release-mode Compose (inlined lambdas, skipping
  decisions changed by R8) is out of reach, like everything else heapstream
  does.
- The `$changed` heuristic is exactly that: bits `0b010` in a slot mean
  "different", `0b001` "same", `0b000` "uncertain". The CLI counts a slot as
  changed only when it reads "different". Compose compiler versions have
  kept this encoding stable, but treat the unstable-parameter list as a
  strong hint, not proof. Confirm with the Compose compiler's stability
  report.
- Probing a composable adds the hook overhead to every recomposition. Keep
  the target list short and the run brief.
