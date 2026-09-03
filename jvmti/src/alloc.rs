//! Real-time allocation streaming.
//!
//! ART dispatches JVMTI's VMObjectAlloc event for (essentially) every managed
//! allocation — it implements the event via the runtime's allocation
//! instrumentation listener, unlike HotSpot where the event only covers
//! VM-internal allocations. That makes it a live "what is being allocated
//! right now" feed with no bytecode rewriting.
//!
//! Protocol:
//!   ALLOC_STREAM <sample> [prefix]
//!     -> OK streaming sample=<n> prefix=<p>
//!     -> one row per sampled allocation: <size>\t<fqcn>\t<thread>
//!     -> client sends ALLOC_STOP (or disconnects) to finish
//!     -> END <sent> dropped=<n> seen=<n>
//!
//! Design: the VMObjectAlloc callback fires on the *allocating* app threads,
//! so it must never block on socket I/O. Events are pushed into a bounded
//! ring buffer; the listener thread drains the ring and writes to the client,
//! polling the socket for the ALLOC_STOP line between drains. When the ring
//! is full, new events are counted as dropped rather than stalling the app.

use crate::jvmti::*;
use crate::{commands::sig_to_readable, send_line};
use jni_sys::{jclass, jlong, jobject, JNIEnv};
use std::collections::VecDeque;
use std::os::raw::{c_char, c_int};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex;

/// Max buffered events between drains (listener drains every ~100ms).
const RING_CAP: usize = 8192;

/// Max stack frames a client may request per event.
const MAX_STACK_DEPTH: u32 = 32;

pub struct AllocEvent {
    pub size: jlong,
    pub cls: String,
    pub thread: String,
    pub stack: String, // ';'-joined "pkg.Class.method" frames, "" when off
}

struct AllocState {
    ring: VecDeque<AllocEvent>,
    dropped: u64,
}

/// Package filter for the active stream. Published lock-free via FILTER:
/// the allocation callback runs for EVERY allocation in the process, so a
/// mutex here gets hammered by tens of thousands of lock ops/sec across all
/// app threads and can starve the (unfairly scheduled) pump thread right
/// off the ring lock — observed as the agent not answering ALLOC_STOP
/// during allocation storms. The filter is immutable per stream, so an
/// AtomicPtr snapshot needs no locking at all on the hot path.
struct Filter {
    include: Vec<String>, // keep classes matching ANY of these FQCN prefixes
    exclude: Vec<String>, // ...then drop classes matching any of these
}

impl Filter {
    fn matches(&self, cls: &str) -> bool {
        if !self.include.is_empty() && !self.include.iter().any(|p| cls.starts_with(p.as_str())) {
            return false;
        }
        !self.exclude.iter().any(|p| cls.starts_with(p.as_str()))
    }
}

/// Owned Box<Filter>, swapped in at stream start. Old filters are
/// intentionally leaked (a few hundred bytes per ALLOC_STREAM invocation):
/// a straggling callback from a previous stream may still hold the old
/// pointer, and this is the simplest way to keep that read safe forever.
static FILTER: std::sync::atomic::AtomicPtr<Filter> =
    std::sync::atomic::AtomicPtr::new(std::ptr::null_mut());

static ACTIVE: AtomicBool = AtomicBool::new(false);

/// True while an ALLOC_STREAM is running (probe.rs consults this before
/// turning the VMObjectAlloc event off).
pub fn stream_active() -> bool {
    ACTIVE.load(Ordering::SeqCst)
}
static SAMPLE: AtomicU64 = AtomicU64::new(1);
static SEEN: AtomicU64 = AtomicU64::new(0);
static STACK_DEPTH: AtomicU64 = AtomicU64::new(0); // 0 = no stack capture
static STATE: Mutex<Option<AllocState>> = Mutex::new(None);
// jmethodID -> "pkg.Class.method". Method IDs are stable for the process
// lifetime, so each frame resolves through JVMTI only once.
static METHOD_NAMES: Mutex<Option<std::collections::HashMap<usize, String>>> = Mutex::new(None);

