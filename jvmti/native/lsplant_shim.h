// C ABI over LSPlant for the Rust agent. See lsplant_shim.cpp.
#pragma once
#include <jni.h>
#include <stddef.h>

#ifdef __cplusplus
extern "C" {
#endif

// Resolves a libart.so symbol (exact name, or first symbol with the given
// prefix) to its absolute address in this process. Implemented in Rust.
typedef void *(*hs_symbol_resolver_t)(const char *name, size_t len, void *ctx);

// Initialise LSPlant with Dobby as the inline hooker. Returns 1 on success.
// Safe to call repeatedly; later calls return the first result.
int hs_lsplant_init(JNIEnv *env, hs_symbol_resolver_t exact,
                    hs_symbol_resolver_t prefix, void *ctx);

// Hook `target` (a java.lang.reflect.Method/Constructor) so that
// `callback` (a `public Object callback(Object[] args)` on `hooker`) runs
// instead. Returns the backup Method to invoke the original, or NULL.
jobject hs_lsplant_hook(JNIEnv *env, jobject target, jobject hooker, jobject callback);
int hs_lsplant_unhook(JNIEnv *env, jobject target);
int hs_lsplant_is_hooked(JNIEnv *env, jobject method);
int hs_lsplant_deoptimize(JNIEnv *env, jobject method);
int hs_lsplant_make_dex_trusted(JNIEnv *env, jobject cookie);

// heapstream's own hook on art::jni::JniIdManager::EncodeGenericId<ArtMethod>.
// With JVMTI attached ART uses index-based jmethodIDs and computes a method's
// index inside its declaring class; LSPlant's backup methods live in a
// generated class but carry the target's declaring class, so encoding one
// segfaults. The hook remaps registered backups to their targets first.
// Returns 1 if installed (or already installed), 0 with hs_lsplant_last_error
// set otherwise.
int hs_jni_id_hook_install(hs_symbol_resolver_t exact, void *ctx);
int hs_jni_id_hook_installed(void);
// Register/unregister a backup ArtMethod* -> target ArtMethod* mapping.
void hs_backup_register(void *backup_art_method, void *target_art_method);
void hs_backup_unregister(void *backup_art_method);

// Last failure description (static buffer, never NULL).
const char *hs_lsplant_last_error(void);

#ifdef __cplusplus
}
#endif
