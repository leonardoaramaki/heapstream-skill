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

```python
fields = {f.name: f for f in conn.fields(json_tag)}
content_field = fields.get('content')
if content_field and content_field.ref_tag:
    value = conn.string(content_field.ref_tag)
```

`isString` distinguishes `"42"` (string) from `42` (number). Both have a
`content` field carrying the raw text.

## JsonNull

A singleton with no `content` field. Detect it by the FQCN
(`kotlinx.serialization.json.JsonNull$INSTANCE`) or by `content` being absent
in `fields()`.

## JsonArray / JsonObject

These wrap a `List<JsonElement>` / `Map<String, JsonElement>` respectively.
There is no `content` field. Two options:

1. **Recurse**: drill into `.content` (the wrapped collection) and walk it
   with `list_elements` / `traverse_linked_hash_map`, calling
   `read_json_element` on each child tag.
2. **Bail to toString**: when you only need a flat preview, fall back:

```python
result = conn.invoke(json_tag, 'toString')
m = re.search(r'tag=(\d+)', result)
if m:
    return conn.string(int(m.group(1)))
```

The `core.lib.read_json_element` helper does the JsonPrimitive read first and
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