/// Resolve one stack frame to "pkg.Class.method", memoized.
pub unsafe fn frame_name(jvmti: Jvmti, jni: *mut JNIEnv, method: jni_sys::jmethodID) -> String {
    let key = method as usize;
    {
        let Ok(guard) = METHOD_NAMES.lock() else {
            return String::new();
        };
        if let Some(cache) = guard.as_ref() {
            if let Some(name) = cache.get(&key) {
                return name.clone();
            }
        }
    }

    let mname = jvmti
        .get_method_name(method)
        .map(|(n, _sig)| n)
        .unwrap_or_else(|| "?".to_string());
    let cls = match jvmti.get_method_declaring_class(method) {
        Some(klass) => {
            let sig = jvmti.get_class_signature(klass);
            ((**jni).DeleteLocalRef.unwrap())(jni, klass);
            sig.map(|s| sig_to_readable(&s)).unwrap_or_else(|| "?".into())
        }
        None => "?".to_string(),
    };
    let full = format!("{}.{}", cls, mname);

    if let Ok(mut guard) = METHOD_NAMES.lock() {
        guard
            .get_or_insert_with(std::collections::HashMap::new)
            .insert(key, full.clone());
    }
    full
}

/// VMObjectAlloc handler — runs on whichever app thread is allocating.
/// Keep it cheap: atomic early-outs first, class-name resolution only for
/// sampled events, and only short critical sections on the ring lock.
pub unsafe extern "C" fn on_vm_object_alloc(
    jvmti_env: JvmtiEnvPtr,
    jni: *mut JNIEnv,
    thread: jobject,
    _object: jobject,
    object_klass: jclass,
    size: jlong,
) {
    // Per-thread allocation bytes for probes (probe.rs) — cheap thread-local
    // add, only while some probe asked for it.
    if crate::probe::ALLOC_COUNTING.load(Ordering::Relaxed) {
        crate::probe::note_alloc(size);
    }
    if !ACTIVE.load(Ordering::Relaxed) {
        return;
    }
    let n = SEEN.fetch_add(1, Ordering::Relaxed);
    let sample = SAMPLE.load(Ordering::Relaxed);
    if sample > 1 && n % sample != 0 {
        return;
    }

    let jvmti = Jvmti(jvmti_env);
    let Some(sig) = jvmti.get_class_signature(object_klass) else {
        return;
    };
    let cls = sig_to_readable(&sig);

    // Package filter before the (comparatively expensive) thread-name lookup.
    // Lock-free: this runs for every allocation in the process.
    let filter = FILTER.load(Ordering::Acquire);
    if !filter.is_null() && !(*filter).matches(&cls) {
        return;
    }

    let thread_name = jvmti.get_thread_name(jni, thread).unwrap_or_default();

    // Allocation-site capture: resolve the allocating call stack. Costly per
    // event (one GetStackTrace + cached frame resolution), so clients enable
    // it together with a class filter.
    let depth = STACK_DEPTH.load(Ordering::Relaxed);
    let mut stack = String::new();
    if depth > 0 {
        let methods = jvmti.get_stack_trace(thread, depth as usize);
        let mut frames: Vec<String> = Vec::with_capacity(methods.len());
        for m in methods {
            frames.push(frame_name(jvmti, jni, m));
        }
        stack = frames.join(";");
    }

    let Ok(mut guard) = STATE.lock() else { return };
    if let Some(st) = guard.as_mut() {
        if st.ring.len() >= RING_CAP {
            st.dropped += 1;
        } else {
            st.ring.push_back(AllocEvent {
                size,
                cls,
                thread: thread_name,
                stack,
            });
        }
    }
}

/// Read this process's Anonymous RSS + Swap and the device's total RAM,
/// all in kB: (rss_anon_kb, vm_swap_kb, mem_total_kb). Anon RSS + swap is
/// the memory-health number that matters for OOM kills — it's what the
/// process holds that can't be dropped/refetched like file-backed pages.
fn read_mem_stats() -> Option<(u64, u64, u64)> {
    fn field_kb(text: &str, key: &str) -> Option<u64> {
        text.lines()
            .find(|l| l.starts_with(key))?
            .split_whitespace()
            .nth(1)?
            .parse()
            .ok()
    }
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    let rss_anon = field_kb(&status, "RssAnon:")?;
    let vm_swap = field_kb(&status, "VmSwap:").unwrap_or(0);
    let meminfo = std::fs::read_to_string("/proc/meminfo").ok()?;
    let mem_total = field_kb(&meminfo, "MemTotal:")?;
    Some((rss_anon, vm_swap, mem_total))
}

