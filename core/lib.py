"""
Generic helpers for the heapstream JVMTI agent.

These helpers are intentionally project-agnostic: every function here operates on
patterns common to any Kotlin/JVM Android app (StateFlow, value classes, ArrayList
iteration, LinkedHashMap traversal, kotlinx.serialization.JsonElement) and never
references a specific app's class names.

Per-project extensions should layer their own helpers on top of these — pin the
target package inside a thin `connect()` wrapper, add domain-specific drill
helpers, and re-export the generics for convenience. See README.md for an
example extension layout.

Typical usage from an extension script:

    import sys
    from pathlib import Path
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))   # → repo root
    from core.lib import connect, list_elements, traverse_linked_hash_map, ...
"""

from __future__ import annotations

import os
import re
import subprocess
import sys
from dataclasses import dataclass, field
from pathlib import Path
from typing import Iterator, List, Optional, Tuple

# heapstream.py sits at the parent dir of this file (scripts/heapstream/heapstream.py).
# Adding it to sys.path lets `from heapstream import AgentConnection` resolve regardless
# of the caller's CWD.
sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from heapstream import AgentConnection  # noqa: E402


# ──────────────────────────────────────────────────────────────────────────────
# Connection / package detection
# ──────────────────────────────────────────────────────────────────────────────

def detect_package(pattern: str) -> Optional[str]:
    """
    Find the first running Android process whose package name contains [pattern].

    Pattern is a plain substring (not a regex) to keep callers simple. Returns the
    fully-qualified package name (e.g. 'com.example.app') or None if nothing matches.

    Multi-process apps: returns the first match in `adb shell ps -A` output, which is
    typically the main process. Callers that need a non-main process should pass an
    explicit package to [connect] instead.
    """
    try:
        ps_out = subprocess.run(
            ['adb', 'shell', 'ps', '-A'],
            capture_output=True, text=True, timeout=10,
        ).stdout
    except (FileNotFoundError, subprocess.TimeoutExpired):
        return None
    for line in ps_out.splitlines():
        if pattern in line:
            return line.split()[-1]
    return None


def connect(
    package: Optional[str] = None,
    *,
    package_pattern: Optional[str] = None,
) -> Tuple[AgentConnection, str]:
    """
    Attach the JVMTI agent to a running Android app and return (conn, package).

    Resolution order for the target package:
      1. The explicit [package] argument, if provided.
      2. [package_pattern] passed by the caller.
      3. The HEAPSTREAM_PACKAGE_PATTERN environment variable.

    Raises RuntimeError if the package cannot be resolved or the agent fails to ping.
    Callers must release the connection with `conn.close(); conn.cleanup_forward()`.
    """
    if package is None:
        pattern = package_pattern or os.environ.get('HEAPSTREAM_PACKAGE_PATTERN')
        if not pattern:
            raise RuntimeError(
                "connect() needs an explicit `package`, a `package_pattern`, or "
                "the HEAPSTREAM_PACKAGE_PATTERN environment variable.",
            )
        package = detect_package(pattern)
        if not package:
            raise RuntimeError(
                f"No running process matching '{pattern}' found on the connected device/emulator.",
            )

    conn = AgentConnection(package)
    conn.attach()
    conn.connect()
    if not conn.ping():
        conn.close()
        conn.cleanup_forward()
        raise RuntimeError(f"Heap agent in {package} did not respond to PING.")
    return conn, package


# ──────────────────────────────────────────────────────────────────────────────
# List / ArrayList traversal
# ──────────────────────────────────────────────────────────────────────────────

def list_elements(conn: AgentConnection, list_tag: int) -> list[int]:
    """
    Read ArrayList (or any Iterable) elements via iterator() + hasNext() + next().
    Returns a list of element tags (ints).

    Why not just `conn.fields(list_tag)`? On Java arrays (`[Ljava/lang/Object;`)
    that does NOT return the array elements — only ART shadow fields. Always go
    through this helper for ArrayList contents.
    """
    try:
        result = conn.invoke(list_tag, 'iterator')
        m = re.search(r'(\d+)', result)
        if not m:
            return []
        iter_tag = int(m.group(1))
        tags: list[int] = []
        while True:
            if conn.invoke(iter_tag, 'hasNext').strip() in ('false', '0'):
                break
            m2 = re.search(r'(\d+)', conn.invoke(iter_tag, 'next'))
            if not m2:
                break
            tags.append(int(m2.group(1)))
        return tags
    except Exception:
        return []


