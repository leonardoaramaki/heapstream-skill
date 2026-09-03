//! heapstream JVMTI agent — loaded into an Android app process to provide
//! fast, targeted heap inspection over a socket.
//!
//! Commands:
//!   PING                        -> PONG
//!   CAPS                        -> OK can_tag_objects=1 ...
//!   LIST_CLASSES [prefix]       -> multi-line class list, END
//!   INSTANCES <fqcn> [limit]    -> tagged instance rows, END
//!   FIELDS <tag>                -> field rows, END
//!   STRING <tag>                -> OK <string_value>
//!   METHODS <tag>               -> method rows, END
//!   INVOKE <tag> <method_name>  -> OK <value>
//!   CLASS_OF <tag>              -> OK <fqcn>
//!   RETAINERS <tag> [limit]     -> retainer rows (one heap walk), END
//!   STATICS <tag>               -> static-field rows of the tag's class, END
//!   ALLOC_STREAM <sample> [filter]
//!                               -> OK, then one row per sampled allocation
//!                                  (<size>\t<fqcn>\t<thread>) plus a
//!                                  "MEM <anon_rss_kb> <swap_kb> <total_kb>"
//!                                  status line ~1/s, until the client
//!                                  sends ALLOC_STOP; then END.
//!                                  filter = comma-separated FQCN prefixes,
//!                                  "-" prefix marks an exclusion.
//!   PROBE_ADD / PROBE_STREAM / PROBE_STOP / PROBE_LIST / PROBE_CLEAR /
//!   PROBE_DEOPT                 -> LSPlant-backed method probes; see probe.rs
//!   QUIT                        -> BYE
//!
//! Multi-line responses are terminated by a line containing just "END".
//! Error lines start with "ERR ".

mod alloc;
mod commands;
mod elf_sym;
mod jvmti;
mod probe;
mod pump;

use jni_sys::{jint, JNIEnv, JavaVM, JNI_ERR, JNI_OK, JNI_VERSION_1_6};
use std::ffi::CString;
use std::os::raw::{c_char, c_int, c_void};
use std::sync::atomic::AtomicI64;
use std::sync::OnceLock;

use jvmti::{
    jvmtiCapabilities, jvmtiEventCallbacks, Jvmti, JvmtiEnvPtr, CAP_CAN_GENERATE_VM_OBJECT_ALLOC_EVENTS,
    CAP_CAN_GET_SOURCE_FILE_NAME, CAP_CAN_TAG_OBJECTS, JVMTI_ERROR_NONE,
    JVMTI_THREAD_NORM_PRIORITY, JVMTI_VERSION_1_2,
};

const SOCKET_NAME: &str = "heapstream";

/// Monotonic tag counter — each tagged object gets a unique ID.
pub static NEXT_TAG: AtomicI64 = AtomicI64::new(1);

// ------------------------------------------------------------------
// Globals
// ------------------------------------------------------------------

struct Vm(*mut JavaVM);
unsafe impl Send for Vm {}
unsafe impl Sync for Vm {}

struct Globals {
    jvmti: Jvmti,
    jvm: Vm,
}

static GLOBALS: OnceLock<Globals> = OnceLock::new();

pub fn jvmti() -> Jvmti {
    GLOBALS.get().expect("agent not attached").jvmti
}

/// Get a JNIEnv for the current thread, attaching it if needed.
pub unsafe fn get_jni_env() -> *mut JNIEnv {
    let vm = GLOBALS.get().expect("agent not attached").jvm.0;
    let mut env: *mut c_void = std::ptr::null_mut();
    let rc = ((**vm).GetEnv.unwrap())(vm, &mut env, JNI_VERSION_1_6);
    if rc != JNI_OK {
        ((**vm).AttachCurrentThread.unwrap())(vm, &mut env, std::ptr::null_mut());
    }
    env as *mut JNIEnv
}

// ------------------------------------------------------------------
// Android logging
// ------------------------------------------------------------------

const ANDROID_LOG_INFO: c_int = 4;
const ANDROID_LOG_ERROR: c_int = 6;

#[cfg(target_os = "android")]
#[link(name = "log")]
extern "C" {
    fn __android_log_write(prio: c_int, tag: *const c_char, text: *const c_char) -> c_int;
}

/// Host builds (unit tests) have no liblog: print to stderr instead.
#[cfg(not(target_os = "android"))]
unsafe fn __android_log_write(prio: c_int, _tag: *const c_char, text: *const c_char) -> c_int {
    eprintln!("[heapstream:{}] {}", prio, std::ffi::CStr::from_ptr(text).to_string_lossy());
    0
}

fn log_at(prio: c_int, msg: &str) {
    static TAG: &[u8] = b"heapstream\0";
    if let Ok(text) = CString::new(msg.replace('\0', " ")) {
        unsafe {
            __android_log_write(prio, TAG.as_ptr() as *const c_char, text.as_ptr());
        }
    }
}

pub fn logi(msg: &str) {
    log_at(ANDROID_LOG_INFO, msg);
}

pub fn loge(msg: &str) {
    log_at(ANDROID_LOG_ERROR, msg);
}

