# Invoking methods on heap objects

`conn.invoke(tag, method_name)` calls a no-arg instance method on a tagged
heap object via JVMTI. Useful when:

- The data you want is computed (`isInitialized`, `isDisplayableOnHomescreen`)
  rather than stored in a field.
- You need an enum's `name` / `ordinal`.
- A field's type is opaque and `toString()` returns something readable.

## Limitations

| Constraint | Detail |
|------------|--------|
| **No-arg only** | Methods with parameters are not exposed. The agent calls `Method.invoke(receiver)` with no extra args. |
| **One method per call** | Each `invoke` is a socket round-trip. Don't loop over thousands of objects with it — fall back to direct `fields()` reads. |
| **No exceptions** | If the method throws, the agent returns `ERR …`. Treat any non-`OK` reply as a failure. |
| **No JNI synthetics** | Compiled property accessors (`getFoo`) work; bridge synthesis around inline reified is fragile. Prefer direct field reads when available. |

## Common return-shape parsing

### Boolean property

Kotlin compiles `val isReady: Boolean` to a `getIsReady(): boolean` accessor:

```python
ok = conn.invoke(tag, 'getIsReady').strip() in ('true', '1')
```

### Enum `name`

```python
name_response = conn.invoke(enum_tag, 'name')   # → '"FOO"' (quoted)
enum_name = name_response.strip().strip('"')
```

### Object return

The agent returns objects as a tag reference, optionally with a string preview:

```
OK tag=123 java.lang.String "preview…"
```

Parse it back to a tag, then fetch the value:

```python
import re
result = conn.invoke(tag, 'toString')
m = re.search(r'tag=(\d+)', result)
if m:
    s = conn.string(int(m.group(1)))
```

### Iterator pattern (used by `list_elements`)

```python
iterator_tag = int(re.search(r'(\d+)', conn.invoke(list_tag, 'iterator')).group(1))
while conn.invoke(iterator_tag, 'hasNext').strip() in ('true', '1'):
    elem_tag = int(re.search(r'(\d+)', conn.invoke(iterator_tag, 'next')).group(1))
    …
```

## When invoke is the only option

`conn.fields()` on Java arrays returns ART shadow fields, not array elements.
If you need array contents and the array isn't wrapped in a List, you have to
write a tiny helper class on the JVM side that exposes a no-arg `getElements`
returning a `List<E>`, then invoke that. In practice this rarely comes up —
most Kotlin idioms wrap arrays in collections already.

## Don't forget cleanup on exception

`invoke` failures are non-fatal at the protocol level (the agent stays
attached), but if you've written a script that loops over thousands of
objects and one invoke raises in your wrapper code, make sure the outer
`finally: conn.close(); conn.cleanup_forward()` still runs.
