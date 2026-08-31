# Connecting to a running app

The heapstream agent attaches to a single process. Every CLI command takes the
target package as its first argument and handles the attach lifecycle itself.

## Finding the package

```bash
adb shell ps -A | grep example        # full package name in the last column
PKG=com.example.app
```

Substring-matching `ps -A` returns every process; the main app process is
usually the first row. Not safe for apps with `:` sub-processes you actually
want to attach to — be explicit there.

## Multi-process apps

Apps with services or pre-load processes show up as separate rows in `ps -A`,
each with `pkg:processName` as the last column. To attach to a non-main
process, pass the full string:

```bash
heapstream fields com.example.app:background <tag>
```

## Lifetime

Each CLI invocation registers an adb forward, attaches (or reuses) the agent,
runs its query, then closes the socket and removes the forward.

Re-attaching is idempotent: if the agent is already loaded in the target
process, the push/load step is skipped and the socket just reconnects. This
makes it safe to run commands back-to-back — the agent stays loaded for the
process lifetime.

## Failure modes

| Symptom | Cause | Fix |
|---------|-------|-----|
| `process X not running` | The app was killed (or never started) between two commands | Relaunch the app, retry. |
| `cannot connect to agent on port …` | adb forward exists but agent process gone | Kill any stale forward (`adb forward --remove tcp:19876`), retry. |
| `attach-agent failed` | App is non-debuggable on a non-rooted device | Use a debug build, or run on a rooted/emulator image. |
| `agent did not respond to PING` | Agent crashed mid-load | Check `adb logcat -s heapstream` for the agent's logs. |
