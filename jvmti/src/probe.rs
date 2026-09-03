//! Performance probes: LSPlant-backed method hooks that time every call.
//!
//! Protocol (all lines; multi-line replies end with END):
//!   PROBE_ADD <fqcn> <method> [sig=<jni-sig>] [slow_us=<n>] [fp=0|1]
//!             [argsfp=0|1] [stack=<depth>] [alloc=0|1] [sample=<n>]
//!             [argfmt=<index>:<str|class|tag>]... [label=<text>]
//!       -> OK id=<n> hooked=<k> static=<0|1> sig=<jni-sig>
//!   PROBE_STREAM         -> OK streaming probes=<n> overhead_us=<o>
//!                           then one event per line (see `format_event`),
//!                           MEM lines ~1/s, until PROBE_STOP; then
//!                           END <sent> dropped=<n> errors=<n>
//!   PROBE_STOP           (only meaningful mid-stream)
//!   PROBE_LIST           -> "<id> <fqcn> <method> <hooked> <hits>" rows, END
//!   PROBE_CLEAR          -> OK cleared=<n> failed=<m>
//!   PROBE_DEOPT <fqcn> <method> -> OK deoptimized=<k>
//!
//! Event line (tab-separated):
//!   P <id> <thread> <main> <wall_us> <cpu_us> <excl_us> <bytes> <fp> <flags>
//!     t=<us since PROBE_STREAM started> [argsfp=<h,h,..>] [args=<i>=<text>;..]
//!     [stack=<frame;frame;..>]
//!   flags bitset: 1=suspended 2=exception 4=slow 8=rendered
//!
//! Design notes
//! - Nothing here runs until the first PROBE_ADD (lazy LSPlant init).
//! - The callback (`dispatch`) runs on the *hooked* thread. It never blocks
//!   on the socket, never panics (wrapped), and only does extra JNI work
//!   (fingerprints, rendering, stacks) when the probe asked for it.
//! - One HsBridge hooker object per hooked method (LSPlant requires it);
//!   overloads of one PROBE_ADD share a group id, which is what events carry.
//! - Global refs for hooker/backup/target are intentionally leaked on clear:
//!   an in-flight call may still hold them. It's a few objects per probe.

use crate::alloc;
use crate::commands::{ensure_tag, find_class, sig_to_readable};
use crate::elf_sym::art_symbols;
use crate::jvmti::*;
use crate::{get_jni_env, loge, logi, send_line};
use jni_sys::{
    jboolean, jclass, jint, jlong, jmethodID, jobject, jobjectArray, jsize, jstring, JNIEnv,
    JNINativeMethod, JNI_FALSE, JNI_TRUE,
};
use std::cell::{Cell, OnceCell, RefCell};
use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::{CStr, CString};
use std::os::raw::{c_char, c_int, c_void};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, RwLock};

macro_rules! jni {
    ($env:expr, $f:ident) => {
        ((**$env).$f.unwrap())
    };
}

// ------------------------------------------------------------------
// FFI to the C++ shim (native/lsplant_shim.cpp)
// ------------------------------------------------------------------

type SymResolver = unsafe extern "C" fn(*const c_char, usize, *mut c_void) -> *mut c_void;

extern "C" {
    fn hs_lsplant_init(
        env: *mut JNIEnv,
        exact: SymResolver,
        prefix: SymResolver,
        ctx: *mut c_void,
    ) -> c_int;
    fn hs_lsplant_hook(
        env: *mut JNIEnv,
        target: jobject,
        hooker: jobject,
        callback: jobject,
    ) -> jobject;
    fn hs_lsplant_unhook(env: *mut JNIEnv, target: jobject) -> c_int;
    fn hs_lsplant_deoptimize(env: *mut JNIEnv, method: jobject) -> c_int;
    fn hs_lsplant_last_error() -> *const c_char;
    fn hs_jni_id_hook_install(exact: SymResolver, ctx: *mut c_void) -> c_int;
    fn hs_backup_register(backup_art_method: *mut c_void, target_art_method: *mut c_void);
    fn hs_backup_unregister(backup_art_method: *mut c_void);
}

unsafe fn last_shim_error() -> String {
    let p = hs_lsplant_last_error();
    if p.is_null() {
        return String::new();
    }
    CStr::from_ptr(p).to_string_lossy().into_owned()
}

unsafe extern "C" fn resolve_exact(name: *const c_char, len: usize, _ctx: *mut c_void) -> *mut c_void {
    let bytes = std::slice::from_raw_parts(name as *const u8, len);
    let Ok(s) = std::str::from_utf8(bytes) else { return std::ptr::null_mut() };
    art_symbols()
        .ok()
        .and_then(|t| t.resolve(s))
        .map_or(std::ptr::null_mut(), |a| a as *mut c_void)
}

unsafe extern "C" fn resolve_prefix(name: *const c_char, len: usize, _ctx: *mut c_void) -> *mut c_void {
    let bytes = std::slice::from_raw_parts(name as *const u8, len);
    let Ok(s) = std::str::from_utf8(bytes) else { return std::ptr::null_mut() };
    art_symbols()
        .ok()
        .and_then(|t| t.resolve_prefix(s))
        .map_or(std::ptr::null_mut(), |a| a as *mut c_void)
}

static BRIDGE_DEX: &[u8] = include_bytes!("../native/bridge.dex");
const BRIDGE_CLASS: &str = "dev.heapstream.HsBridge";
const MAX_PROBES: usize = 256;
const RING_CAP: usize = 16384;
const MAX_STACK_DEPTH: u64 = 32;
const MAX_RENDER_CHARS: usize = 200;
/// Distinct fingerprints per group for which one rendered example is emitted.
const MAX_RENDERED_FPS: usize = 64;

// ------------------------------------------------------------------
// Runtime (created on first PROBE_ADD)
// ------------------------------------------------------------------

struct Runtime {
    bridge_class: jclass,     // global
    bridge_ctor: jmethodID,   // HsBridge(long)
    callback_method: jobject, // global: reflected Method HsBridge.callback
    noop_mid: jmethodID,      // static noop(Object[])
    method_invoke: jmethodID, // Method.invoke(Object, Object[])
    ite_class: jclass,        // global: InvocationTargetException
    get_cause: jmethodID,     // Throwable.getCause()
    object_class: jclass,     // global
    hash_code: jmethodID,
    to_string: jmethodID,
    suspended: jobject, // global or null: COROUTINE_SUSPENDED
    /// java.lang.reflect.Executable.artMethod (long): the ArtMethod* behind
    /// a reflected Method, needed to register backup->target remaps.
    art_method_fid: jni_sys::jfieldID,
    /// Whether our EncodeGenericId remapping hook is installed. Without it,
    /// unhooking would crash the app (see lsplant_shim.h), so hooks are left
    /// in place and merely disabled.
    can_unhook: bool,
    overhead_ns: u64,
}
unsafe impl Send for Runtime {}
unsafe impl Sync for Runtime {}

static RUNTIME: RwLock<Option<Arc<Runtime>>> = RwLock::new(None);

fn runtime() -> Option<Arc<Runtime>> {
    RUNTIME.read().ok().and_then(|g| g.clone())
}

// ------------------------------------------------------------------
// Probe model
// ------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum ArgFmt {
    Str,
    Class,
    Tag,
}

struct Group {
    id: u64,
    class: String,
    method: String,
    label: String,
    slow_us: u64,
    fp: bool,
    argsfp: bool,
    stack_depth: u64,
    alloc: bool,
    sample: u64,
    argfmt: Vec<(usize, ArgFmt)>,
    hits: AtomicU64,
    seen: AtomicU64,
    /// Fingerprints that already got a rendered example (bounded).
    rendered_fps: Mutex<HashSet<u64>>,
    calibration: bool,
}

