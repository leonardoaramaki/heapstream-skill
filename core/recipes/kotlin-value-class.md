# Kotlin value classes on the heap

Kotlin `value class` (formerly `inline class`) wrappers like

```kotlin
@JvmInline
value class UserId(val stringValue: String)
```

show up in two very different shapes on the heap depending on how they're used.

## Inlined: looks like the underlying type

When a value class is used as a property of a `data class` or as a local, the
Kotlin compiler **inlines** it away. The field on the enclosing object has the
underlying type:

```kotlin
data class Row(val rowId: RowId, val name: String)
//                       ^ shows on heap as java.lang.String, NOT a RowId wrapper
```

```
$ heapstream fields <pkg> <row_tag>
  rowId  java.lang.String  tag=42 "rec1234"
  name   java.lang.String  tag=43 "Alice"
```

No drill needed: read the String tag directly with `conn.string()`.

## Boxed: looks like a wrapper object

When a value class is used in a generic position (collection element, generic
function arg, returned from a `Map` lookup), Kotlin **boxes** it. The heap row
is a real `UserId` object with a single field:

```kotlin
val ids: List<UserId> = listOf(UserId("usr1"), UserId("usr2"))
//                ^ on heap: ArrayList of UserId boxes, each with .stringValue
```

```
$ heapstream fields <pkg> <user_id_box_tag>
  stringValue  java.lang.String  tag=99 "usr1"
```

Drill: `box → stringValue → String`.

## How to recognise the boxed shape

The class FQCN matches your value-class type (e.g. `com.example.UserId`) and
its only field is named like the underlying type's accessor — `stringValue`,
`intValue`, etc. `heapstream list-elements` + a per-element `fields` read handles the
common `List<MyValueClass>` case.

## Composite-key keys in maps

A frequent gotcha is a `Map<Composite, V>` where `Composite` is a `data class`
holding several value-class IDs. Each key is a real heap object whose fields
mix inlined Strings and boxed wrappers depending on the declaration site:

```kotlin
data class TableKey(val applicationId: ApplicationId, val tableId: TableId)
```

`fields <key_tag>` will show both `applicationId` and `tableId` as
`java.lang.String` (the value classes were inlined into the data class). No
extra drill needed — read the String tags directly.

## Don't do this

Calling `.toString()` on a boxed value class via `invoke()` returns the wrapped
string, but it's slower than reading `stringValue` directly because invoke
allocates a fresh String on every call. Use `fields()` + `string()`.