// ------------------------------------------------------------------
// Socket I/O helpers
// ------------------------------------------------------------------

/// Read one \n-terminated line (CR stripped). Returns None on EOF/error.
pub fn read_line(fd: c_int) -> Option<String> {
    let mut buf: Vec<u8> = Vec::with_capacity(128);
    loop {
        let mut byte = 0u8;
        let n = unsafe { libc::read(fd, &mut byte as *mut u8 as *mut c_void, 1) };
        if n <= 0 {
            return None;
        }
        if byte == b'\n' {
            break;
        }
        if buf.len() < 4096 {
            buf.push(byte);
        }
    }
    if buf.last() == Some(&b'\r') {
        buf.pop();
    }
    Some(String::from_utf8_lossy(&buf).into_owned())
}

fn write_all(fd: c_int, mut data: &[u8]) -> bool {
    while !data.is_empty() {
        // MSG_NOSIGNAL: a vanished client must not SIGPIPE the app process.
        let n = unsafe {
            libc::send(
                fd,
                data.as_ptr() as *const c_void,
                data.len(),
                libc::MSG_NOSIGNAL,
            )
        };
        if n <= 0 {
            return false;
        }
        data = &data[n as usize..];
    }
    true
}

/// Send one line. Returns false if the client is gone.
pub fn send_line(fd: c_int, line: &str) -> bool {
    let mut buf = Vec::with_capacity(line.len() + 1);
    buf.extend_from_slice(line.as_bytes());
    buf.push(b'\n');
    write_all(fd, &buf)
}

// ------------------------------------------------------------------
// Command dispatch
// ------------------------------------------------------------------

unsafe fn handle_command(fd: c_int, cmd_line: &str) {
    let (cmd, args) = match cmd_line.find(' ') {
        Some(i) => (&cmd_line[..i], cmd_line[i + 1..].trim()),
        None => (cmd_line, ""),
    };

    let jvmti = jvmti();
    let jni = get_jni_env();

    // Bound the JNI local refs any single command can leak. LIST_CLASSES and
    // the INSTANCES fallback push their own wide frames internally.
    let framed = ((**jni).PushLocalFrame.unwrap())(jni, 512) == 0;
    if !framed {
        ((**jni).ExceptionClear.unwrap())(jni);
    }

    match cmd {
        "PING" => {
            send_line(fd, "PONG");
        }
        "CAPS" => commands::cmd_caps(jvmti, fd),
        "QUIT" => {
            send_line(fd, "BYE");
        }
        "LIST_CLASSES" => commands::cmd_list_classes(jvmti, jni, fd, args),
        "INSTANCES" => commands::cmd_instances(jvmti, jni, fd, args),
        "FIELDS" => commands::cmd_fields(jvmti, jni, fd, args),
        "STRING" => commands::cmd_string(jvmti, jni, fd, args),
        "METHODS" => commands::cmd_methods(jvmti, jni, fd, args),
        "INVOKE" => commands::cmd_invoke(jvmti, jni, fd, args),
        "CLASS_OF" => commands::cmd_class_of(jvmti, jni, fd, args),
        "RETAINERS" => commands::cmd_retainers(jvmti, fd, args),
        "STATICS" => commands::cmd_statics(jvmti, jni, fd, args),
        "ALLOC_STREAM" => alloc::cmd_alloc_stream(jvmti, fd, args),
        // A stray ALLOC_STOP outside a stream is harmless; ack it so a
        // recovering client doesn't desync.
        "ALLOC_STOP" => {
            send_line(fd, "END 0 dropped=0 seen=0");
        }
        "PROBE_ADD" => probe::cmd_probe_add(jvmti, jni, fd, args),
        "PROBE_STREAM" => probe::cmd_probe_stream(jvmti, jni, fd),
        // A stray PROBE_STOP outside a stream: ack so the client stays in sync.
        "PROBE_STOP" => {
            send_line(fd, "END 0 dropped=0 errors=0");
        }
        "PROBE_LIST" => probe::cmd_probe_list(fd),
        "PROBE_CLEAR" => probe::cmd_probe_clear(jvmti, jni, fd),
        "PROBE_DEOPT" => probe::cmd_probe_deopt(jvmti, jni, fd, args),
        _ => {
            send_line(fd, "ERR unknown command");
        }
    }

    if framed {
        ((**jni).PopLocalFrame.unwrap())(jni, std::ptr::null_mut());
    }
}

// ------------------------------------------------------------------
// Socket listener thread
// ------------------------------------------------------------------