struct Hook {
    group: Arc<Group>,
    target: jobject, // global: reflected Method/Constructor
    backup: jobject, // global: Method returned by LSPlant
    #[allow(dead_code)]
    hooker: jobject, // global: HsBridge instance
    is_static: bool,
    #[allow(dead_code)]
    sig: String,
    backup_art: *mut c_void, // ArtMethod* of the backup (for the id remap)
}
unsafe impl Send for Hook {}
unsafe impl Sync for Hook {}

struct Registry {
    hooks: HashMap<u64, Arc<Hook>>, // hook id -> hook
    groups: Vec<Arc<Group>>,         // insertion order
    next_hook_id: u64,
    next_group_id: u64,
}

static REGISTRY: LazyLock<RwLock<Registry>> = LazyLock::new(|| {
    RwLock::new(Registry {
        hooks: HashMap::new(),
        groups: Vec::new(),
        next_hook_id: 1,
        next_group_id: 1,
    })
});

static STREAMING: AtomicBool = AtomicBool::new(false);
/// True while any live probe wants per-call allocation bytes; read by the
/// VMObjectAlloc handler in alloc.rs on every allocation.
pub static ALLOC_COUNTING: AtomicBool = AtomicBool::new(false);
static CALLBACK_ERRORS: AtomicU64 = AtomicU64::new(0);
/// CLOCK_MONOTONIC ns when the current PROBE_STREAM started (event `t=`).
static STREAM_START_NS: AtomicU64 = AtomicU64::new(0);

struct Event {
    group: u64,
    /// Call end, in µs since the stream started (wire `t=`).
    ts_us: u64,
    thread: String,
    main: bool,
    wall_us: u64,
    cpu_us: u64,
    excl_us: u64,
    bytes: i64,
    fp: Option<u64>,
    flags: u32,
    argsfp: Option<String>,
    args: Option<String>,
    stack: Option<String>,
}

struct Ring {
    events: VecDeque<Event>,
    dropped: u64,
}
static RING: Mutex<Ring> = Mutex::new(Ring { events: VecDeque::new(), dropped: 0 });

thread_local! {
    /// Active probe frames on this thread: accumulated child wall time.
    static FRAMES: RefCell<Vec<u64>> = const { RefCell::new(Vec::new()) };
    static ALLOC_BYTES: Cell<i64> = const { Cell::new(0) };
    static THREAD_INFO: OnceCell<(String, bool)> = const { OnceCell::new() };
}

/// Called by the VMObjectAlloc handler (alloc.rs) on the allocating thread.
#[inline]
pub fn note_alloc(size: jlong) {
    ALLOC_BYTES.with(|c| c.set(c.get().wrapping_add(size)));
}

/// Linux: the main thread's tid equals the pid.
fn is_main_thread() -> bool {
    #[cfg(any(target_os = "android", target_os = "linux"))]
    unsafe {
        libc::gettid() == libc::getpid()
    }
    #[cfg(not(any(target_os = "android", target_os = "linux")))]
    {
        true
    }
}

fn now_ns(clock: libc::clockid_t) -> u64 {
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    unsafe { libc::clock_gettime(clock, &mut ts) };
    (ts.tv_sec as u64) * 1_000_000_000 + ts.tv_nsec as u64
}

unsafe fn thread_info(jvmti: Jvmti, env: *mut JNIEnv) -> (String, bool) {
    THREAD_INFO.with(|cell| {
        cell.get_or_init(|| {
            let name = jvmti
                .get_thread_name(env, current_thread(jvmti))
                .unwrap_or_default()
                .replace(['\t', '\n', '\r'], " ");
            let main = is_main_thread();
            (name, main)
        })
        .clone()
    })
}

/// A local ref to the current java.lang.Thread (via Thread.currentThread()).
unsafe fn current_thread(_jvmti: Jvmti) -> jobject {
    let env = get_jni_env();
    let cls = jni!(env, FindClass)(env, b"java/lang/Thread\0".as_ptr() as *const c_char);
    if cls.is_null() {
        jni!(env, ExceptionClear)(env);
        return std::ptr::null_mut();
    }
    let mid = jni!(env, GetStaticMethodID)(
        env,
        cls,
        b"currentThread\0".as_ptr() as *const c_char,
        b"()Ljava/lang/Thread;\0".as_ptr() as *const c_char,
    );
    let t = jni!(env, CallStaticObjectMethod)(env, cls, mid);
    jni!(env, DeleteLocalRef)(env, cls);
    t
}

// ------------------------------------------------------------------
// Callback path
// ------------------------------------------------------------------

/// Native side of HsBridge.dispatch(long, Object[]). Runs on the hooked
/// method's thread.
unsafe extern "C" fn dispatch(
    env: *mut JNIEnv,
    _cls: jclass,
    hook_id: jlong,
    args: jobjectArray,
) -> jobject {
    let hook = REGISTRY
        .read()
        .ok()
        .and_then(|r| r.hooks.get(&(hook_id as u64)).cloned());
    let Some(rt) = runtime() else { return std::ptr::null_mut() };
    let Some(hook) = hook else {
        // Hook vanished between unhook and this call: nothing safe to do.
        CALLBACK_ERRORS.fetch_add(1, Ordering::Relaxed);
        return std::ptr::null_mut();
    };
    let group = &hook.group;
    group.hits.fetch_add(1, Ordering::Relaxed);
    let n = group.seen.fetch_add(1, Ordering::Relaxed);
    let record = STREAMING.load(Ordering::Relaxed)
        && !group.calibration
        && (group.sample <= 1 || n % group.sample == 0);
    if !record {
        let (result, thrown) = invoke_backup(env, &rt, &hook, args);
        if !thrown.is_null() {
            jni!(env, Throw)(env, thrown);
        }
        return result;
    }

    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        timed_call(env, &rt, &hook, args)
    })) {
        Ok(result) => result,
        Err(_) => {
            CALLBACK_ERRORS.fetch_add(1, Ordering::Relaxed);
            std::ptr::null_mut()
        }
    }
}

unsafe fn timed_call(env: *mut JNIEnv, rt: &Runtime, hook: &Hook, args: jobjectArray) -> jobject {
    let group = &hook.group;
    let jvmti = crate::jvmti();

    let fp = if group.fp || group.argsfp { Some(fingerprints(env, rt, args)) } else { None };

    let a0 = ALLOC_BYTES.with(|c| c.get());
    FRAMES.with(|f| f.borrow_mut().push(0));
    let w0 = now_ns(libc::CLOCK_MONOTONIC);
    let c0 = now_ns(libc::CLOCK_THREAD_CPUTIME_ID);

    // If the original throws, the exception must NOT stay pending while we
    // keep using JNI below (CheckJNI aborts the process on the next call —
    // seen as a native crash while an app was already OutOfMemoryError-ing).
    // invoke_backup hands it back cleared; it is re-thrown right before
    // returning to the caller.
    let (result, thrown) = invoke_backup(env, rt, hook, args);
    let threw = !thrown.is_null();

    let c1 = now_ns(libc::CLOCK_THREAD_CPUTIME_ID);
    let w1 = now_ns(libc::CLOCK_MONOTONIC);
    let child_ns = FRAMES.with(|f| {
        let mut f = f.borrow_mut();
        let child = f.pop().unwrap_or(0);
        if let Some(parent) = f.last_mut() {
            *parent = parent.saturating_add(w1.saturating_sub(w0));
        }
        child
    });
    let a1 = ALLOC_BYTES.with(|c| c.get());

    let wall_ns = w1.saturating_sub(w0);
    let wall_us = wall_ns / 1000;
    let cpu_us = c1.saturating_sub(c0) / 1000;
    let excl_us = wall_ns.saturating_sub(child_ns) / 1000;
    let bytes = if group.alloc { a1.wrapping_sub(a0) } else { -1 };

    let mut flags = 0u32;
    if !rt.suspended.is_null()
        && !result.is_null()
        && jni!(env, IsSameObject)(env, result, rt.suspended) == JNI_TRUE
    {
        flags |= 1;
    }
    if threw {
        flags |= 2;
    }
    let slow = wall_us > group.slow_us;
    if slow {
        flags |= 4;
    }

    // Render arguments on slow calls, and once per distinct fingerprint so
    // the CLI has an example for every redundancy bucket.
    let mut render = slow && !group.argfmt.is_empty();
    if !render && !group.argfmt.is_empty() {
        if let Some((combined, _)) = &fp {
            if let Ok(mut seen) = group.rendered_fps.lock() {
                if seen.len() < MAX_RENDERED_FPS && seen.insert(*combined) {
                    render = true;
                }
            }
        }
    }
    let args_text = if render {
        flags |= 8;
        Some(render_args(env, rt, jvmti, args, &group.argfmt))
    } else {
        None
    };

    let stack = if slow && group.stack_depth > 0 {
        let methods = jvmti.get_stack_trace(std::ptr::null_mut(), group.stack_depth as usize);
        let raw: Vec<String> = methods
            .into_iter()
            .map(|m| alloc::frame_name(jvmti, env, m))
            .collect();
        Some(strip_probe_frames(&raw).join(";"))
    } else {
        None
    };

    let (thread, main) = thread_info(jvmti, env);
    let ev = Event {
        group: group.id,
        ts_us: w1.saturating_sub(STREAM_START_NS.load(Ordering::Relaxed)) / 1000,
        thread,
        main,
        wall_us,
        cpu_us,
        excl_us,
        bytes,
        fp: fp.as_ref().map(|(c, _)| *c),
        flags,
        argsfp: if group.argsfp { fp.as_ref().map(|(_, per)| per.clone()) } else { None },
        args: args_text,
        stack,
    };
    if let Ok(mut ring) = RING.lock() {
        if ring.events.len() >= RING_CAP {
            ring.dropped += 1;
        } else {
            ring.events.push_back(ev);
        }
    }
    if threw {
        jni!(env, Throw)(env, thrown);
    }
    result
}

