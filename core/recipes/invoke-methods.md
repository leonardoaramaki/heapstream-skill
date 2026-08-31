# Invoking methods on heap objects

`heapstream invoke <pkg> <tag> <method>` calls a no-arg instance method on a
tagged heap object via JVMTI. Useful when:

- The data you want is computed (`isInitialized`, `isDisplayableOnHomescreen`)
  rather than stored in a field.
- You need an enum's `name` / `ordinal`.
- A field's type is opaque and `toString()` returns something readable.

## Limitations

| Constraint | Detail |
|------------|--------|
| **No-arg only** | Methods with parameters are not exposed. The agent calls `Method.invoke(receiver)` with no extra args. |
| **One method per call** | Each `invoke` is a socket round-trip. Don't loop over thousands of objects with it — fall back to direct `fields` reads. |
| **No exceptions** | If the method throws, the agent returns `ERR …`. Treat any non-`OK` reply as a failure. |
| **No JNI synthetics** | Compiled property accessors (`getFoo`) work; bridge synthesis around inline reified is fragile. Prefer direct field reads when available. |

## Common return-shape parsing

### Boolean property

Kotlin compiles `val isReady: Boolean` to a `getIsReady(): boolean` accessor:

```bash
heapstream invoke <pkg> <tag> getIsReady    # → "true" / "false"
```

### Enum `name`

```bash
heapstream invoke <pkg> <enum_tag> name     # → "FOO" (quoted)
```

### Object return

The agent returns objects as a tag reference, optionally with a string preview:

```
OK tag=123 java.lang.String "preview…"
```

Parse the `tag=` back out, then fetch the value:

```bash
heapstream invoke <pkg> <tag> toString      # → tag=123 java.lang.String "…"
heapstream string <pkg> 123
```

### Iterator pattern (what `list-elements` does internally)

```bash
heapstream invoke <pkg> <list_tag> iterator   # → tag=<it>
heapstream invoke <pkg> <it> hasNext          # loop while "true"
heapstream invoke <pkg> <it> next             # → tag per element
# …or just: heapstream list-elements <pkg> <list_tag>
```

## When invoke is the only option

`fields` on Java arrays returns ART shadow fields, not array elements.
If you need array contents and the array isn't wrapped in a List, you have to
write a tiny helper class on the JVM side that exposes a no-arg `getElements`
returning a `List<E>`, then invoke that. In practice this rarely comes up —
most Kotlin idioms wrap arrays in collections already.

## Failure behaviour

`invoke` failures are non-fatal at the protocol level — the agent stays
attached and the CLI exits non-zero with the `ERR …` line. Scripted loops over
many objects should tolerate individual failures and continue.
