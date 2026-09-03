# Third-party patches

Applied by `jvmti/build.sh` (idempotently) to the git submodules before the
CMake stage. Keep each patch small and upstreamable.

| Patch | Why |
|---|---|
| `lsplant-unhook-jni-id.patch` | `lsplant::UnHook` erased the backup→target mapping before calling `FromReflectedMethod(backup)`. On Java-debuggable processes ART uses indirect jmethodIDs, so `EncodeGenericId` then indexes the backup inside the wrong class and segfaults. heapstream only ever runs in debuggable processes, so every `PROBE_CLEAR` hit this. The patch resolves the id first. |