/// Invoke the original method through the LSPlant backup. Returns the
/// (boxed) result and the exception it threw (a local ref, or null). The
/// exception is *cleared* on `env`; the caller re-throws it once it is done
/// with JNI, because no JNI call is legal while an exception is pending.
unsafe fn invoke_backup(env: *mut JNIEnv, rt: &Runtime, hook: &Hook, args: jobjectArray) -> (jobject, jobject) {
    let len = if args.is_null() { 0 } else { jni!(env, GetArrayLength)(env, args) };
    let (receiver, call_args, owned) = if hook.is_static || len == 0 {
        (std::ptr::null_mut(), args, false)
    } else {
        let receiver = jni!(env, GetObjectArrayElement)(env, args, 0);
        let rest = jni!(env, NewObjectArray)(env, len - 1, rt.object_class, std::ptr::null_mut());
        for i in 1..len {
            let e = jni!(env, GetObjectArrayElement)(env, args, i);
            jni!(env, SetObjectArrayElement)(env, rest, i - 1, e);
            if !e.is_null() {
                jni!(env, DeleteLocalRef)(env, e);
            }
        }
        (receiver, rest, true)
    };

    let result = jni!(env, CallObjectMethod)(env, hook.backup, rt.method_invoke, receiver, call_args);
    if owned {
        jni!(env, DeleteLocalRef)(env, call_args);
        if !receiver.is_null() {
            jni!(env, DeleteLocalRef)(env, receiver);
        }
    }

    if jni!(env, ExceptionCheck)(env) == JNI_TRUE {
        let ex = jni!(env, ExceptionOccurred)(env);
        jni!(env, ExceptionClear)(env);
        let mut to_throw = ex;
        if !ex.is_null() && jni!(env, IsInstanceOf)(env, ex, rt.ite_class) == JNI_TRUE {
            let cause = jni!(env, CallObjectMethod)(env, ex, rt.get_cause);
            if jni!(env, ExceptionCheck)(env) == JNI_TRUE {
                jni!(env, ExceptionClear)(env);
            } else if !cause.is_null() {
                to_throw = cause;
            }
        }
        return (std::ptr::null_mut(), to_throw);
    }
    (result, std::ptr::null_mut())
}

/// (combined FNV-1a over per-arg hashCodes, "h,h,h" per-arg list).
unsafe fn fingerprints(env: *mut JNIEnv, rt: &Runtime, args: jobjectArray) -> (u64, String) {
    let len = if args.is_null() { 0 } else { jni!(env, GetArrayLength)(env, args) };
    let mut combined: u64 = 0xcbf29ce484222325;
    let mut per = String::with_capacity(len as usize * 9);
    for i in 0..len {
        let e = jni!(env, GetObjectArrayElement)(env, args, i);
        let h: u32 = if e.is_null() {
            0
        } else {
            let v = jni!(env, CallIntMethod)(env, e, rt.hash_code);
            if jni!(env, ExceptionCheck)(env) == JNI_TRUE {
                jni!(env, ExceptionClear)(env);
                0
            } else {
                v as u32
            }
        };
        if !e.is_null() {
            jni!(env, DeleteLocalRef)(env, e);
        }
        for b in h.to_le_bytes() {
            combined ^= b as u64;
            combined = combined.wrapping_mul(0x100000001b3);
        }
        if i > 0 {
            per.push(',');
        }
        per.push_str(&format!("{h:x}"));
    }
    (combined, per)
}

unsafe fn render_args(
    env: *mut JNIEnv,
    rt: &Runtime,
    jvmti: Jvmti,
    args: jobjectArray,
    fmts: &[(usize, ArgFmt)],
) -> String {
    let len = if args.is_null() { 0 } else { jni!(env, GetArrayLength)(env, args) as usize };
    let mut out = String::new();
    for (idx, fmt) in fmts {
        if *idx >= len {
            continue;
        }
        let e = jni!(env, GetObjectArrayElement)(env, args, *idx as jsize);
        let text = if e.is_null() {
            "null".to_string()
        } else {
            match fmt {
                ArgFmt::Tag => format!("tag={}", ensure_tag(jvmti, e)),
                ArgFmt::Class => {
                    let k = jni!(env, GetObjectClass)(env, e);
                    let name = jvmti
                        .get_class_signature(k)
                        .map(|s| sig_to_readable(&s))
                        .unwrap_or_else(|| "?".into());
                    jni!(env, DeleteLocalRef)(env, k);
                    name
                }
                ArgFmt::Str => {
                    let s = jni!(env, CallObjectMethod)(env, e, rt.to_string) as jstring;
                    if jni!(env, ExceptionCheck)(env) == JNI_TRUE {
                        jni!(env, ExceptionClear)(env);
                        "<toString threw>".to_string()
                    } else if s.is_null() {
                        "null".to_string()
                    } else {
                        let text = jstring_to_string(env, s).unwrap_or_default();
                        jni!(env, DeleteLocalRef)(env, s);
                        truncate(&text, MAX_RENDER_CHARS)
                    }
                }
            }
        };
        if !e.is_null() {
            jni!(env, DeleteLocalRef)(env, e);
        }
        if !out.is_empty() {
            out.push(';');
        }
        out.push_str(&format!("{}={}", idx, escape(&text)));
    }
    out
}

/// Drop the probe machinery's own frames from a captured stack: LSPlant's
/// generated hooker class (`HsProbe_.<method>`, which is also how the hooked
/// method itself appears on the stack), our bridge class, and the
/// `Method.invoke` frame through which an enclosing probe called its backup.
fn strip_probe_frames(frames: &[String]) -> Vec<String> {
    let is_probe = |f: &str| f.starts_with("HsProbe_") || f.starts_with("dev.heapstream.HsBridge");
    let mut out = Vec::with_capacity(frames.len());
    for (i, f) in frames.iter().enumerate() {
        if is_probe(f) {
            continue;
        }
        if f == "java.lang.reflect.Method.invoke" && frames.get(i + 1).map_or(false, |n| is_probe(n)) {
            continue;
        }
        out.push(f.clone());
    }
    out
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut t: String = s.chars().take(max).collect();
    t.push('…');
    t
}

fn escape(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('\t', "\\t")
        .replace('\n', "\\n")
        .replace('\r', "\\r")
        .replace(';', "\\;")
}