/// The app's managed (ART) heap usage and ceiling in kB, via JNI:
/// (totalMemory() - freeMemory(), maxMemory()). maxMemory() is the
/// process's effective growth limit — dalvik.vm.heapgrowthlimit normally,
/// dalvik.vm.heapsize when the app manifest sets android:largeHeap —
/// i.e. the number OutOfMemoryError stacks quote as "growth limit".
/// Resolved per call (1/s — negligible); local refs are dropped so the
/// sampling loop never grows the ref table.
fn read_java_heap_kb() -> Option<(u64, u64)> {
    unsafe {
        let env = crate::get_jni_env();
        if env.is_null() {
            return None;
        }
        let runtime_class =
            ((**env).FindClass.unwrap())(env, b"java/lang/Runtime\0".as_ptr() as *const c_char);
        if runtime_class.is_null() {
            ((**env).ExceptionClear.unwrap())(env);
            return None;
        }
        let get_runtime = ((**env).GetStaticMethodID.unwrap())(
            env,
            runtime_class,
            b"getRuntime\0".as_ptr() as *const c_char,
            b"()Ljava/lang/Runtime;\0".as_ptr() as *const c_char,
        );
        let total_mid = ((**env).GetMethodID.unwrap())(
            env,
            runtime_class,
            b"totalMemory\0".as_ptr() as *const c_char,
            b"()J\0".as_ptr() as *const c_char,
        );
        let free_mid = ((**env).GetMethodID.unwrap())(
            env,
            runtime_class,
            b"freeMemory\0".as_ptr() as *const c_char,
            b"()J\0".as_ptr() as *const c_char,
        );
        let max_mid = ((**env).GetMethodID.unwrap())(
            env,
            runtime_class,
            b"maxMemory\0".as_ptr() as *const c_char,
            b"()J\0".as_ptr() as *const c_char,
        );
        if get_runtime.is_null() || total_mid.is_null() || free_mid.is_null() || max_mid.is_null() {
            ((**env).ExceptionClear.unwrap())(env);
            ((**env).DeleteLocalRef.unwrap())(env, runtime_class);
            return None;
        }
        let runtime = ((**env).CallStaticObjectMethod.unwrap())(env, runtime_class, get_runtime);
        if runtime.is_null() {
            ((**env).ExceptionClear.unwrap())(env);
            ((**env).DeleteLocalRef.unwrap())(env, runtime_class);
            return None;
        }
        let total = ((**env).CallLongMethod.unwrap())(env, runtime, total_mid);
        let free = ((**env).CallLongMethod.unwrap())(env, runtime, free_mid);
        let max = ((**env).CallLongMethod.unwrap())(env, runtime, max_mid);
        ((**env).DeleteLocalRef.unwrap())(env, runtime);
        ((**env).DeleteLocalRef.unwrap())(env, runtime_class);
        if ((**env).ExceptionCheck.unwrap())(env) != 0 {
            ((**env).ExceptionClear.unwrap())(env);
            return None;
        }
        Some((((total - free).max(0) as u64) / 1024, (max.max(0) as u64) / 1024))
    }
}

/// The app's native (malloc) heap usage in kB, from bionic's mallinfo —
/// the same source as android.os.Debug.getNativeHeapAllocatedSize().
fn read_native_heap_kb() -> u64 {
    #[cfg(any(target_os = "android", target_os = "linux"))]
    {
        let info = unsafe { libc::mallinfo() };
        info.uordblks as u64 / 1024
    }
    #[cfg(not(any(target_os = "android", target_os = "linux")))]
    {
        0
    }
}

