# Reading Kotlin / Java collections

Two big traps the JVMTI agent doesn't shield you from.

## ArrayList — don't read the backing array

The obvious approach — drill into `ArrayList.elementData` and read its fields —
**doesn't work**. JVMTI `GetClassFields()` on a Java `Object[]` returns ART
shadow fields (`length`, internal accounting), not the array elements
themselves. You get back rows like:

```
$ heapstream.py fields <array_tag>
  $shadow$_klass_  …
  $shadow$_monitor_  …
```

That's it.

### Use the iterator pattern instead

```python
from core.lib import list_elements
for elem_tag in list_elements(conn, list_tag):
    …
```

Implementation: invokes `iterator()`, then loops `hasNext()` + `next()`.
Slower than direct reads (one socket round-trip per element) but reliable.

For `List<String>` and `List<MyValueClass>` see the dedicated helpers
`read_string_list` and `read_string_wrapper_list`.

## LinkedHashMap — head→after chain, not the bucket array

`HashMap` and `LinkedHashMap` store entries in a bucket array (`table`). Same
JVMTI limitation — you can't iterate the array's slots directly.

`LinkedHashMap` (which is also what Kotlin's `linkedMapOf` and stdlib `Map`
produce by default) maintains a **doubly-linked insertion-order chain**:

```
map
├── head   → first Entry (insertion order)
└── tail   → last  Entry

Entry
├── key
├── value
├── before  → previous entry in insertion order
└── after   → next     entry in insertion order
```

Walk `head → after → after → …` to enumerate entries:

```python
from core.lib import traverse_linked_hash_map
for key_tag, value_tag in traverse_linked_hash_map(conn, map_tag):
    …
```

The helper guards against malformed/circular chains with a visited-set.

## Plain `HashMap` (no insertion order)

If the heap object is a plain `java.util.HashMap` (not LinkedHashMap), `head`
and `tail` don't exist. You're stuck either:

- `invoke('entrySet')` then iterating it (works, but slow);
- or asking the producer code to switch to LinkedHashMap if it's a
  performance-sensitive query.

In practice, anything Kotlin code creates with `mapOf` / `mutableMapOf` ends up
as a LinkedHashMap, so the `head→after` walk usually applies.

## Sets

`LinkedHashSet` is implemented as a `LinkedHashMap<E, PRESENT>` internally.
Read the underlying `map` field (drill `set.map`) and use
`traverse_linked_hash_map` — the values are an internal sentinel `PRESENT`,
just yield the keys.

## ConcurrentHashMap

Different shape entirely (segmented, then in newer JDKs a Node table). For
read-only inspection of small CHMs, `invoke('toString')` and parse the result.
For larger ones, prefer changing the producer to expose a snapshot via a
StateFlow.