unsafe fn jstring_to_string(env: *mut JNIEnv, s: jstring) -> Option<String> {
    let p = jni!(env, GetStringUTFChars)(env, s, std::ptr::null_mut());
    if p.is_null() {
        return None;
    }
    let out = CStr::from_ptr(p).to_string_lossy().into_owned();
    jni!(env, ReleaseStringUTFChars)(env, s, p);
    Some(out)
}

fn format_event(ev: &Event) -> String {
    let mut line = format!(
        "P\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
        ev.group,
        ev.thread,
        ev.main as u8,
        ev.wall_us,
        ev.cpu_us,
        ev.excl_us,
        ev.bytes,
        ev.fp.map_or("-".to_string(), |f| format!("{f:x}")),
        ev.flags
    );
    line.push_str(&format!("\tt={}", ev.ts_us));
    if let Some(a) = &ev.argsfp {
        line.push_str("\targsfp=");
        line.push_str(a);
    }
    if let Some(a) = &ev.args {
        line.push_str("\targs=");
        line.push_str(a);
    }
    if let Some(s) = &ev.stack {
        line.push_str("\tstack=");
        line.push_str(s);
    }
    line
}

// ------------------------------------------------------------------
// Initialisation
// ------------------------------------------------------------------

/// Promote a reference to a global ref, releasing the local it came from.
/// LSPlant hands back *global* refs (e.g. the backup Method from Hook), and
/// CheckJNI aborts on DeleteLocalRef of a global, so check the kind first.
unsafe fn new_global(env: *mut JNIEnv, r: jobject) -> jobject {
    if r.is_null() {
        return std::ptr::null_mut();
    }
    const JNI_GLOBAL_REF_TYPE: jint = 2;
    if jni!(env, GetObjectRefType)(env, r) as jint == JNI_GLOBAL_REF_TYPE {
        return r;
    }
    let g = jni!(env, NewGlobalRef)(env, r);
    jni!(env, DeleteLocalRef)(env, r);
    g
}

unsafe fn clear_exception(env: *mut JNIEnv) -> bool {
    if jni!(env, ExceptionCheck)(env) == JNI_TRUE {
        jni!(env, ExceptionClear)(env);
        return true;
    }
    false
}

unsafe fn cstr(s: &str) -> CString {
    CString::new(s).unwrap_or_default()
}

/// The app's class loader: the main thread's context class loader, which
/// ActivityThread points at the APK's PathClassLoader. (Android's "system"
/// class loader is NOT the app loader — it only knows java.class.path — so
/// Class.forName through it misses every app class that isn't loaded yet.)
/// Falls back to the system loader if the main looper isn't available.
unsafe fn app_class_loader(env: *mut JNIEnv) -> jobject {
    let looper_class = jni!(env, FindClass)(env, b"android/os/Looper\0".as_ptr() as *const c_char);
    if !looper_class.is_null() {
        let get_main = jni!(env, GetStaticMethodID)(
            env,
            looper_class,
            b"getMainLooper\0".as_ptr() as *const c_char,
            b"()Landroid/os/Looper;\0".as_ptr() as *const c_char,
        );
        let get_thread = jni!(env, GetMethodID)(
            env,
            looper_class,
            b"getThread\0".as_ptr() as *const c_char,
            b"()Ljava/lang/Thread;\0".as_ptr() as *const c_char,
        );
        let thread_class = jni!(env, FindClass)(env, b"java/lang/Thread\0".as_ptr() as *const c_char);
        let get_ccl = if thread_class.is_null() {
            std::ptr::null_mut()
        } else {
            jni!(env, GetMethodID)(
                env,
                thread_class,
                b"getContextClassLoader\0".as_ptr() as *const c_char,
                b"()Ljava/lang/ClassLoader;\0".as_ptr() as *const c_char,
            )
        };
        if !get_main.is_null() && !get_thread.is_null() && !get_ccl.is_null() {
            let looper = jni!(env, CallStaticObjectMethod)(env, looper_class, get_main);
            if !looper.is_null() {
                let thread = jni!(env, CallObjectMethod)(env, looper, get_thread);
                jni!(env, DeleteLocalRef)(env, looper);
                if !thread.is_null() {
                    let loader = jni!(env, CallObjectMethod)(env, thread, get_ccl);
                    jni!(env, DeleteLocalRef)(env, thread);
                    if !clear_exception(env) && !loader.is_null() {
                        jni!(env, DeleteLocalRef)(env, looper_class);
                        if !thread_class.is_null() {
                            jni!(env, DeleteLocalRef)(env, thread_class);
                        }
                        return loader;
                    }
                }
            }
        }
        clear_exception(env);
        jni!(env, DeleteLocalRef)(env, looper_class);
        if !thread_class.is_null() {
            jni!(env, DeleteLocalRef)(env, thread_class);
        }
    }
    clear_exception(env);
    let cl_class = jni!(env, FindClass)(env, b"java/lang/ClassLoader\0".as_ptr() as *const c_char);
    if cl_class.is_null() {
        clear_exception(env);
        return std::ptr::null_mut();
    }
    let mid = jni!(env, GetStaticMethodID)(
        env,
        cl_class,
        b"getSystemClassLoader\0".as_ptr() as *const c_char,
        b"()Ljava/lang/ClassLoader;\0".as_ptr() as *const c_char,
    );
    let loader = jni!(env, CallStaticObjectMethod)(env, cl_class, mid);
    jni!(env, DeleteLocalRef)(env, cl_class);
    clear_exception(env);
    loader
}

/// Class.forName(name, false, loader) — resolves classes the agent thread's
/// own loader can't see and that aren't loaded yet.
unsafe fn load_class_via(env: *mut JNIEnv, loader: jobject, fqcn: &str) -> jclass {
    let class_class = jni!(env, FindClass)(env, b"java/lang/Class\0".as_ptr() as *const c_char);
    if class_class.is_null() {
        clear_exception(env);
        return std::ptr::null_mut();
    }
    let mid = jni!(env, GetStaticMethodID)(
        env,
        class_class,
        b"forName\0".as_ptr() as *const c_char,
        b"(Ljava/lang/String;ZLjava/lang/ClassLoader;)Ljava/lang/Class;\0".as_ptr() as *const c_char,
    );
    let name = jni!(env, NewStringUTF)(env, cstr(fqcn).as_ptr());
    let k = jni!(env, CallStaticObjectMethod)(env, class_class, mid, name, JNI_FALSE as jboolean as jint, loader);
    jni!(env, DeleteLocalRef)(env, name);
    jni!(env, DeleteLocalRef)(env, class_class);
    if clear_exception(env) {
        return std::ptr::null_mut();
    }
    k as jclass
}