def read_string_list(conn: AgentConnection, list_tag: int) -> list[str]:
    """Read a List<String> via iterator. Each element is a plain java.lang.String."""
    items: list[str] = []
    for tag in list_elements(conn, list_tag):
        try:
            items.append(conn.string(tag))
        except Exception:
            pass
    return items


def read_string_wrapper_list(conn: AgentConnection, list_tag: int) -> list[str]:
    """
    Read a List whose elements are Kotlin value-class / string-wrapper objects with a
    `.stringValue: String` field. Useful when an inline value class is *boxed* inside
    a generic collection (e.g. `List<MyId>` where `MyId(val stringValue: String)`).
    """
    items: list[str] = []
    for tag in list_elements(conn, list_tag):
        try:
            ef = {f.name: f for f in conn.fields(tag)}
            sv = ef.get('stringValue')
            if sv and sv.ref_tag:
                items.append(conn.string(sv.ref_tag))
        except Exception:
            pass
    return items


# ──────────────────────────────────────────────────────────────────────────────
# StateFlow drilling
# ──────────────────────────────────────────────────────────────────────────────

def read_stateflow_string(conn: AgentConnection, flow_tag: int) -> str:
    """
    Read the current value from a `MutableStateFlow<String>` (or any StateFlow whose
    payload is a Kotlin value-class wrapping a String).

    Drill chain: `flow → _state$volatile → stringValue → String`.
    Returns '' if the flow holds null/empty.
    """
    try:
        ff = {f.name: f for f in conn.fields(flow_tag)}
        state_field = ff.get('_state$volatile')
        if not (state_field and state_field.ref_tag):
            return ''
        state = {f.name: f for f in conn.fields(state_field.ref_tag)}
        sv = state.get('stringValue')
        if sv and sv.ref_tag:
            return conn.string(sv.ref_tag)
    except Exception:
        pass
    return ''


def read_stateflow_map_tag(conn: AgentConnection, flow_tag: int) -> int:
    """
    Read the current value from a `MutableStateFlow<Map<...>>` and return the tag of
    the underlying map (typically a `LinkedHashMap`). Returns 0 when the flow has no
    current value yet.
    """
    try:
        ff = {f.name: f for f in conn.fields(flow_tag)}
        state_f = ff.get('_state$volatile')
        if state_f and state_f.ref_tag:
            return state_f.ref_tag
    except Exception:
        pass
    return 0


# ──────────────────────────────────────────────────────────────────────────────
# LinkedHashMap traversal
# ──────────────────────────────────────────────────────────────────────────────

def traverse_linked_hash_map(
    conn: AgentConnection,
    map_tag: int,
) -> Iterator[Tuple[int, int]]:
    """
    Yield `(key_tag, value_tag)` for each entry in a `LinkedHashMap`, in insertion order.

    Walks the `head → after` chain rather than the bucket array, because JVMTI
    field reads on `Object[]` arrays don't return the elements (just ART shadow
    fields). Visited-set guard protects against malformed/circular chains.
    """
    try:
        mf = {f.name: f for f in conn.fields(map_tag)}
        if not (mf.get('head') and mf['head'].ref_tag):
            return
        entry_tag = mf['head'].ref_tag
        visited: set[int] = set()
        while entry_tag and entry_tag not in visited:
            visited.add(entry_tag)
            ef = {f.name: f for f in conn.fields(entry_tag)}
            key_f = ef.get('key')
            val_f = ef.get('value')
            if key_f and val_f:
                yield key_f.ref_tag, val_f.ref_tag
            next_f = ef.get('after')
            entry_tag = next_f.ref_tag if next_f else None
    except Exception:
        return


# ──────────────────────────────────────────────────────────────────────────────
# kotlinx.serialization.JsonElement
# ──────────────────────────────────────────────────────────────────────────────

