# heapstream — generic recipes

Pattern-level recipes for investigating live Android heaps with the heapstream
JVMTI agent. These are the idioms you'll hit on almost any Kotlin/JVM Android
app, independent of any specific project.

When investigating a new app:

1. **Find the right entry point** — `heapstream classes <pkg> --prefix com.example`
   to enumerate FQCNs, then `instances <fqcn> --limit 1` to confirm the class is
   alive on the heap.
2. **Map the source to the heap** — open the `.kt` file, then walk the field
   chain in `fields <tag>`. Most Kotlin idioms are documented below.
3. **Build extension helpers** — when you find a useful drill-path, factor it
   into a helper next to your project's domain code so subsequent investigations
   are one function call.

| Recipe | What it covers |
|--------|----------------|
| [`connect.md`](connect.md) | Auto-detecting the target package, multi-process apps |
| [`kotlin-value-class.md`](kotlin-value-class.md) | Drilling into `value class` wrappers — boxed vs inlined |
| [`kotlin-stateflow.md`](kotlin-stateflow.md) | Reading `StateFlow` / `MutableStateFlow` payloads |
| [`kotlin-collections.md`](kotlin-collections.md) | ArrayList via `iterator()`, LinkedHashMap via `head→after` |
| [`kotlinx-serialization.md`](kotlinx-serialization.md) | Reading `JsonElement` / `JsonPrimitive` content |
| [`invoke-methods.md`](invoke-methods.md) | Calling no-arg methods, parsing tag responses |
| [`alloc-stream.md`](alloc-stream.md) | Realtime allocation streaming — "what's allocating right now" |
| [`probe-perf.md`](probe-perf.md) | Performance probes — timing any method, presets, classification of bottlenecks |
| [`compose-perf.md`](compose-perf.md) | Compose recompositions, unstable models, state writes per frame |

## Building blocks (`core/lib.py`)

| Function | Purpose |
|----------|---------|
| `connect(package=None, package_pattern=None)` | Attach the agent. Resolves package from arg, pattern, or `HEAPSTREAM_PACKAGE_PATTERN` env. |
| `detect_package(pattern)` | Substring match against `adb shell ps -A`. |
| `list_elements(conn, tag)` | Iterate any `Iterable` and yield element tags. |
| `read_string_list(conn, tag)` | `List<String>` → `[str, …]`. |
| `read_string_wrapper_list(conn, tag)` | `List<MyId>` (boxed value class) → `[str, …]`. |
| `read_stateflow_string(conn, tag)` | `StateFlow<String>` → `str`. |
| `read_stateflow_map_tag(conn, tag)` | `StateFlow<Map<…>>` → tag of underlying map. |
| `traverse_linked_hash_map(conn, tag)` | Yields `(key_tag, value_tag)` in insertion order. |
| `read_json_element(conn, tag)` | `JsonPrimitive` → `str`; falls back to `toString()`. |
