# Reading kotlinx.serialization JsonElements

Apps that store partially-typed data (e.g. cell values for arbitrary column
types, dynamic config blobs) often hold values as
`kotlinx.serialization.json.JsonElement`. Reading them off the heap takes one
of three paths depending on which subclass the field is.

## JsonPrimitive (string / number / boolean)

Direct field read:

```
JsonPrimitive
├── content    java.lang.String   "the value as text"
└── isString   boolean            true if quoted in JSON
```

```bash
heapstream fields <pkg> <json_tag>          # content → tag=N "…"
heapstream string <pkg> <content_tag>
# …or in one step: heapstream json-element <pkg> <json_tag>
```

`isString` distinguishes `"42"` (string) from `42` (number). Both have a
`content` field carrying the raw text.

## JsonNull

A singleton with no `content` field. Detect it by the FQCN
(`kotlinx.serialization.json.JsonNull$INSTANCE`) or by `content` being absent
in `fields`.

## JsonArray / JsonObject

These wrap a `List<JsonElement>` / `Map<String, JsonElement>` respectively.
There is no `content` field. Two options:

1. **Recurse**: drill into `.content` (the wrapped collection) and walk it
   with `list-elements` / `map-entries`, calling `json-element` on each child
   tag.
2. **Bail to toString**: when you only need a flat preview, fall back to
   `heapstream invoke <pkg> <json_tag> toString` and resolve the returned
   String tag.

`heapstream json-element <pkg> <tag>` does the JsonPrimitive read first and
falls back to toString for the composites — convenient default for
"give me a string preview of this cell value".

## Why not always `toString`?

`JsonElement.toString()` on a deeply nested object allocates a fresh String
**every call**. For a screen full of cells (hundreds of JsonElements), that's
hundreds of allocations and `invoke` round-trips. Direct field reads are
~10× faster.

## Versioning gotcha

The internal layout of `JsonPrimitive` has been stable since kotlinx.serialization
1.0, but the package/FQCN of `JsonNull` differs between Kotlin/JVM and
Kotlin/Multiplatform builds. Match by simple-name (`JsonNull`) rather than full
FQCN if you need cross-version tolerance.
