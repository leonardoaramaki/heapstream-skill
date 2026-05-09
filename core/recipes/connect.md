# Connecting to a running app

The heapstream agent attaches to a single process. There are three ways to tell
it which one.

## 1. Explicit package (most reliable)

```python
from core.lib import connect
conn, package = connect(package='com.example.app')
```

Use this when you already know the exact package name.

## 2. Pattern match (convenience)

```python
conn, package = connect(package_pattern='com.example')
```

Calls `detect_package('com.example')` under the hood — substring match against
`adb shell ps -A`. Returns the **first** matching process. Good enough for
single-process apps; not safe for apps with `:` sub-processes you actually want
to attach to.

## 3. Environment variable (zero-arg call sites)

```bash
export HEAPSTREAM_PACKAGE_PATTERN=com.example
```

```python
conn, package = connect()  # uses HEAPSTREAM_PACKAGE_PATTERN
```

This is the pattern most extension scripts use: ship a thin `connect()` wrapper
in the project's helper module that pins the pattern, so individual scripts
stay parameter-free.

## Multi-process apps

Apps with services or pre-load processes show up as separate rows in `ps -A`,
each with `pkg:processName` as the last column. To attach to a non-main process,
pass the full string:

```python
conn, package = connect(package='com.example.app:background')
```

`detect_package` returns the first match, which in `ps` order is usually the
main app process — but if your pattern matches multiple, prefer being explicit.

## Lifetime

`connect()` registers an adb forward and attaches the agent. Always release
both:

```python
conn, package = connect(...)
try:
    # … queries …
finally:
    conn.close()
    conn.cleanup_forward()
```

Re-attaching is idempotent: if the agent is already loaded in the target
process, `attach()` skips the push/load step and just reconnects the socket.
This makes it safe to run extension scripts back-to-back without explicit
detach in between.

## Failure modes

| Symptom | Cause | Fix |
|---------|-------|-----|
| `Process X not running` | The app was killed (or never started) between two scripts | Relaunch the app, retry. |
| `Cannot connect to agent on port …` | adb forward exists but agent process gone | Kill any stale forward (`adb forward --remove tcp:19876`), retry. |
| `attach-agent failed` | App is non-debuggable on a non-rooted device | Use a debug build, or run on a rooted/emulator image. |
| `Heap agent did not respond to PING` | Agent crashed mid-load | Check `adb logcat -s heapstream` for the C agent's logs. |