unsafe fn load_bridge_class(env: *mut JNIEnv) -> Result<jclass, String> {
    let bb_class = jni!(env, FindClass)(env, b"java/nio/ByteBuffer\0".as_ptr() as *const c_char);
    let loader_class = jni!(env, FindClass)(
        env,
        b"dalvik/system/InMemoryDexClassLoader\0".as_ptr() as *const c_char,
    );
    if bb_class.is_null() || loader_class.is_null() {
        clear_exception(env);
        return Err("InMemoryDexClassLoader/ByteBuffer not found (API < 26?)".into());
    }
    let wrap = jni!(env, GetStaticMethodID)(
        env,
        bb_class,
        b"wrap\0".as_ptr() as *const c_char,
        b"([B)Ljava/nio/ByteBuffer;\0".as_ptr() as *const c_char,
    );
    let bytes = jni!(env, NewByteArray)(env, BRIDGE_DEX.len() as jsize);
    jni!(env, SetByteArrayRegion)(
        env,
        bytes,
        0,
        BRIDGE_DEX.len() as jsize,
        BRIDGE_DEX.as_ptr() as *const i8,
    );
    let buffer = jni!(env, CallStaticObjectMethod)(env, bb_class, wrap, bytes);
    let ctor = jni!(env, GetMethodID)(
        env,
        loader_class,
        b"<init>\0".as_ptr() as *const c_char,
        b"(Ljava/nio/ByteBuffer;Ljava/lang/ClassLoader;)V\0".as_ptr() as *const c_char,
    );
    let parent = app_class_loader(env);
    let loader = jni!(env, NewObject)(env, loader_class, ctor, buffer, parent);
    if clear_exception(env) || loader.is_null() {
        return Err("InMemoryDexClassLoader construction failed".into());
    }
    let load_class = jni!(env, GetMethodID)(
        env,
        loader_class,
        b"loadClass\0".as_ptr() as *const c_char,
        b"(Ljava/lang/String;)Ljava/lang/Class;\0".as_ptr() as *const c_char,
    );
    let name = jni!(env, NewStringUTF)(env, cstr(BRIDGE_CLASS).as_ptr());
    let klass = jni!(env, CallObjectMethod)(env, loader, load_class, name) as jclass;
    if clear_exception(env) || klass.is_null() {
        return Err(format!("loadClass({BRIDGE_CLASS}) failed"));
    }
    // Keep the loader reachable for the process lifetime.
    jni!(env, NewGlobalRef)(env, loader);
    for r in [bytes as jobject, buffer, loader, name, bb_class as jobject, loader_class as jobject, parent] {
        if !r.is_null() {
            jni!(env, DeleteLocalRef)(env, r);
        }
    }
    Ok(klass)
}

unsafe fn init_runtime(jvmti: Jvmti, env: *mut JNIEnv) -> Result<Arc<Runtime>, String> {
    if let Some(rt) = runtime() {
        return Ok(rt);
    }
    let syms = art_symbols()?;
    logi(&format!(
        "probe: {} libart symbols from {} (bias 0x{:x})",
        syms.len(),
        syms.path,
        syms.bias
    ));

    if hs_lsplant_init(env, resolve_exact, resolve_prefix, std::ptr::null_mut()) == 0 {
        return Err(format!("LSPlant init failed: {}", last_shim_error()));
    }
    // jmethodID remapping for backup methods (required to unhook safely under
    // JVMTI's index-based ids). Failure is not fatal: probes still work, but
    // hooks then stay installed (disabled) instead of being removed.
    let can_unhook = hs_jni_id_hook_install(resolve_exact, std::ptr::null_mut()) != 0;
    if !can_unhook {
        loge(&format!(
            "probe: EncodeGenericId hook not installed ({}); PROBE_CLEAR will disable hooks without removing them",
            last_shim_error()
        ));
    }
    let executable = jni!(env, FindClass)(env, b"java/lang/reflect/Executable\0".as_ptr() as *const c_char);
    let art_method_fid = if executable.is_null() {
        std::ptr::null_mut()
    } else {
        let f = jni!(env, GetFieldID)(env, executable, b"artMethod\0".as_ptr() as *const c_char, b"J\0".as_ptr() as *const c_char);
        jni!(env, DeleteLocalRef)(env, executable);
        f
    };
    if clear_exception(env) || art_method_fid.is_null() {
        return Err("Executable.artMethod field not accessible".into());
    }

    let bridge_local = load_bridge_class(env)?;
    let dispatch_name = cstr("dispatch");
    let dispatch_sig = cstr("(J[Ljava/lang/Object;)Ljava/lang/Object;");
    let natives = [JNINativeMethod {
        name: dispatch_name.as_ptr() as *mut c_char,
        signature: dispatch_sig.as_ptr() as *mut c_char,
        fnPtr: dispatch as *mut c_void,
    }];
    if jni!(env, RegisterNatives)(env, bridge_local, natives.as_ptr(), 1) != 0 {
        clear_exception(env);
        return Err("RegisterNatives(HsBridge.dispatch) failed".into());
    }
    let bridge_ctor = jni!(env, GetMethodID)(
        env,
        bridge_local,
        b"<init>\0".as_ptr() as *const c_char,
        b"(J)V\0".as_ptr() as *const c_char,
    );
    let callback_mid = jni!(env, GetMethodID)(
        env,
        bridge_local,
        b"callback\0".as_ptr() as *const c_char,
        b"([Ljava/lang/Object;)Ljava/lang/Object;\0".as_ptr() as *const c_char,
    );
    let noop_mid = jni!(env, GetStaticMethodID)(
        env,
        bridge_local,
        b"noop\0".as_ptr() as *const c_char,
        b"([Ljava/lang/Object;)Ljava/lang/Object;\0".as_ptr() as *const c_char,
    );
    if bridge_ctor.is_null() || callback_mid.is_null() || noop_mid.is_null() {
        clear_exception(env);
        return Err("HsBridge members not found".into());
    }
    let callback_method = new_global(
        env,
        jni!(env, ToReflectedMethod)(env, bridge_local, callback_mid, JNI_FALSE),
    );

    let method_class = jni!(env, FindClass)(env, b"java/lang/reflect/Method\0".as_ptr() as *const c_char);
    let method_invoke = jni!(env, GetMethodID)(
        env,
        method_class,
        b"invoke\0".as_ptr() as *const c_char,
        b"(Ljava/lang/Object;[Ljava/lang/Object;)Ljava/lang/Object;\0".as_ptr() as *const c_char,
    );
    jni!(env, DeleteLocalRef)(env, method_class);
    let ite_local = jni!(env, FindClass)(
        env,
        b"java/lang/reflect/InvocationTargetException\0".as_ptr() as *const c_char,
    );
    let throwable = jni!(env, FindClass)(env, b"java/lang/Throwable\0".as_ptr() as *const c_char);
    let get_cause = jni!(env, GetMethodID)(
        env,
        throwable,
        b"getCause\0".as_ptr() as *const c_char,
        b"()Ljava/lang/Throwable;\0".as_ptr() as *const c_char,
    );
    jni!(env, DeleteLocalRef)(env, throwable);
    let object_local = jni!(env, FindClass)(env, b"java/lang/Object\0".as_ptr() as *const c_char);
    let hash_code = jni!(env, GetMethodID)(
        env,
        object_local,
        b"hashCode\0".as_ptr() as *const c_char,
        b"()I\0".as_ptr() as *const c_char,
    );
    let to_string = jni!(env, GetMethodID)(
        env,
        object_local,
        b"toString\0".as_ptr() as *const c_char,
        b"()Ljava/lang/String;\0".as_ptr() as *const c_char,
    );
    if clear_exception(env) || method_invoke.is_null() || get_cause.is_null() || hash_code.is_null() {
        return Err("core reflection members not found".into());
    }

    // kotlin.coroutines.intrinsics.CoroutineSingletons.COROUTINE_SUSPENDED —
    // present only in Kotlin apps; absence just disables the suspend flag.
    let mut suspended: jobject = std::ptr::null_mut();
    let loader = app_class_loader(env);
    let singletons = load_class_via(env, loader, "kotlin.coroutines.intrinsics.CoroutineSingletons");
    if !singletons.is_null() {
        let fid = jni!(env, GetStaticFieldID)(
            env,
            singletons,
            b"COROUTINE_SUSPENDED\0".as_ptr() as *const c_char,
            b"Lkotlin/coroutines/intrinsics/CoroutineSingletons;\0".as_ptr() as *const c_char,
        );
        if !fid.is_null() {
            suspended = new_global(env, jni!(env, GetStaticObjectField)(env, singletons, fid));
        }
        clear_exception(env);
        jni!(env, DeleteLocalRef)(env, singletons);
    }
    if !loader.is_null() {
        jni!(env, DeleteLocalRef)(env, loader);
    }

    let rt = Arc::new(Runtime {
        bridge_class: new_global(env, bridge_local) as jclass,
        bridge_ctor,
        callback_method,
        noop_mid,
        method_invoke,
        ite_class: new_global(env, ite_local) as jclass,
        get_cause,
        object_class: new_global(env, object_local) as jclass,
        hash_code,
        to_string,
        suspended,
        art_method_fid,
        can_unhook,
        overhead_ns: 0,
    });
    if let Ok(mut g) = RUNTIME.write() {
        *g = Some(rt.clone());
    }

    let overhead_ns = calibrate(jvmti, env, &rt).unwrap_or(0);
    let rt = Arc::new(Runtime { overhead_ns, ..Runtime::clone_shallow(&rt) });
    if let Ok(mut g) = RUNTIME.write() {
        *g = Some(rt.clone());
    }
    logi(&format!("probe: LSPlant ready, hook overhead ~{} ns/call", overhead_ns));
    Ok(rt)
}