/// Send a "MEM <rss_anon_kb> <swap_kb> <mem_total_kb> <java_heap_kb>
/// <native_heap_kb> <java_limit_kb>" status line. The extra fields are the
/// app's heap split (managed + malloc) and the managed heap's effective
/// growth limit; older clients ignore the extra tokens.
/// Returns false when the client is gone.
pub fn send_mem_line(fd: c_int) -> bool {
    match read_mem_stats() {
        Some((anon, swap, total)) => {
            let (java, java_limit) = read_java_heap_kb().unwrap_or((0, 0));
            let native = read_native_heap_kb();
            send_line(
                fd,
                &format!("MEM {} {} {} {} {} {}", anon, swap, total, java, native, java_limit),
            )
        }
        None => true, // /proc not readable — just skip the status line
    }
}

/// Drain buffered events to the client. Returns Some(written) or None when
/// the client is gone.
fn drain_ring(fd: c_int) -> Option<u64> {
    let batch: Vec<AllocEvent> = {
        let Ok(mut guard) = STATE.lock() else {
            return Some(0);
        };
        match guard.as_mut() {
            Some(st) => st.ring.drain(..).collect(),
            None => return Some(0),
        }
    };
    let mut written = 0u64;
    for ev in &batch {
        // Tabs/newlines can't appear in class names; thread names have any
        // control chars flattened to spaces to keep the line protocol intact.
        let thread = ev
            .thread
            .replace(['\t', '\n', '\r'], " ");
        let line = if ev.stack.is_empty() {
            format!("{}\t{}\t{}", ev.size, ev.cls, thread)
        } else {
            format!("{}\t{}\t{}\t{}", ev.size, ev.cls, thread, ev.stack)
        };
        if !send_line(fd, &line) {
            return None;
        }
        written += 1;
    }
    Some(written)
}

