# Recipe — Activity leak hunt

Most universal Android memory bug: an `Activity` runs `onDestroy()` but
something is still holding a reference, so it never gets GC'd. This recipe
walks from *"I think `MainActivity` is leaking"* all the way to *"the static
field `FooManager.INSTANCE.lastActivity` is the smoking gun"*.

## Symptoms

- `Activity` instance count > 1 after rotation, or > 0 after `finish()`.
- OOM after navigating between screens N times.
- LeakCanary report you want to confirm or triage live, before dumping hprof.
- Snapshot diff named an Activity / Activity-related class as growing.

> **You don't need a snapshot to start.** If you suspect a specific Activity,
> jump straight to step 1 below. Snapshot diff is only useful when you don't
> yet know *which* class is leaking — see `snapshot-diff.md` for that case.

## Workflow at a glance

```
instances → fields (mDestroyed?) → retainers → climb to STATIC_FIELD
   1            2                      3              4
```

Each step takes one round-trip. The whole hunt is usually < 30 seconds once
you've named the suspect Activity.

## 1. Find Activity instances on heap

```bash
HS=~/.claude/skills/heapstream/heapstream.py
PKG=com.example.app
ACTIVITY=com.example.app.MainActivity

python3 $HS instances $PKG $ACTIVITY
```

Expected: 1 per active task. Anything higher (or > 0 when this Activity
isn't on screen) is suspicious. Note the tags — you'll use them next.

> **Tip — force a GC first.** JVMTI doesn't trigger GC. Background and
> foreground the app once before snapshotting; transient unreached
> Activities will be collected, leaving only true leaks.

## 2. Confirm "destroyed but retained"

For each tag from step 1:

```bash
python3 $HS fields $PKG <tag> | grep -E '(mDestroyed|mFinished|mResumed)'
```

Look for **`mDestroyed = true`** (or `mFinished = true`). That's the
diagnostic: `onDestroy()` ran, but the instance is still on the heap → leak.

If `mDestroyed = false`, the Activity is alive on purpose (foreground or
backstack). Skip it.

## 3. Find immediate retainers

For a leaked tag:

```bash
python3 $HS retainers $PKG <leaked_tag>
```

Output is one row per inbound edge:

```
  FIELD                 tag=8421        com.example.FooManager
  STATIC_FIELD          tag=8312        com.example.AppSingleton$Holder
  ROOT_JNI_GLOBAL       —               (GC root)
```

Read each row as: *"the **FooManager** at `tag=8421` has an instance
**FIELD** pointing at this leaked Activity."*

> **Tip — `retainers` walks the entire heap.** It's O(heap) per call
> (typically a few seconds on a real app). Don't loop it over many tags.

## 4. Identify the leaker

Pick a non-root retainer (`STATIC_FIELD` first if there is one — that's
usually the chain's anchor) and read its fields:

```bash
python3 $HS fields $PKG 8421
```

Look for any field whose value is `tag=<leaked_tag>` — that's the smoking
gun. Some patterns to recognize:

| What you see | Likely cause |
|---|---|
| `Handler` / `Runnable` field | Forgot `removeCallbacks` in `onDestroy()` |
| `Job` / `CoroutineScope` field | Coroutine outlived the Activity (forgot `cancel()`) |
| `Listener` / `Callback` / `Observer` field | Registered but never unregistered |
| `Context` field on a `*Manager`/singleton | Singleton holding `Activity` as `Context` (use `applicationContext`) |
| Field on an inner class (`this$0`) | Anonymous class capturing the outer Activity |
| `BroadcastReceiver` / `ContentObserver` | Forgot to `unregister` |

## 5. Walk back to the GC root

If the immediate retainer is itself unexpected (e.g. a random `ArrayList`),
recurse:

```bash
python3 $HS retainers $PKG 8421     # who holds FooManager?
```

Repeat until you see `STATIC_FIELD` or `ROOT_*` — that's the chain's anchor.
Most Activity leaks bottom out at:

- A `STATIC_FIELD` on a `*Manager` / `Application` / DI container, or
- A `ROOT_THREAD` (a long-lived thread holding state), or
- A `ROOT_JNI_GLOBAL` (native peer, common for `View` / `Bitmap`).

## Reading the `kind` column

| Kind | Meaning |
|---|---|
| `FIELD` | Instance field on the referrer points at the target |
| `STATIC_FIELD` | Static field on a class — usually the chain's anchor |
| `ARRAY_ELEMENT` | Stored in an array (often `ArrayList.elementData`) |
| `ROOT_JNI_GLOBAL` | Native code holds a global ref (common for `View`/`Bitmap`) |
| `ROOT_STACK_LOCAL` | A live thread stack frame holds it — inspect the thread |
| `ROOT_THREAD` | The object IS a `Thread`, or its `runnable` field |
| `ROOT_MONITOR` | Held inside a `synchronized` block |
| `ROOT_OTHER` | Catch-all (usually framework-internal) |

## End-to-end example

```bash
$ python3 $HS instances $PKG com.example.app.MainActivity
         Tag        Size
─────────────  ──────────
         101       432 B
         207       432 B
2 of 2 instances, 864 B total

$ python3 $HS fields $PKG 207 | grep mDestroyed
  mDestroyed       boolean    true        # leaked

$ python3 $HS retainers $PKG 207
  FIELD            tag=8421       com.example.FooManager
1 retainer

$ python3 $HS retainers $PKG 8421
  STATIC_FIELD     tag=8312       com.example.AppSingleton$Companion
1 retainer

$ python3 $HS fields $PKG 8421 | grep tag=207
  lastActivity     com.example.app.MainActivity   tag=207
```

Diagnosis: `AppSingleton.Companion.fooManager.lastActivity` is the leak.
Fix: don't store `Activity` references in singletons, or clear in `onDestroy()`.

## Caveats

- **Tags are not stable across attaches.** If you detach mid-investigation,
  you'll need to re-find the leaked Activity by FQCN.
- **`mDestroyed` field name varies.** Most Activities use `mDestroyed`, but
  some Compose-only screens or framework versions differ. Other useful
  signals: `mFinished`, `mState`, `mStartedActivity`.
- **A non-zero count isn't always a leak.** A single foreground Activity is
  expected. Look at `mDestroyed`, not just count.
- **Some retainers are framework noise.** Activities are referenced by
  `ActivityThread`, `Looper`, `Choreographer`, etc. while they're alive —
  those go away on legitimate destruction. If you see them on a destroyed
  Activity, the leak is upstream of them.

## When to stop

You're done when:

1. You can name a specific class + field path that holds the leaked Activity.
2. You can explain *why* that field exists (lifecycle mismatch, missing
   unregister, captured `this`, etc.).
3. You can write a unit/UI test that fails before the fix and passes after.

If `retainers` shows only `ROOT_*` rows on what you thought was a leaked
Activity, the Activity is actually GC-able — you just hadn't triggered a
GC yet. Force one and re-check.