def read_json_element(conn: AgentConnection, tag: int) -> str:
    """
    Read a `kotlinx.serialization.json.JsonElement` as a string.

    JsonPrimitive (string/number/boolean) carries `content: String` plus `isString: Boolean`.
    JsonArray / JsonObject have no `content` field — fall back to `toString()` and
    parse the returned String tag, capping output to keep ad-hoc dumps readable.
    Returns '(unreadable)' if any field read raises.
    """
    try:
        f = {fi.name: fi for fi in conn.fields(tag)}
        if f.get('content') and f['content'].ref_tag:
            return conn.string(f['content'].ref_tag)
        if f.get('content') and f['content'].value:
            return f['content'].value
        result = conn.invoke(tag, 'toString')
        m = re.search(r'tag=(\d+)', result)
        if m:
            return conn.string(int(m.group(1)))
        return result.strip()[:200]
    except Exception:
        return '(unreadable)'


# ──────────────────────────────────────────────────────────────────────────────
# Dagger / Hilt component-graph helpers
#
# These functions decode the runtime shape of a Hilt-generated component tree
# on the heap. They make no assumptions about the user's app — components are
# discovered by class-name pattern (`*_HiltComponents_*$*Impl`).
#
# Conventions Hilt's annotation processor emits (verified across multiple
# Hilt versions ≥ 2.40):
#
#   Component impls:    <App>_HiltComponents$<Scope>C                  (interface)
#                       Dagger<App>_HiltComponents_SingletonC          (root)
#                       Dagger<App>_HiltComponents_SingletonC$<Scope>CImpl  (impls)
#   Provider wrappers:  dagger.internal.DoubleCheck    (= @Singleton)
#                       dagger.internal.SingleCheck    (= @Reusable / lazy)
#                       dagger.internal.DelegateFactory (= cycle resolution)
#                       dagger.internal.MapFactory / SetFactory         (= multibindings)
#   Dispatch:           one nested `SwitchingProvider` class per component,
#                       carrying `{id: int, <component_ref>}`. The `id` selects
#                       a case in the generated `get()` switch — mapping it back
#                       to a @Provides method requires source inspection.
#   Sentinel:           DoubleCheck/SingleCheck initialise `instance` to a
#                       shared `java.lang.Object` UNINITIALIZED marker. A
#                       non-null `instance` whose class is literally
#                       `java.lang.Object` is unresolved, not resolved.
# ──────────────────────────────────────────────────────────────────────────────

# Hilt's well-known scope names, in dependency order (parent → child).
HILT_SCOPES = (
    'SingletonC',
    'ActivityRetainedC',
    'ActivityC',
    'ViewModelC',
    'FragmentC',
    'ViewC',
    'ViewWithFragmentC',
    'ServiceC',
)

# Dagger Provider wrappers we know how to decode.
_DAGGER_WRAPPER_PREFIX = 'dagger.internal.'
_DAGGER_RESOLVABLE_WRAPPERS = {
    'dagger.internal.DoubleCheck',  # @Singleton-style memoised
    'dagger.internal.SingleCheck',  # @Reusable-style memoised
}


@dataclass
class HiltComponent:
    """A live Hilt component-impl instance."""
    scope: str          # 'SingletonC', 'ActivityRetainedC', etc.
    fqcn: str           # full impl class name (…_HiltComponents_SingletonC$ScopeCImpl)
    tag: int            # heap tag of this instance
    size: int = 0


@dataclass
class ProviderInfo:
    """Decoded state of a single `Provider<T>` field on a Hilt component."""
    field_name: str                       # field on the *CImpl (e.g. 'fooProvider')
    provider_tag: int                     # tag of the wrapper / raw provider
    wrapper_class: str                    # FQCN of the outer provider object
    state: str                            # 'resolved' | 'unresolved' | 'raw'
    instance_tag: Optional[int] = None    # cached instance, when state == 'resolved'
    instance_class: Optional[str] = None  # FQCN of the cached instance
    switch_id: Optional[int] = None       # SwitchingProvider.id, when state == 'unresolved'
    raw_provider_class: Optional[str] = None  # for state == 'raw' (no DoubleCheck/SingleCheck wrapping)