pub unsafe fn cmd_alloc_stream(jvmti: Jvmti, fd: c_int, args: &str) {
    let mut parts = args.split_whitespace();
    let sample = parts
        .next()
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(1)
        .max(1);
    // Filter spec: comma-separated FQCN prefixes; a leading '-' marks an
    // exclusion. E.g. "com.example,com.other,-com.example.metrics".
    // A lone "-" is a no-op placeholder (used when only depth is wanted).
    let filter_spec = parts.next().unwrap_or("").to_string();
    let stack_depth = parts
        .next()
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(0)
        .min(MAX_STACK_DEPTH as u64);
    let mut include: Vec<String> = Vec::new();
    let mut exclude: Vec<String> = Vec::new();
    for token in filter_spec.split(',').filter(|t| !t.is_empty()) {
        match token.strip_prefix('-') {
            Some(rest) if !rest.is_empty() => exclude.push(rest.to_string()),
            Some(_) => {}
            None => include.push(token.to_string()),
        }
    }

    if !jvmti
        .get_capabilities()
        .get(CAP_CAN_GENERATE_VM_OBJECT_ALLOC_EVENTS)
    {
        send_line(
            fd,
            "ERR can_generate_vm_object_alloc_events capability unavailable on this device",
        );
        return;
    }

    if ACTIVE.swap(true, Ordering::SeqCst) {
        send_line(fd, "ERR allocation stream already active");
        return;
    }

    SAMPLE.store(sample, Ordering::Relaxed);
    SEEN.store(0, Ordering::Relaxed);
    STACK_DEPTH.store(stack_depth, Ordering::Relaxed);
    FILTER.store(
        Box::into_raw(Box::new(Filter { include, exclude })),
        Ordering::Release,
    );
    if let Ok(mut guard) = STATE.lock() {
        *guard = Some(AllocState {
            ring: VecDeque::with_capacity(1024),
            dropped: 0,
        });
    }

    let err = jvmti.set_event_notification_mode(JVMTI_ENABLE, JVMTI_EVENT_VM_OBJECT_ALLOC);
    if err != JVMTI_ERROR_NONE {
        ACTIVE.store(false, Ordering::SeqCst);
        if let Ok(mut guard) = STATE.lock() {
            *guard = None;
        }
        send_line(fd, &format!("ERR SetEventNotificationMode: {}", err));
        return;
    }

    send_line(
        fd,
        &format!(
            "OK streaming sample={} filter={} stacks={}",
            sample,
            if filter_spec.is_empty() {
                "(none)"
            } else {
                &filter_spec
            },
            stack_depth,
        ),
    );
    crate::logi(&format!(
        "ALLOC_STREAM started (sample={}, filter='{}')",
        sample, filter_spec
    ));

    // Pump: drain the ring to the socket; between drains, poll the socket
    // for the ALLOC_STOP line (or EOF on client disconnect). Roughly once
    // a second, interleave a MEM status line (anon RSS + swap / total RAM).
    //
    // The mid-stream command read is NON-blocking: a blocking byte-wise read
    // here once parked this thread forever after a poll wake-up with no
    // usable data (observed as the agent never answering ALLOC_STOP). The
    // pump must never be able to block indefinitely on the client.
    let mut sent: u64 = 0;
    let mut client_gone = false;
    let mut stop_requested = false;
    let mut ticks: u32 = 0;
    let mut cmd_buf: Vec<u8> = Vec::new();
    if !send_mem_line(fd) {
        client_gone = true;
    }
    while !client_gone && !stop_requested {
        let mut pfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let pr = libc::poll(&mut pfd, 1, 100);
        if pr > 0 {
            if pfd.revents & (libc::POLLHUP | libc::POLLERR) != 0 {
                client_gone = true;
                break;
            }
            if pfd.revents & libc::POLLIN != 0 {
                let mut buf = [0u8; 256];
                let n = libc::recv(
                    fd,
                    buf.as_mut_ptr() as *mut std::os::raw::c_void,
                    buf.len(),
                    libc::MSG_DONTWAIT,
                );
                if n == 0 {
                    client_gone = true; // orderly shutdown from the client
                    break;
                }
                if n > 0 {
                    cmd_buf.extend_from_slice(&buf[..n as usize]);
                    if cmd_buf
                        .windows(b"ALLOC_STOP".len())
                        .any(|w| w == b"ALLOC_STOP")
                    {
                        stop_requested = true;
                    }
                    // Anything else mid-stream is a client bug; don't let
                    // garbage accumulate unboundedly.
                    if cmd_buf.len() > 4096 {
                        cmd_buf.clear();
                    }
                }
                // n < 0: EAGAIN/EINTR after a spurious wake-up — just loop.
            }
        }
        match drain_ring(fd) {
            Some(n) => sent += n,
            None => {
                client_gone = true;
                break;
            }
        }
        ticks += 1;
        if ticks % 10 == 0 && !send_mem_line(fd) {
            client_gone = true;
        }
        // Heartbeat so a wedged pump is diagnosable from logcat.
        if ticks % 300 == 0 {
            crate::logi(&format!(
                "ALLOC_STREAM pump alive (ticks={}, sent={}, seen={})",
                ticks,
                sent,
                SEEN.load(Ordering::Relaxed)
            ));
        }
    }

    // Stop events first so the ring quiesces, then flush what's left. Keep
    // the event on if a probe still counts allocation bytes.
    ACTIVE.store(false, Ordering::SeqCst);
    if !crate::probe::ALLOC_COUNTING.load(Ordering::SeqCst) {
        jvmti.set_event_notification_mode(JVMTI_DISABLE, JVMTI_EVENT_VM_OBJECT_ALLOC);
    }

    if !client_gone {
        if let Some(n) = drain_ring(fd) {
            sent += n;
        } else {
            client_gone = true;
        }
    }

    let dropped = {
        let mut guard = match STATE.lock() {
            Ok(g) => g,
            Err(e) => e.into_inner(),
        };
        let dropped = guard.as_ref().map_or(0, |st| st.dropped);
        *guard = None;
        dropped
    };
    let seen = SEEN.load(Ordering::Relaxed);

    if !client_gone {
        send_line(fd, &format!("END {} dropped={} seen={}", sent, dropped, seen));
    }
    crate::logi(&format!(
        "ALLOC_STREAM stopped (sent={}, dropped={}, seen={})",
        sent, dropped, seen
    ));
}
