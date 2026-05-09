# heapstream-skill

A Claude Code skill that gives the assistant fast, targeted access to the live
heap of a running Android app via a JVMTI agent. Ask it questions like *"how
many `MyService` objects are alive?"* or *"what's the current value of the
`session.userId` `StateFlow`?"* and it walks the live heap to answer.

Project-agnostic: works with any debuggable Android app on API 26+. Layer your
own per-project helpers on top via the extension pattern below.

## Install

### Via the skills CLI (recommended)

```bash
npx skills add github:leonardoaramaki/heapstream-skill
```

This drops the skill at `.claude/skills/heapstream/` in your project.

### Manual

```bash
git clone https://github.com/leonardoaramaki/heapstream-skill.git \
  ~/.claude/skills/heapstream
```

## One-time build

The native JVMTI agent (`libheapstream.so`) is built lazily on first use, but
you can also build it explicitly:

```bash
python3 ~/.claude/skills/heapstream/heapstream.py build
```

Requires:
- Android NDK (set `ANDROID_NDK_HOME` or have `ndk-build` on `PATH`).
- CMake 3.10+.

The build produces `jvmti/build/<abi>/libheapstream.so` for `arm64-v8a` and
`x86_64` by default.

## Prerequisites at query time

- `adb` in `PATH` with a connected device or emulator.
- The target app is **debuggable** (debug build) or the device is rooted —
  JVMTI attach requires one of the two.
- Android **8.0+ (API 26)** on the device.

## Usage

Ask Claude Code anything heap-shaped. The skill auto-loads on phrases like:
- *"check the heap for …"*
- *"how many `Foo` instances are alive?"*
- *"what's the current value of the `Bar` flow?"*
- *"find instances of …"*
- *"inspect object …"*

Or invoke explicitly: `/heapstream how many MyService objects are alive?`

### CLI (no AI loop)

```bash
HS=~/.claude/skills/heapstream/heapstream.py
PKG=$(adb shell ps -A | grep com.example.app | awk '{print $NF}' | head -1)

python3 $HS classes   $PKG --prefix com.example
python3 $HS instances $PKG com.example.MyClass --limit 100
python3 $HS fields    $PKG <tag>
python3 $HS string    $PKG <tag>
python3 $HS methods   $PKG <tag>
python3 $HS invoke    $PKG <tag> toString

# "What grew during this flow?" — snapshot diff
python3 $HS snapshot save $PKG before --prefix com.example
# …run the suspected flow a few times…
python3 $HS snapshot save $PKG after  --prefix com.example
python3 $HS snapshot diff $PKG before after
```

### Python API

```python
import sys
sys.path.insert(0, '/path/to/heapstream-skill')
from core.lib import connect, traverse_linked_hash_map

conn, package = connect(package_pattern='com.example')
try:
    classes = conn.list_classes(prefix='com.example')
    instances, total, total_bytes = conn.instances('com.example.Foo', limit=100)
    for inst in instances:
        fields = conn.fields(inst.tag)
        # …
finally:
    conn.close()
    conn.cleanup_forward()
```

See `core/recipes/00-overview.md` for the full helper reference.

## Project extensions

The generic skill knows nothing about your app's class names. For repeat
investigations, layer a thin extension on top:

```
my-android-app/
└── .claude/skills/myapp-heap/
    ├── SKILL.md          # auto-triggers on "what's the active session?"
    ├── _lib.py           # imports core.lib + adds get_active_session(), …
    ├── scripts/          # one .py per common query
    │   ├── current_user.py
    │   └── …
    └── recipes/          # markdown notes on your app's class layouts
        └── session.md
```

`_lib.py` boilerplate:

```python
import sys
from pathlib import Path

# Point at the installed heapstream-skill (adjust the path if installed elsewhere).
HEAPSTREAM = Path.home() / '.claude' / 'skills' / 'heapstream'
sys.path.insert(0, str(HEAPSTREAM))

from core.lib import connect as _core_connect
from core.lib import (                # re-export so scripts can `from _lib import …`
    list_elements, read_string_list, read_string_wrapper_list,
    read_stateflow_string, read_stateflow_map_tag,
    traverse_linked_hash_map, read_json_element,
)
from heapstream import AgentConnection

PACKAGE_PATTERN = 'com.example.myapp'

def connect():
    """Auto-detect the running app and attach the agent."""
    return _core_connect(package_pattern=PACKAGE_PATTERN)

def get_active_session(conn: AgentConnection) -> dict:
    """Project-specific drill into MyApp.SessionManager.current."""
    insts, _, _ = conn.instances('com.example.myapp.session.SessionManager', limit=1)
    if not insts:
        return {}
    fields = {f.name: f for f in conn.fields(insts[0].tag)}
    # … your drill logic here, leaning on read_stateflow_string / …
    return {}
```

Each extension script:

```python
#!/usr/bin/env python3
"""Show the current logged-in user."""
import sys
from pathlib import Path
sys.path.insert(0, str(Path(__file__).parent))
from _lib import connect, get_active_session

def main():
    conn, _ = connect()
    try:
        print(get_active_session(conn))
    finally:
        conn.close(); conn.cleanup_forward()

if __name__ == '__main__':
    main()
```

When a user asks Claude Code a project-specific heap question, it'll prefer
running your extension scripts over inline Python.

## What this is built on

- **JVMTI** (`heapstream_agent.c`) — attaches to the app process via
  `am attach-agent`, exposes a tiny socket protocol (`PING / LIST_CLASSES /
  INSTANCES / FIELDS / STRING / METHODS / INVOKE / QUIT`).
- **`heapstream.py`** — Python driver that pushes/loads the agent, sets up
  the adb forward, and wraps the protocol as `AgentConnection`.
- **`core/lib.py`** — Kotlin/JVM pattern helpers built on top of
  `AgentConnection` (StateFlow drill, LinkedHashMap traversal, value-class
  wrapper drilling, `JsonElement` reads).
- **`core/recipes/`** — markdown guides documenting these patterns matched to
  source-level Kotlin idioms.

## Limitations

- **No-arg methods only** for `invoke`. Methods with parameters can't be called
  via JVMTI without bytecode generation.
- **`Object[]` arrays** don't expose elements via `fields` — you must iterate
  via `iterator()` (the `list_elements` helper handles this).
- **`HashMap`** has no insertion-order chain; only `LinkedHashMap` (and Kotlin's
  default `mapOf` / `mutableMapOf`) can be traversed cheaply.
- **`SharedFlow`** (without the `State` prefix) doesn't expose a current value
  — refactor producers to `StateFlow` for cheap heap visibility.

See `core/recipes/` for full pattern coverage.

## License

MIT — see [`LICENSE`](LICENSE).
