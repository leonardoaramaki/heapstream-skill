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
$ heapstream.py fields <flow_tag>
  _state$volatile      java.lang.Object         tag=… (the current value)
  _updateCollectors$…  …                        (subscriber bookkeeping)
  slots$volatile       …
```

## Reading common payload types

### `StateFlow<String>` (or `StateFlow<MyId>` where MyId wraps a String)

```python
from core.lib import read_stateflow_string
value = read_stateflow_string(conn, flow_tag)
```

Drill chain: `flow → _state$volatile → stringValue → String`.

If the payload is a plain `String` (no value-class wrapper), the helper still
works: `stringValue` lookup falls through and the helper returns ''. In that
case, drop down to manual drilling:

```python
ff = {f.name: f for f in conn.fields(flow_tag)}
state_tag = ff['_state$volatile'].ref_tag
value = conn.string(state_tag)
```

### `StateFlow<Map<…>>`

```python
from core.lib import read_stateflow_map_tag, traverse_linked_hash_map
map_tag = read_stateflow_map_tag(conn, flow_tag)
for k_tag, v_tag in traverse_linked_hash_map(conn, map_tag):
    …
```

For `MutableStateFlow<Map<…>>`, `_state$volatile` IS the map directly — no
further drill needed.

### `StateFlow<List<…>>`

```python
ff = {f.name: f for f in conn.fields(flow_tag)}
list_tag = ff['_state$volatile'].ref_tag
for elem_tag in list_elements(conn, list_tag):
    …
```

### `StateFlow<Boolean>` / `StateFlow<Int>` / primitive payloads

Primitives are boxed inside the `_state$volatile` slot. Read the box's
single field:

```python
ff = {f.name: f for f in conn.fields(flow_tag)}
box = {f.name: f for f in conn.fields(ff['_state$volatile'].ref_tag)}
value = box['value'].value   # field's `value` is the literal "true"/"42"/…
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
