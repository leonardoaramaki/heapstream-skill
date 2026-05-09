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
from pathlib import Path
from typing import Iterator, Optional, Tuple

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