impl Runtime {
    fn clone_shallow(&self) -> Runtime {
        Runtime {
            bridge_class: self.bridge_class,
            bridge_ctor: self.bridge_ctor,
            callback_method: self.callback_method,
            noop_mid: self.noop_mid,
            method_invoke: self.method_invoke,
            ite_class: self.ite_class,
            get_cause: self.get_cause,
            object_class: self.object_class,
            hash_code: self.hash_code,
            to_string: self.to_string,
            suspended: self.suspended,
            art_method_fid: self.art_method_fid,
            can_unhook: self.can_unhook,
            overhead_ns: self.overhead_ns,
        }
    }
}

/// Hook HsBridge.noop through the full probe path and measure the per-call
/// cost over a plain call. Returns the overhead in ns/call.
unsafe fn calibrate(jvmti: Jvmti, env: *mut JNIEnv, rt: &Runtime) -> Result<u64, String> {
    const N: u32 = 2000;
    let empty = jni!(env, NewObjectArray)(env, 0, rt.object_class, std::ptr::null_mut());
    let time_calls = |env: *mut JNIEnv| -> u64 {
        let t0 = now_ns(libc::CLOCK_MONOTONIC);
        for _ in 0..N {
            let r = jni!(env, CallStaticObjectMethod)(env, rt.bridge_class, rt.noop_mid, empty);
            if !r.is_null() {
                jni!(env, DeleteLocalRef)(env, r);
            }
        }
        clear_exception(env);
        (now_ns(libc::CLOCK_MONOTONIC) - t0) / N as u64
    };
    // Warm-up then baseline.
    time_calls(env);
    let baseline = time_calls(env);

    let group = Arc::new(Group {
        id: 0,
        class: BRIDGE_CLASS.into(),
        method: "noop".into(),
        label: "calibration".into(),
        slow_us: u64::MAX,
        fp: false,
        argsfp: false,
        stack_depth: 0,
        alloc: false,
        sample: 1,
        argfmt: Vec::new(),
        hits: AtomicU64::new(0),
        seen: AtomicU64::new(0),
        rendered_fps: Mutex::new(HashSet::new()),
        calibration: true,
    });
    let hooked = hook_method(jvmti, env, rt, &group, rt.bridge_class, rt.noop_mid, true, "([Ljava/lang/Object;)Ljava/lang/Object;")?;
    time_calls(env);
    let with_hook = time_calls(env);
    unhook(env, rt, &hooked);
    if let Ok(mut reg) = REGISTRY.write() {
        // hook_method registered it; drop the entry.
        reg.hooks.retain(|_, h| !h.group.calibration);
    }
    jni!(env, DeleteLocalRef)(env, empty);
    Ok(with_hook.saturating_sub(baseline))
}

/// Hook one method: create the hooker, call LSPlant, register the hook.
unsafe fn hook_method(
    _jvmti: Jvmti,
    env: *mut JNIEnv,
    rt: &Runtime,
    group: &Arc<Group>,
    klass: jclass,
    mid: jmethodID,
    is_static: bool,
    sig: &str,
) -> Result<Arc<Hook>, String> {
    let hook_id = {
        let mut reg = REGISTRY.write().map_err(|_| "registry poisoned")?;
        if reg.hooks.len() >= MAX_PROBES {
            return Err(format!("probe limit ({MAX_PROBES})"));
        }
        let id = reg.next_hook_id;
        reg.next_hook_id += 1;
        id
    };
    let target_local = jni!(env, ToReflectedMethod)(env, klass, mid, is_static as jboolean);
    if target_local.is_null() || clear_exception(env) {
        return Err("ToReflectedMethod failed".into());
    }
    let hooker_local = jni!(env, NewObject)(env, rt.bridge_class, rt.bridge_ctor, hook_id as jlong);
    if hooker_local.is_null() || clear_exception(env) {
        jni!(env, DeleteLocalRef)(env, target_local);
        return Err("HsBridge construction failed".into());
    }
    let backup_local = hs_lsplant_hook(env, target_local, hooker_local, rt.callback_method);
    if backup_local.is_null() {
        clear_exception(env);
        let err = last_shim_error();
        jni!(env, DeleteLocalRef)(env, target_local);
        jni!(env, DeleteLocalRef)(env, hooker_local);
        return Err(format!("hook failed: {err}"));
    }
    // LSPlant returns the backup as *its own* global ref and deletes it on
    // UnHook; take a separate global so an in-flight call never sees a
    // dangling reference.
    let backup = jni!(env, NewGlobalRef)(env, backup_local);
    let backup_art = jni!(env, GetLongField)(env, backup, rt.art_method_fid) as usize as *mut c_void;
    let target_art = jni!(env, GetLongField)(env, target_local, rt.art_method_fid) as usize as *mut c_void;
    clear_exception(env);
    hs_backup_register(backup_art, target_art);
    let hook = Arc::new(Hook {
        group: group.clone(),
        target: new_global(env, target_local),
        backup,
        hooker: new_global(env, hooker_local),
        is_static,
        sig: sig.to_string(),
        backup_art,
    });
    if let Ok(mut reg) = REGISTRY.write() {
        reg.hooks.insert(hook_id, hook.clone());
    }
    Ok(hook)
}

unsafe fn unhook(env: *mut JNIEnv, rt: &Runtime, hook: &Hook) -> bool {
    if !rt.can_unhook {
        // Removing the hook needs FromReflectedMethod(backup) inside LSPlant,
        // which segfaults without the id remap. Leave it installed; the
        // registry drop below turns it into a plain pass-through.
        return false;
    }
    let ok = hs_lsplant_unhook(env, hook.target) != 0;
    // Unregister only after LSPlant is done encoding the backup's id.
    hs_backup_unregister(hook.backup_art);
    ok
}

// ------------------------------------------------------------------
// Commands
// ------------------------------------------------------------------

struct AddSpec {
    class: String,
    method: String,
    sig: Option<String>,
    slow_us: u64,
    fp: bool,
    argsfp: bool,
    stack_depth: u64,
    alloc: bool,
    sample: u64,
    argfmt: Vec<(usize, ArgFmt)>,
    label: String,
}

fn parse_add(args: &str) -> Result<AddSpec, String> {
    let mut parts = args.split_whitespace();
    let class = parts.next().ok_or("usage: PROBE_ADD <fqcn> <method> [k=v]...")?.to_string();
    let method = parts.next().ok_or("usage: PROBE_ADD <fqcn> <method> [k=v]...")?.to_string();
    let mut spec = AddSpec {
        class,
        method,
        sig: None,
        slow_us: 16_000,
        fp: false,
        argsfp: false,
        stack_depth: 0,
        alloc: false,
        sample: 1,
        argfmt: Vec::new(),
        label: String::new(),
    };
    for kv in parts {
        let Some((k, v)) = kv.split_once('=') else {
            return Err(format!("bad option '{kv}' (expected key=value)"));
        };
        match k {
            "sig" => spec.sig = Some(v.to_string()),
            "slow_us" => spec.slow_us = v.parse().map_err(|_| "slow_us must be an integer")?,
            "fp" => spec.fp = v == "1",
            "argsfp" => spec.argsfp = v == "1",
            "stack" => spec.stack_depth = v.parse::<u64>().map_err(|_| "stack must be an integer")?.min(MAX_STACK_DEPTH),
            "alloc" => spec.alloc = v == "1",
            "sample" => spec.sample = v.parse::<u64>().map_err(|_| "sample must be an integer")?.max(1),
            "label" => spec.label = v.replace('_', " "),
            "argfmt" => {
                let (i, f) = v.split_once(':').ok_or("argfmt must be <index>:<str|class|tag>")?;
                let idx: usize = i.parse().map_err(|_| "argfmt index must be an integer")?;
                let fmt = match f {
                    "str" => ArgFmt::Str,
                    "class" => ArgFmt::Class,
                    "tag" => ArgFmt::Tag,
                    _ => return Err("argfmt kind must be str|class|tag".into()),
                };
                spec.argfmt.push((idx, fmt));
            }
            _ => return Err(format!("unknown option '{k}'")),
        }
    }
    Ok(spec)
}

