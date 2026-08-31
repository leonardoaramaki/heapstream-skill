# StateFlow / MutableStateFlow

Reading the current value of a `StateFlow<T>` is a two-hop drill on the heap.

## The shape

`MutableStateFlow` (and read-only `StateFlow` views over it) hold their current
value in a `volatile` field on the implementation class
(`StateFlowImpl` in `kotlinx.coroutines.flow`):

```
flow_object
└── _state$volatile  →  T  (or a sentinel "NULL" object when unset)
```

```
$ heapstream fields <pkg> <flow_tag>
  _state$volatile      java.lang.Object         tag=… (the current value)
  _updateCollectors$…  …                        (subscriber bookkeeping)
  slots$volatile       …
```

## Reading common payload types

### `StateFlow<String>` (or `StateFlow<MyId>` where MyId wraps a String)

```bash
heapstream stateflow <pkg> <flow_tag>     # prints the value tag + class,
                                          # and the text when it's a String
```

Drill chain: `flow → _state$volatile → value`. For a value-class wrapper,
follow up with `heapstream fields <pkg> <value_tag>` and read `stringValue`
(then `heapstream string <pkg> <string_tag>`).

### `StateFlow<Map<…>>`

```bash
heapstream stateflow   <pkg> <flow_tag>   # → map tag
heapstream map-entries <pkg> <map_tag>    # → (key_tag, value_tag) per entry
```

For `MutableStateFlow<Map<…>>`, `_state$volatile` IS the map directly — no
further drill needed.

### `StateFlow<List<…>>`

```bash
heapstream stateflow     <pkg> <flow_tag>   # → list tag
heapstream list-elements <pkg> <list_tag>   # → tag + class per element
```

### `StateFlow<Boolean>` / `StateFlow<Int>` / primitive payloads

Primitives are boxed inside the `_state$volatile` slot. Read the box's
single field:

```bash
heapstream stateflow <pkg> <flow_tag>     # → box tag (java.lang.Boolean, …)
heapstream fields    <pkg> <box_tag>      # `value` holds the literal "true"/"42"/…
```

## SharedFlow vs StateFlow

`SharedFlow` (without the `State` prefix) does **not** hold a current value in
a single slot — emissions live in a ring buffer. The drill is much messier and
not generally useful for "what's the latest value?" questions. Refactor the
producer to a StateFlow if you need cheap heap visibility into latest state.

## Sentinel for unset state

`StateFlowImpl` uses an internal sentinel to represent "no value yet", but in
practice you'll see a real value in `_state$volatile` for any flow created with
a non-null initial value (the most common case). If you see `null` or an
unrecognisable type, that's the sentinel — treat it as "not initialised".
