// C ABI over LSPlant. Kept deliberately tiny: all probe logic lives in Rust
// (jvmti/src/probe.rs); this file only adapts LSPlant's std::function-based
// InitInfo and wires Dobby in as the inline hooker.
#include "lsplant_shim.h"

#include <android/log.h>
#include <dobby.h>
#include <sys/mman.h>
#include <sys/system_properties.h>

#include <cstdio>
#include <cstring>
#include <mutex>
#include <shared_mutex>
#include <string_view>
#include <unordered_map>

#include <lsplant.hpp>

namespace {

char g_last_error[256] = "";
std::once_flag g_init_once;
bool g_init_result = false;

void set_error(const char *what) {
    std::snprintf(g_last_error, sizeof(g_last_error), "%s", what);
}

constexpr uintptr_t kPage = 4096;

inline uintptr_t align_down(uintptr_t x) { return x & ~(kPage - 1); }

// Dobby needs the target page writable+executable while it patches.
bool make_rwx(void *p) {
    auto start = align_down(reinterpret_cast<uintptr_t>(p));
    auto end = align_down(reinterpret_cast<uintptr_t>(p) + 64) + kPage;
    return ::mprotect(reinterpret_cast<void *>(start), end - start,
                      PROT_READ | PROT_WRITE | PROT_EXEC) == 0;
}

void *inline_hooker(void *target, void *hooker) {
    make_rwx(target);
    dobby_dummy_func_t origin = nullptr;
    if (DobbyHook(target, reinterpret_cast<dobby_dummy_func_t>(hooker), &origin) == 0) {
        return reinterpret_cast<void *>(origin);
    }
    return nullptr;
}

bool inline_unhooker(void *func) { return DobbyDestroy(func) == 0; }

// With a JVMTI agent attached, ART hands out "swapable pointer" jmethodIDs:
// every EncodeGenericId still computes the method's index inside its
// declaring class so it can later switch to indices for class redefinition.
// LSPlant's backup methods live in a generated class while carrying the
// target's declaring class, so that arithmetic produces a bogus index and
// segfaults (seen on UnHook and reachable from GetStackTrace through a
// hooked frame). We never redefine classes, so ask ART for plain pointer ids:
// Runtime::SetJniIdType(kPointer) is allowed exactly from the swapable state.
// Skipped when the runtime was started with -Xopaque-jni-ids (indices).
void use_pointer_jni_ids(hs_symbol_resolver_t exact, void *ctx) {
    char prop[PROP_VALUE_MAX] = {0};
    __system_property_get("dalvik.vm.opaque-jni-ids", prop);
    if (std::strcmp(prop, "true") == 0) {
        __android_log_print(ANDROID_LOG_WARN, "heapstream",
                            "probe: dalvik.vm.opaque-jni-ids=true; leaving JNI id type alone");
        return;
    }
    constexpr std::string_view kInstance = "_ZN3art7Runtime9instance_E";
    constexpr std::string_view kSetJniIdType = "_ZN3art7Runtime12SetJniIdTypeENS_9JniIdTypeE";
    auto **instance = static_cast<void **>(exact(kInstance.data(), kInstance.size(), ctx));
    auto *set = reinterpret_cast<void (*)(void *, int)>(
        exact(kSetJniIdType.data(), kSetJniIdType.size(), ctx));
    if (!instance || !*instance || !set) {
        __android_log_print(ANDROID_LOG_WARN, "heapstream",
                            "probe: Runtime::SetJniIdType not resolvable; PROBE_CLEAR may crash");
        return;
    }
    constexpr int kPointer = 0;  // art::JniIdType::kPointer
    set(*instance, kPointer);
    __android_log_print(ANDROID_LOG_INFO, "heapstream", "probe: JNI ids switched to pointers");
}

// --- EncodeGenericId remapping -----------------------------------------------

std::shared_mutex g_backups_mutex;
std::unordered_map<void *, void *> g_backups;  // backup ArtMethod* -> target ArtMethod*
using EncodeGenericIdFn = uintptr_t (*)(void *thiz, void *handle);
EncodeGenericIdFn g_encode_orig = nullptr;
bool g_jni_id_hook_installed = false;

// art::ReflectiveHandle<ArtMethod> is a single pointer to a
// ReflectiveReference<ArtMethod>, itself a single ArtMethod* slot. Both LSPlant
// and this shim rely on that layout (stable since Android 11).
uintptr_t encode_generic_id_hook(void *thiz, void *handle) {
    auto **slot = static_cast<void **>(handle);
    if (slot && *slot) {
        std::shared_lock lock(g_backups_mutex);
        if (!g_backups.empty()) {
            if (auto it = g_backups.find(*slot); it != g_backups.end()) {
                *slot = it->second;
            }
        }
    }
    return g_encode_orig(thiz, handle);
}

}  // namespace

