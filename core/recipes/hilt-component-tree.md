# Hilt component tree — what's actually wired right now

Use when the user asks any of:

- "Which Hilt components are alive?"
- "What modules are wiring my singleton scope?"
- "Which `@Provides` bindings have actually been built vs deferred?"
- "What's the live dependency graph look like?"
- "Which Activity owns this Hilt scope?"
- Symptoms like *"two ActivityCImpl alive when I only opened one Activity"*
  (potential scope leak — see the activity-leak recipe to confirm).

## TL;DR

```bash
python3 <skill>/heapstream.py hilt-tree <package> --prefix <your.app.package>
```

prints, for every live `*CImpl`:

- which `@Module` instances it holds
- a count + sample of bindings split into **Resolved** / **Unresolved** / **Raw**
- for non-singleton scopes, the Activity/Fragment/Service that owns it (via
  retainer climb through the `*ComponentManager`).

## Class-name conventions Hilt emits

Hilt's annotation processor (verified ≥ 2.40) emits the same shape for every
app:

| Class kind | Pattern | Lives at |
|---|---|---|
| Component interface | `<App>_HiltComponents$<Scope>C` | `<app.pkg>` |
| Generated component root | `Dagger<App>_HiltComponents_SingletonC` | `<app.pkg>` |
| Component impls | `Dagger<App>_HiltComponents_SingletonC$<Scope>CImpl` | nested inside the root |
| Component manager (Activity/Fragment) | `dagger.hilt.android.internal.managers.<Scope>ComponentManager` | dagger.hilt |
| Module instance (where the @Provides methods live) | `<package>.<Foo>Module` (held as a field on the singleton CImpl) | user's code |
| Provider wrapper | `dagger.internal.DoubleCheck` / `SingleCheck` / `DelegateFactory` / `MapFactory` / `SetFactory` / `InstanceFactory` | dagger.internal |
| Dispatch class | `…<Scope>CImpl$SwitchingProvider` (`{id: int, <component_ref>}`) | nested inside its CImpl |

`<Scope>` is one of: `Singleton`, `ActivityRetained`, `Activity`, `ViewModel`,
`Fragment`, `View`, `ViewWithFragment`, `Service` — Hilt always nests them in
parent → child order inside `SingletonC`.

## The drill paths

### 1 — Discover live components

The CLI subcommand does this for you, but the underlying logic:

```python
from core.lib import find_hilt_components, HILT_SCOPES
components_by_scope = find_hilt_components(conn, prefix='com.example')
# {'SingletonC': ['…$SingletonCImpl'], 'ActivityRetainedC': [...], ...}
```

For each FQCN, `conn.instances(fqcn)` gives the live instance tags + counts.
The count itself is a sanity check: typically 1 `SingletonCImpl`, N
`ActivityCImpl` matching the activity back-stack, 0 `Fragment`/`Service`/`View`
impls if nothing's been injected at those scopes yet.

### 2 — Read modules off a CImpl

The component-impl stores every `@Module` it needs as a plain object field —
its name matches the module class in camelCase (e.g. `applicationContextModule`
for Hilt's built-in `ApplicationContextModule`). Static `@Provides` methods
don't need a module instance, so smaller scopes (`ActivityRetainedC`,
`ActivityC`) often hold **zero modules** even though they have plenty of
bindings.

```python
modules, bindings = walk_hilt_component(conn, component_tag)
# modules: [(field_name, module_fqcn, module_tag), ...]
```

### 3 — Classify each binding (the key insight)

Every `dagger.internal.Provider` field on the component is one binding. Its
runtime class tells you the scope + caching policy:

| Wrapper | Means | What `instance` / `provider` hold |
|---|---|---|
| `DoubleCheck` | `@Singleton`-style memoised, thread-safe | `instance` cached after first `get()`; `provider` nulled out |
| `SingleCheck` | `@Reusable`-style memoised, non-locking | same shape as DoubleCheck |
| `SwitchingProvider` (raw) | No caching — `get()` runs every call | just `{id, component_ref}` |
| `DelegateFactory` | Forward declaration for a binding cycle | `delegate` field set after init |
| `MapFactory` / `SetFactory` | Multibinding aggregator | a contributors map/set |
| `InstanceFactory` | `dagger.internal.InstanceFactory.create(x)` — fixed value | the value |

```python
b = read_provider(conn, field_name, ptag)   # → ProviderInfo
b.state                                     # 'resolved' | 'unresolved' | 'raw'
b.wrapper_class                             # DoubleCheck / SingleCheck / …
b.instance_tag, b.instance_class            # when state == 'resolved'
b.switch_id                                 # when state == 'unresolved' or 'raw' SwitchingProvider
```

