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
use crate::{commands::sig_to_readable, read_line, send_line};
use jni_sys::{jclass, jlong, jobject, JNIEnv};
use std::collections::VecDeque;
use std::os::raw::c_int;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex;

/// Max buffered events between drains (listener drains every ~100ms).
const RING_CAP: usize = 8192;

pub struct AllocEvent {
    pub size: jlong,
    pub cls: String,
    pub thread: String,
}

struct AllocState {
    include: Vec<String>, // keep classes matching ANY of these FQCN prefixes
    exclude: Vec<String>, // ...then drop classes matching any of these
    ring: VecDeque<AllocEvent>,
    dropped: u64,
}

impl AllocState {
    fn matches(&self, cls: &str) -> bool {
        if !self.include.is_empty() && !self.include.iter().any(|p| cls.starts_with(p.as_str())) {
            return false;
        }
        !self.exclude.iter().any(|p| cls.starts_with(p.as_str()))
    }
}

static ACTIVE: AtomicBool = AtomicBool::new(false);
static SAMPLE: AtomicU64 = AtomicU64::new(1);
static SEEN: AtomicU64 = AtomicU64::new(0);
static STATE: Mutex<Option<AllocState>> = Mutex::new(None);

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
    {
        let Ok(guard) = STATE.lock() else { return };
        match guard.as_ref() {
            Some(st) if st.matches(&cls) => {}
            _ => return,
        }
    }

    let thread_name = jvmti.get_thread_name(jni, thread).unwrap_or_default();

    let Ok(mut guard) = STATE.lock() else { return };
    if let Some(st) = guard.as_mut() {
        if st.ring.len() >= RING_CAP {
            st.dropped += 1;
        } else {
            st.ring.push_back(AllocEvent {
                size,
                cls,
                thread: thread_name,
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

/// Send a "MEM <rss_anon_kb> <swap_kb> <mem_total_kb>" status line.
/// Returns false when the client is gone.
fn send_mem_line(fd: c_int) -> bool {
    match read_mem_stats() {
        Some((anon, swap, total)) => {
            send_line(fd, &format!("MEM {} {} {}", anon, swap, total))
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
        if !send_line(fd, &format!("{}\t{}\t{}", ev.size, ev.cls, thread)) {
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
    let filter_spec = parts.next().unwrap_or("").to_string();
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
    if let Ok(mut guard) = STATE.lock() {
        *guard = Some(AllocState {
            include,
            exclude,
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
            "OK streaming sample={} filter={}",
            sample,
            if filter_spec.is_empty() {
                "(none)"
            } else {
                &filter_spec
            }
        ),
    );
    crate::logi(&format!(
        "ALLOC_STREAM started (sample={}, filter='{}')",
        sample, filter_spec
    ));

    // Pump: drain the ring to the socket; between drains, poll the socket
    // for the ALLOC_STOP line (or EOF on client disconnect). Roughly once
    // a second, interleave a MEM status line (anon RSS + swap / total RAM).
    let mut sent: u64 = 0;
    let mut client_gone = false;
    let mut ticks: u32 = 0;
    if !send_mem_line(fd) {
        client_gone = true;
    }
    while !client_gone {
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
                match read_line(fd) {
                    Some(line) if line.starts_with("ALLOC_STOP") => break,
                    Some(_) => {} // ignore anything else mid-stream
                    None => {
                        client_gone = true;
                        break;
                    }
                }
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
    }

    // Stop events first so the ring quiesces, then flush what's left.
    ACTIVE.store(false, Ordering::SeqCst);
    jvmti.set_event_notification_mode(JVMTI_DISABLE, JVMTI_EVENT_VM_OBJECT_ALLOC);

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