extern "C" {

int hs_jni_id_hook_install(hs_symbol_resolver_t exact, void *ctx) {
    if (g_jni_id_hook_installed) return 1;
    constexpr std::string_view kSym =
        "_ZN3art3jni12JniIdManager15EncodeGenericIdINS_9ArtMethodEEEmNS_16ReflectiveHandleIT_EE";
    constexpr std::string_view kSym32 =
        "_ZN3art3jni12JniIdManager15EncodeGenericIdINS_9ArtMethodEEEjNS_16ReflectiveHandleIT_EE";
    void *target = exact(kSym.data(), kSym.size(), ctx);
    if (!target) target = exact(kSym32.data(), kSym32.size(), ctx);
    if (!target) {
        set_error("EncodeGenericId<ArtMethod> not found in libart");
        return 0;
    }
    make_rwx(target);
    dobby_dummy_func_t origin = nullptr;
    int rc = DobbyHook(target, reinterpret_cast<dobby_dummy_func_t>(&encode_generic_id_hook), &origin);
    if (rc != 0 || !origin) {
        std::snprintf(g_last_error, sizeof(g_last_error),
                      "DobbyHook(EncodeGenericId) failed rc=%d origin=%p", rc,
                      reinterpret_cast<void *>(origin));
        return 0;
    }
    g_encode_orig = reinterpret_cast<EncodeGenericIdFn>(origin);
    g_jni_id_hook_installed = true;
    return 1;
}

int hs_jni_id_hook_installed(void) { return g_jni_id_hook_installed ? 1 : 0; }

void hs_backup_register(void *backup_art_method, void *target_art_method) {
    if (!backup_art_method || !target_art_method) return;
    std::unique_lock lock(g_backups_mutex);
    g_backups[backup_art_method] = target_art_method;
}

void hs_backup_unregister(void *backup_art_method) {
    std::unique_lock lock(g_backups_mutex);
    g_backups.erase(backup_art_method);
}

int hs_lsplant_init(JNIEnv *env, hs_symbol_resolver_t exact,
                    hs_symbol_resolver_t prefix, void *ctx) {
    std::call_once(g_init_once, [&] {
        lsplant::InitInfo info{
            .inline_hooker = inline_hooker,
            .inline_unhooker = inline_unhooker,
            .art_symbol_resolver =
                [exact, ctx](std::string_view name) -> void * {
                    return exact(name.data(), name.size(), ctx);
                },
            .art_symbol_prefix_resolver =
                [prefix, ctx](std::string_view name) -> void * {
                    return prefix(name.data(), name.size(), ctx);
                },
            .generated_class_name = "HsProbe_",
            .generated_source_name = "HS",
            .generated_field_name = "hs",
            .generated_method_name = "{target}",
        };
        g_init_result = lsplant::Init(env, info);
        if (!g_init_result) {
            set_error("lsplant::Init failed (unsupported ART build or symbol resolution failure)");
            return;
        }
        // NOTE: with a JVMTI agent attached ART already uses index-based
        // jmethodIDs (JniIdType::kIndices) and refuses to change type, so we
        // rely on LSPlant's EncodeGenericId hook to remap backup methods.
        (void)use_pointer_jni_ids;
    });
    return g_init_result ? 1 : 0;
}

jobject hs_lsplant_hook(JNIEnv *env, jobject target, jobject hooker, jobject callback) {
    if (!g_init_result) {
        set_error("lsplant not initialised");
        return nullptr;
    }
    jobject backup = lsplant::Hook(env, target, hooker, callback);
    if (backup == nullptr) {
        set_error("lsplant::Hook returned null");
    }
    return backup;
}

int hs_lsplant_unhook(JNIEnv *env, jobject target) {
    return g_init_result && lsplant::UnHook(env, target) ? 1 : 0;
}

int hs_lsplant_is_hooked(JNIEnv *env, jobject method) {
    return g_init_result && lsplant::IsHooked(env, method) ? 1 : 0;
}

int hs_lsplant_deoptimize(JNIEnv *env, jobject method) {
    return g_init_result && lsplant::Deoptimize(env, method) ? 1 : 0;
}

int hs_lsplant_make_dex_trusted(JNIEnv *env, jobject cookie) {
    return g_init_result && lsplant::MakeDexFileTrusted(env, cookie) ? 1 : 0;
}

const char *hs_lsplant_last_error(void) { return g_last_error; }

}  // extern "C"