def find_hilt_components(
    conn: AgentConnection,
    prefix: Optional[str] = None,
) -> dict[str, list[str]]:
    """
    Discover the FQCNs of all Hilt component-impl classes loaded in the target VM.

    Returns a dict keyed by scope name (e.g. 'SingletonC') mapping to a list of
    impl FQCNs. Multiple FQCNs per scope are rare but possible if the app has
    more than one Hilt application root.

    [prefix] is forwarded to `list_classes` to keep the scan bounded — pass the
    app's package prefix (e.g. `com.example`) to skip the framework's class table.
    Match is structural: any class ending in `$<Scope>Impl` whose name also
    contains `_HiltComponents_` is considered a component impl.
    """
    out: dict[str, list[str]] = {scope: [] for scope in HILT_SCOPES}
    for fqcn in conn.list_classes(prefix=prefix):
        if '_HiltComponents_' not in fqcn:
            continue
        # Inner class name: …$<Scope>Impl  — strip everything before the final $.
        tail = fqcn.rsplit('$', 1)[-1]
        if not tail.endswith('Impl'):
            continue
        scope = tail[:-len('Impl')]  # 'SingletonCImpl' → 'SingletonC'
        if scope in out:
            out[scope].append(fqcn)
    return out


def read_provider(conn: AgentConnection, field_name: str, ptag: int) -> ProviderInfo:
    """
    Decode a single `Provider<T>` field whose value lives at heap tag [ptag].

    Three terminal states:
      * 'resolved'   — wrapper is DoubleCheck/SingleCheck and `instance` is a
                       concrete object (not the UNINITIALIZED sentinel).
      * 'unresolved' — wrapper is DoubleCheck/SingleCheck still holding a
                       SwitchingProvider as its `provider`; `instance` is either
                       null or the sentinel.
      * 'raw'        — wrapper is something other than DoubleCheck/SingleCheck
                       (SwitchingProvider directly, DelegateFactory, MapFactory,
                       SetFactory, InstanceFactory, …). The binding either isn't
                       cached or uses a multi-binding factory.

    The function tolerates partial reads: if anything fails it returns a
    'raw'-state ProviderInfo with whatever class name was readable.
    """
    try:
        wrapper_class = conn.class_of(ptag)
    except Exception:
        return ProviderInfo(field_name=field_name, provider_tag=ptag,
                            wrapper_class='<unreadable>', state='raw')

    if wrapper_class in _DAGGER_RESOLVABLE_WRAPPERS:
        fields = {f.name: f for f in conn.fields(ptag)}
        inst_f = fields.get('instance')
        prov_f = fields.get('provider')

        if inst_f and inst_f.ref_tag:
            try:
                inst_class = conn.class_of(inst_f.ref_tag)
                # UNINITIALIZED sentinel masquerades as a non-null Object —
                # treat as "not yet resolved" rather than "resolved to Object".
                if inst_class != 'java.lang.Object':
                    return ProviderInfo(
                        field_name=field_name, provider_tag=ptag,
                        wrapper_class=wrapper_class, state='resolved',
                        instance_tag=inst_f.ref_tag, instance_class=inst_class,
                    )
            except Exception:
                pass

        if prov_f and prov_f.ref_tag:
            try:
                prov_class = conn.class_of(prov_f.ref_tag)
                switch_id: Optional[int] = None
                if prov_class.endswith('$SwitchingProvider'):
                    pf = {f.name: f for f in conn.fields(prov_f.ref_tag)}
                    id_field = pf.get('id')
                    if id_field is not None and id_field.value is not None:
                        try:
                            switch_id = int(id_field.value)
                        except (TypeError, ValueError):
                            switch_id = None
                return ProviderInfo(
                    field_name=field_name, provider_tag=ptag,
                    wrapper_class=wrapper_class, state='unresolved',
                    raw_provider_class=prov_class, switch_id=switch_id,
                )
            except Exception:
                pass

        # Wrapper exists but neither slot is readable.
        return ProviderInfo(field_name=field_name, provider_tag=ptag,
                            wrapper_class=wrapper_class, state='unresolved')

    # Raw / non-caching provider: SwitchingProvider, DelegateFactory, MapFactory, ...
    switch_id = None
    if wrapper_class.endswith('$SwitchingProvider'):
        try:
            pf = {f.name: f for f in conn.fields(ptag)}
            id_field = pf.get('id')
            if id_field is not None and id_field.value is not None:
                switch_id = int(id_field.value)
        except (Exception, TypeError, ValueError):
            switch_id = None
    return ProviderInfo(field_name=field_name, provider_tag=ptag,
                        wrapper_class=wrapper_class, state='raw',
                        raw_provider_class=wrapper_class, switch_id=switch_id)