### 4 — Map back to a real-world owner (Activity/Fragment scopes)

Climb retainers from the CImpl. Hilt holds each child component through a
`*ComponentManager` which itself is stored on the Activity/Fragment:

```
ActivityCImpl   ← FIELD ←   ActivityComponentManager   ← FIELD ←   <YourActivity>
```

`find_scope_owner(conn, component_tag)` does the climb, skipping over
`dagger.*`, `_HiltComponents_*`, `java.util.*`, and `androidx.lifecycle.ViewModel*`
transit nodes.

## Gotchas

### The `UNINITIALIZED` sentinel

`DoubleCheck` and `SingleCheck` initialise their `instance` field to a shared
`java.lang.Object` sentinel meaning "not yet computed." A naive
"`instance != null` ⇒ resolved" check will treat every wrapped-but-deferred
binding as resolved. The reliable check is:

```python
inst_class = conn.class_of(inst_field.ref_tag)
is_resolved = (inst_class != 'java.lang.Object')
```

`read_provider` in `core/lib.py` handles this — don't reinvent it.

### Once resolved, the Factory is gone

After the first `get()`, `DoubleCheck.provider = null` so the underlying
`_Factory` / `SwitchingProvider` can be GC'd. Result: for resolved bindings
you can read the **concrete instance class** but not the module/method that
produced it. For unresolved bindings the inverse holds — you have the
`SwitchingProvider.id` but not the instance.

### Modern Dagger uses one SwitchingProvider per component

Older Dagger emitted one `<Module>_<provideX>Factory` class per `@Provides`
method. Modern Dagger (`enableExperimentalSwitchingProviders = true` by
default in ≥2.41) consolidates all of a component's bindings into a single
nested `SwitchingProvider` whose `get()` is a giant `switch(id)`. The
`id → @Provides method` mapping lives in source, not on the heap. Field names
on the component impl recover ~95% of that information because Dagger names
the field `<methodName>Provider`. If you need authoritative attribution,
dexdump `SwitchingProvider.get()` once and produce an id-table.

### Numbered `$SwitchingProvider$N` anonymous classes

Some resolved bindings show their instance class as
`…$SingletonCImpl$SwitchingProvider$N`. These are anonymous inner-class
implementations of an `@AssistedInject`-generated factory interface — the
binding **type** is itself a factory whose implementation is a lambda. Treat
them as resolved; drill into the user's `*Factory` interface to see what they
construct.

### Static `@Provides` ⇒ no module instance on the CImpl

Don't conclude "this scope has no modules" just because `walk_hilt_component`
returned an empty modules list. Hilt only stores a module instance when the
module has instance-method `@Provides` (i.e. `@Provides fun foo(): Foo` on a
class, not an object). All-static / `@Binds`-only modules contribute zero
fields.

## Worked example

```
$ python3 <skill>/heapstream.py hilt-tree com.example.myapp --prefix com.example

==============================================================================
  SingletonC — tag 304
==============================================================================
  com.example.myapp.DaggerMyApp_HiltComponents_SingletonC$SingletonCImpl

  Modules (4):
    • applicationContextModule       ApplicationContextModule   [dagger.hilt.android.internal.modules]
    • networkModule                  NetworkModule              [com.example.myapp.di]
    • databaseModule                 DatabaseModule             [com.example.myapp.di]
    • analyticsModule                AnalyticsModule            [com.example.myapp.di]

  Bindings: 47 total
  Wrapper distribution:
     31  DoubleCheck
     12  SingleCheck
      4  SwitchingProvider

  Resolved (instance built): 22
    [DoubleCheck] okHttpClientProvider               → OkHttpClient
    [DoubleCheck] retrofitProvider                   → Retrofit
    [SingleCheck] userRepositoryProvider             → UserRepositoryImpl
    ...

  Unresolved (wrapped, get() not called): 21
    [DoubleCheck] crashReporterProvider              (switch id=12)
    [SingleCheck] featureFlagsProvider               (switch id=8)
    ...

==============================================================================
  ActivityC #1/1 — tag 308
==============================================================================
  owner: MainActivity (tag=247) [com.example.myapp.MainActivity]
  ...
```

## Cross-references

- `core/recipes/leak-activity.md` — if you see >1 `ActivityCImpl` for the same
  Activity class, the second instance is held by a leaked Activity. Confirm
  with `mDestroyed` + climb retainers to a `STATIC_FIELD`.
- `core/recipes/snapshot-diff.md` — capture before/after a flow and filter
  the diff to `*CImpl` / `*Factory` / `SwitchingProvider` to see which scope
  grew.
- `core/recipes/invoke-methods.md` — if you want to call `Provider.get()` on
  a deferred binding to force resolution (rarely useful — mutates state).