/// Resolve a class: loaded-class scan first (no side effects), then
/// Class.forName through the app loader for not-yet-loaded classes.
unsafe fn resolve_class(jvmti: Jvmti, env: *mut JNIEnv, fqcn: &str) -> jclass {
    let k = find_class(jvmti, env, fqcn);
    if !k.is_null() {
        return k;
    }
    let loader = app_class_loader(env);
    let k = load_class_via(env, loader, fqcn);
    if !loader.is_null() {
        jni!(env, DeleteLocalRef)(env, loader);
    }
    k
}

/// (jmethodID, is_static, signature) for every method named `name`
/// declared on `klass` (optionally restricted to `sig`).
unsafe fn matching_methods(jvmti: Jvmti, klass: jclass, name: &str, sig: Option<&str>) -> Vec<(jmethodID, bool, String)> {
    let mut out = Vec::new();
    if let Ok((n, methods)) = jvmti.get_class_methods(klass) {
        for i in 0..n as isize {
            let mid = *methods.offset(i);
            if let Some((mname, msig)) = jvmti.get_method_name(mid) {
                if mname != name {
                    continue;
                }
                if let Some(s) = sig {
                    if s != msig {
                        continue;
                    }
                }
                let mods = jvmti.get_method_modifiers(mid);
                let is_static = mods & 0x0008 != 0;
                let is_abstract = mods & 0x0400 != 0;
                if is_abstract {
                    continue;
                }
                out.push((mid, is_static, msig));
            }
        }
        jvmti.deallocate_raw(methods);
    }
    out
}

pub unsafe fn cmd_probe_add(jvmti: Jvmti, env: *mut JNIEnv, fd: c_int, args: &str) {
    let spec = match parse_add(args) {
        Ok(s) => s,
        Err(e) => {
            send_line(fd, &format!("ERR {e}"));
            return;
        }
    };
    let rt = match init_runtime(jvmti, env) {
        Ok(rt) => rt,
        Err(e) => {
            loge(&format!("probe init: {e}"));
            send_line(fd, &format!("ERR probe init: {e}"));
            return;
        }
    };
    let klass = resolve_class(jvmti, env, &spec.class);
    if klass.is_null() {
        loge(&format!("PROBE_ADD {}: class not found", spec.class));
        send_line(fd, &format!("ERR class not found: {}", spec.class));
        return;
    }
    let methods = matching_methods(jvmti, klass, &spec.method, spec.sig.as_deref());
    if methods.is_empty() {
        jni!(env, DeleteLocalRef)(env, klass);
        loge(&format!("PROBE_ADD {}.{}: method not found", spec.class, spec.method));
        send_line(fd, &format!("ERR method not found: {}.{}", spec.class, spec.method));
        return;
    }
    // Refuse to double-hook a method already covered by a live probe.
    {
        let already = REGISTRY.read().ok().map_or(false, |r| {
            r.groups
                .iter()
                .any(|g| g.class == spec.class && g.method == spec.method && !g.calibration)
        });
        if already {
            jni!(env, DeleteLocalRef)(env, klass);
            send_line(fd, &format!("ERR already probed: {}.{}", spec.class, spec.method));
            return;
        }
    }

    let group_id = {
        let Ok(mut reg) = REGISTRY.write() else {
            send_line(fd, "ERR registry poisoned");
            return;
        };
        let id = reg.next_group_id;
        reg.next_group_id += 1;
        id
    };
    let group = Arc::new(Group {
        id: group_id,
        class: spec.class.clone(),
        method: spec.method.clone(),
        label: spec.label.clone(),
        slow_us: spec.slow_us,
        fp: spec.fp,
        argsfp: spec.argsfp,
        stack_depth: spec.stack_depth,
        alloc: spec.alloc,
        sample: spec.sample,
        argfmt: spec.argfmt.clone(),
        hits: AtomicU64::new(0),
        seen: AtomicU64::new(0),
        rendered_fps: Mutex::new(HashSet::new()),
        calibration: false,
    });

    let mut hooked = 0usize;
    let mut first_static = false;
    let mut first_sig = String::new();
    let mut last_err = String::new();
    for (mid, is_static, sig) in methods {
        match hook_method(jvmti, env, &rt, &group, klass, mid, is_static, &sig) {
            Ok(_) => {
                if hooked == 0 {
                    first_static = is_static;
                    first_sig = sig.clone();
                }
                hooked += 1;
            }
            Err(e) => last_err = e,
        }
    }
    jni!(env, DeleteLocalRef)(env, klass);
    if hooked == 0 {
        send_line(fd, &format!("ERR {last_err}"));
        return;
    }
    if group.alloc && !ALLOC_COUNTING.swap(true, Ordering::SeqCst) && !alloc::stream_active() {
        let err = jvmti.set_event_notification_mode(JVMTI_ENABLE, JVMTI_EVENT_VM_OBJECT_ALLOC);
        if err != JVMTI_ERROR_NONE {
            loge(&format!("probe: enabling VMObjectAlloc for alloc bytes failed: {err}"));
        }
    }
    if let Ok(mut reg) = REGISTRY.write() {
        reg.groups.push(group.clone());
    }
    logi(&format!(
        "PROBE_ADD {}.{} -> id={} hooked={}",
        spec.class, spec.method, group_id, hooked
    ));
    send_line(
        fd,
        &format!(
            "OK id={} hooked={} static={} sig={}",
            group_id,
            hooked,
            first_static as u8,
            first_sig
        ),
    );
}

pub unsafe fn cmd_probe_list(fd: c_int) {
    let Ok(reg) = REGISTRY.read() else {
        send_line(fd, "ERR registry poisoned");
        return;
    };
    for g in reg.groups.iter().filter(|g| !g.calibration) {
        let hooked = reg.hooks.values().filter(|h| h.group.id == g.id).count();
        send_line(
            fd,
            &format!(
                "{}\t{}\t{}\t{}\t{}\t{}",
                g.id,
                g.class,
                g.method,
                hooked,
                g.hits.load(Ordering::Relaxed),
                g.label
            ),
        );
    }
    drop(reg);
    send_line(fd, "END");
}

/// Unhook everything. Returns (cleared, failed).
pub unsafe fn clear_all(jvmti: Jvmti, env: *mut JNIEnv) -> (usize, usize) {
    STREAMING.store(false, Ordering::SeqCst);
    let hooks: Vec<Arc<Hook>> = match REGISTRY.read() {
        Ok(reg) => reg.hooks.values().cloned().collect(),
        Err(_) => Vec::new(),
    };
    let mut cleared = 0;
    let mut failed = 0;
    let rt = runtime();
    for h in &hooks {
        if rt.as_ref().map_or(false, |rt| unhook(env, rt, h)) {
            cleared += 1;
        } else {
            failed += 1;
            loge(&format!("probe: unhook failed for {}.{} (hook left installed, disabled)", h.group.class, h.group.method));
        }
    }
    // Unhook first, then forget: in-flight callbacks still find their hook.
    if let Ok(mut reg) = REGISTRY.write() {
        reg.hooks.clear();
        reg.groups.clear();
        reg.next_group_id = 1;
    }
    if ALLOC_COUNTING.swap(false, Ordering::SeqCst) && !alloc::stream_active() {
        jvmti.set_event_notification_mode(JVMTI_DISABLE, JVMTI_EVENT_VM_OBJECT_ALLOC);
    }
    if let Ok(mut ring) = RING.lock() {
        ring.events.clear();
        ring.dropped = 0;
    }
    CALLBACK_ERRORS.store(0, Ordering::Relaxed);
    if cleared + failed > 0 {
        logi(&format!("PROBE_CLEAR cleared={cleared} failed={failed}"));
    }
    (cleared, failed)
}