unsafe extern "C" fn socket_listener(_jvmti: JvmtiEnvPtr, _jni: *mut JNIEnv, _arg: *mut c_void) {
    let server_fd = libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0);
    if server_fd < 0 {
        loge("socket() failed");
        return;
    }

    // Abstract-namespace unix socket: sun_path[0] == '\0'.
    let mut addr: libc::sockaddr_un = std::mem::zeroed();
    addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
    for (i, b) in SOCKET_NAME.bytes().enumerate() {
        addr.sun_path[i + 1] = b as c_char;
    }
    let addr_len = (std::mem::size_of::<libc::sa_family_t>() + 1 + SOCKET_NAME.len())
        as libc::socklen_t;

    if libc::bind(
        server_fd,
        &addr as *const libc::sockaddr_un as *const libc::sockaddr,
        addr_len,
    ) < 0
    {
        loge("bind() failed");
        libc::close(server_fd);
        return;
    }

    if libc::listen(server_fd, 1) < 0 {
        loge("listen() failed");
        libc::close(server_fd);
        return;
    }

    logi(&format!("Listening on abstract socket '{}'", SOCKET_NAME));

    loop {
        let client_fd = libc::accept(server_fd, std::ptr::null_mut(), std::ptr::null_mut());
        if client_fd < 0 {
            loge("accept() failed");
            continue;
        }

        logi("Client connected");

        while let Some(cmd) = read_line(client_fd) {
            if cmd.is_empty() {
                continue;
            }
            logi(&format!(">> {}", cmd));
            handle_command(client_fd, &cmd);
            if cmd.starts_with("QUIT") {
                break;
            }
        }

        libc::close(client_fd);
        // Probes never outlive their client: the app must run unmodified
        // the moment the CLI goes away.
        probe::on_client_gone(jvmti(), get_jni_env());
        logi("Client disconnected");
    }
}

// ------------------------------------------------------------------
// Agent entry point
// ------------------------------------------------------------------

/// # Safety
/// Called by ART with a valid JavaVM pointer on `am attach-agent`.
#[no_mangle]
pub unsafe extern "system" fn Agent_OnAttach(
    vm: *mut JavaVM,
    _options: *mut c_char,
    _reserved: *mut c_void,
) -> jint {
    logi("Agent attaching...");

    let mut env: *mut c_void = std::ptr::null_mut();
    let rc = ((**vm).GetEnv.unwrap())(vm, &mut env, JVMTI_VERSION_1_2);
    if rc != JNI_OK || env.is_null() {
        loge(&format!("GetEnv(JVMTI) failed: {}", rc));
        return rc;
    }
    let jvmti = Jvmti(env as JvmtiEnvPtr);

    let mut caps = jvmtiCapabilities::default();
    caps.set(CAP_CAN_TAG_OBJECTS);
    caps.set(CAP_CAN_GET_SOURCE_FILE_NAME);
    let err = jvmti.add_capabilities(&caps);
    if err != JVMTI_ERROR_NONE {
        loge(&format!("AddCapabilities failed: {} (non-fatal)", err));
    }

    // Allocation-event capability is requested separately so devices that
    // refuse it still get everything else. ALLOC_STREAM reports ERR when
    // it's missing.
    let mut alloc_caps = jvmtiCapabilities::default();
    alloc_caps.set(CAP_CAN_GENERATE_VM_OBJECT_ALLOC_EVENTS);
    let err = jvmti.add_capabilities(&alloc_caps);
    if err != JVMTI_ERROR_NONE {
        loge(&format!(
            "AddCapabilities(vm_object_alloc) failed: {} — ALLOC_STREAM unavailable",
            err
        ));
    }

    let mut callbacks = jvmtiEventCallbacks::default();
    callbacks.VMObjectAlloc = Some(alloc::on_vm_object_alloc);
    let err = jvmti.set_event_callbacks(&callbacks);
    if err != JVMTI_ERROR_NONE {
        loge(&format!("SetEventCallbacks failed: {} (non-fatal)", err));
    }

    if GLOBALS.set(Globals { jvmti, jvm: Vm(vm) }).is_err() {
        logi("Agent already attached — reusing existing listener");
        return JNI_OK;
    }

    let mut jni_raw: *mut c_void = std::ptr::null_mut();
    ((**vm).AttachCurrentThread.unwrap())(vm, &mut jni_raw, std::ptr::null_mut());
    let jni = jni_raw as *mut JNIEnv;
    if jni.is_null() {
        loge("AttachCurrentThread failed");
        return JNI_ERR;
    }

    // RunAgentThread needs a java.lang.Thread object to run on.
    let thread_class = ((**jni).FindClass.unwrap())(jni, b"java/lang/Thread\0".as_ptr() as *const c_char);
    if thread_class.is_null() {
        loge("FindClass(Thread) failed");
        return JNI_ERR;
    }
    let ctor = ((**jni).GetMethodID.unwrap())(
        jni,
        thread_class,
        b"<init>\0".as_ptr() as *const c_char,
        b"()V\0".as_ptr() as *const c_char,
    );
    let thread_obj = ((**jni).NewObject.unwrap())(jni, thread_class, ctor);
    if thread_obj.is_null() {
        loge("NewObject(Thread) failed");
        return JNI_ERR;
    }

    let err = jvmti.run_agent_thread(thread_obj, Some(socket_listener), JVMTI_THREAD_NORM_PRIORITY);
    if err != JVMTI_ERROR_NONE {
        loge(&format!("RunAgentThread failed: {}", err));
        return JNI_ERR;
    }

    logi("Agent attached — socket listener started");
    JNI_OK
}