def walk_hilt_component(
    conn: AgentConnection,
    component_tag: int,
) -> Tuple[List[Tuple[str, str, int]], List[ProviderInfo]]:
    """
    Walk one component-impl instance and return `(modules, bindings)`.

    `modules` is a list of `(field_name, module_fqcn, module_tag)` for every
    module instance held by the component. A field is treated as a module when
    its declared type is non-`Provider` and contains the substring 'Module'.

    `bindings` is a list of ProviderInfo, one per `dagger.internal.Provider`
    field on the component.

    ART shadow fields and the component's self-reference are skipped.
    """
    modules: List[Tuple[str, str, int]] = []
    bindings: List[ProviderInfo] = []

    for f in conn.fields(component_tag):
        if f.name.startswith('shadow$_'):
            continue
        # The component holds a self-pointer (e.g. `singletonCImpl`) — skip.
        if f.ref_tag == component_tag:
            continue

        if f.type == 'dagger.internal.Provider':
            if f.ref_tag:
                bindings.append(read_provider(conn, f.name, f.ref_tag))
            continue

        if 'Module' in f.type and f.ref_tag:
            modules.append((f.name, f.type, f.ref_tag))

    return modules, bindings


def find_scope_owner(
    conn: AgentConnection,
    component_tag: int,
    *,
    max_hops: int = 4,
    retainer_limit: int = 32,
) -> Optional[Tuple[int, str]]:
    """
    Climb the retainer graph from a Hilt component-impl to its real-world owner.

    Activity/Fragment scopes are held one hop away by an `ActivityComponentManager`
    / `FragmentComponentManager` which the Activity/Fragment itself stores. So
    the climb is typically: ScopeCImpl → ComponentManager → Activity/Fragment.

    Returns `(tag, fqcn)` of the first retainer whose class is neither another
    Hilt component-impl nor a dagger.internal.* / dagger.hilt.* infrastructure
    class. Returns `None` if no such owner is reachable within [max_hops].
    """
    frontier = [component_tag]
    seen: set[int] = {component_tag}
    for _ in range(max_hops):
        next_frontier: list[int] = []
        for tag in frontier:
            try:
                rows, _ = conn.retainers(tag, retainer_limit)
            except Exception:
                continue
            for r in rows:
                if r.is_root or not r.referrer_tag or r.referrer_tag in seen:
                    continue
                seen.add(r.referrer_tag)
                try:
                    cls = conn.class_of(r.referrer_tag)
                except Exception:
                    continue
                # Skip transit nodes — generated impls, dagger/hilt infrastructure,
                # and the stdlib collection internals Hilt uses to index live
                # components (e.g. LinkedHashMap$Entry inside an
                # ActivityRetainedComponentManager map of components).
                if '_HiltComponents_' in cls:
                    next_frontier.append(r.referrer_tag); continue
                if cls.startswith('dagger.internal.') or cls.startswith('dagger.hilt.'):
                    next_frontier.append(r.referrer_tag); continue
                if cls.startswith('java.util.') or cls.startswith('java.lang.ref.'):
                    next_frontier.append(r.referrer_tag); continue
                if cls.startswith('androidx.lifecycle.ViewModel'):
                    # ActivityRetainedComponentViewModel and friends — keep climbing.
                    next_frontier.append(r.referrer_tag); continue
                # First "real" class wins.
                return (r.referrer_tag, cls)
        frontier = next_frontier
        if not frontier:
            break
    return None