pub unsafe fn cmd_probe_clear(jvmti: Jvmti, env: *mut JNIEnv, fd: c_int) {
    let (cleared, failed) = clear_all(jvmti, env);
    send_line(fd, &format!("OK cleared={cleared} failed={failed}"));
}

/// Client went away: drop every hook so the app runs unmodified.
pub unsafe fn on_client_gone(jvmti: Jvmti, env: *mut JNIEnv) {
    let any = REGISTRY.read().map_or(false, |r| !r.hooks.is_empty());
    if any {
        clear_all(jvmti, env);
    }
}

pub unsafe fn cmd_probe_deopt(jvmti: Jvmti, env: *mut JNIEnv, fd: c_int, args: &str) {
    let mut parts = args.split_whitespace();
    let (Some(fqcn), Some(name)) = (parts.next(), parts.next()) else {
        send_line(fd, "ERR usage: PROBE_DEOPT <fqcn> <method>");
        return;
    };
    if init_runtime(jvmti, env).is_err() {
        send_line(fd, "ERR probe init failed");
        return;
    }
    let klass = resolve_class(jvmti, env, fqcn);
    if klass.is_null() {
        send_line(fd, &format!("ERR class not found: {fqcn}"));
        return;
    }
    let mut n = 0;
    for (mid, is_static, _sig) in matching_methods(jvmti, klass, name, None) {
        let m = jni!(env, ToReflectedMethod)(env, klass, mid, is_static as jboolean);
        if !m.is_null() {
            if hs_lsplant_deoptimize(env, m) != 0 {
                n += 1;
            }
            jni!(env, DeleteLocalRef)(env, m);
        }
        clear_exception(env);
    }
    jni!(env, DeleteLocalRef)(env, klass);
    send_line(fd, &format!("OK deoptimized={n}"));
}

fn drain_ring(fd: c_int) -> Option<u64> {
    let batch: Vec<Event> = match RING.lock() {
        Ok(mut ring) => ring.events.drain(..).collect(),
        Err(_) => return Some(0),
    };
    let mut written = 0;
    for ev in &batch {
        if !send_line(fd, &format_event(ev)) {
            return None;
        }
        written += 1;
    }
    Some(written)
}

pub unsafe fn cmd_probe_stream(jvmti: Jvmti, env: *mut JNIEnv, fd: c_int) {
    let Some(rt) = runtime() else {
        send_line(fd, "ERR no probes (PROBE_ADD first)");
        return;
    };
    let probes = REGISTRY.read().map_or(0, |r| r.groups.iter().filter(|g| !g.calibration).count());
    if probes == 0 {
        send_line(fd, "ERR no probes (PROBE_ADD first)");
        return;
    }
    if STREAMING.swap(true, Ordering::SeqCst) {
        send_line(fd, "ERR probe stream already active");
        return;
    }
    if let Ok(mut ring) = RING.lock() {
        ring.events.clear();
        ring.dropped = 0;
    }
    CALLBACK_ERRORS.store(0, Ordering::Relaxed);
    STREAM_START_NS.store(now_ns(libc::CLOCK_MONOTONIC), Ordering::Relaxed);
    send_line(
        fd,
        &format!(
            "OK streaming probes={} overhead_us={:.1}",
            probes,
            rt.overhead_ns as f64 / 1000.0
        ),
    );
    logi(&format!("PROBE_STREAM started ({probes} probes)"));

    let mut sent: u64 = 0;
    let client_gone = crate::pump::run(fd, b"PROBE_STOP", |fd| {
        let n = drain_ring(fd)?;
        sent += n;
        Some(())
    });

    STREAMING.store(false, Ordering::SeqCst);
    let mut gone = client_gone;
    if !gone {
        match drain_ring(fd) {
            Some(n) => sent += n,
            None => gone = true,
        }
    }
    let dropped = RING.lock().map_or(0, |mut r| {
        let d = r.dropped;
        r.dropped = 0;
        r.events.clear();
        d
    });
    let errors = CALLBACK_ERRORS.load(Ordering::Relaxed);
    if !gone {
        send_line(fd, &format!("END {sent} dropped={dropped} errors={errors}"));
    }
    logi(&format!("PROBE_STREAM stopped (sent={sent}, dropped={dropped}, errors={errors})"));
    let _ = (jvmti, env);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_add_defaults_and_options() {
        let s = parse_add("a.b.C run sig=()V slow_us=500 fp=1 argsfp=1 stack=8 alloc=1 sample=3 argfmt=0:str argfmt=2:tag label=Room_query").unwrap();
        assert_eq!(s.class, "a.b.C");
        assert_eq!(s.method, "run");
        assert_eq!(s.sig.as_deref(), Some("()V"));
        assert_eq!(s.slow_us, 500);
        assert!(s.fp && s.argsfp && s.alloc);
        assert_eq!(s.stack_depth, 8);
        assert_eq!(s.sample, 3);
        assert_eq!(s.argfmt, vec![(0, ArgFmt::Str), (2, ArgFmt::Tag)]);
        assert_eq!(s.label, "Room query");
        let d = parse_add("a.b.C run").unwrap();
        assert_eq!(d.slow_us, 16_000);
        assert_eq!(d.sample, 1);
        assert!(parse_add("a.b.C").is_err());
        assert!(parse_add("a.b.C run bogus").is_err());
        assert!(parse_add("a.b.C run argfmt=1:nope").is_err());
        assert_eq!(parse_add("a.b.C run stack=99").unwrap().stack_depth, MAX_STACK_DEPTH);
    }

    #[test]
    fn event_line_format() {
        let ev = Event {
            group: 3,
            ts_us: 555,
            thread: "main".into(),
            main: true,
            wall_us: 1200,
            cpu_us: 300,
            excl_us: 900,
            bytes: -1,
            fp: Some(0xabc),
            flags: 4 | 8,
            argsfp: Some("1,2".into()),
            args: Some("0=SELECT".into()),
            stack: Some("a.B.c;d.E.f".into()),
        };
        assert_eq!(
            format_event(&ev),
            "P\t3\tmain\t1\t1200\t300\t900\t-1\tabc\t12\tt=555\targsfp=1,2\targs=0=SELECT\tstack=a.B.c;d.E.f"
        );
        let bare = Event { fp: None, flags: 0, argsfp: None, args: None, stack: None, ..ev };
        assert_eq!(format_event(&bare), "P\t3\tmain\t1\t1200\t300\t900\t-1\t-\t0\tt=555");
    }

    #[test]
    fn strips_probe_machinery_frames() {
        let raw: Vec<String> = [
            "HsProbe_.doFrame",
            "android.view.Choreographer$FrameDisplayEventReceiver.run",
            "android.os.Handler.handleCallback",
            "android.os.Handler.dispatchMessage",
            "java.lang.reflect.Method.invoke",
            "HsProbe_.dispatchMessage",
            "android.os.Looper.loopOnce",
            "java.lang.reflect.Method.invoke", // genuine app reflection: kept
            "com.app.Plugin.call",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        assert_eq!(
            strip_probe_frames(&raw),
            vec![
                "android.view.Choreographer$FrameDisplayEventReceiver.run",
                "android.os.Handler.handleCallback",
                "android.os.Handler.dispatchMessage",
                "android.os.Looper.loopOnce",
                "java.lang.reflect.Method.invoke",
                "com.app.Plugin.call",
            ]
        );
    }

    #[test]
    fn escape_and_truncate() {
        assert_eq!(escape("a;b\tc"), "a\\;b\\tc");
        assert_eq!(truncate("hello", 3), "hel…");
        assert_eq!(truncate("hi", 3), "hi");
    }
}
