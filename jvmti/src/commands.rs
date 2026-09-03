//! Socket command implementations. Wire formats are kept byte-compatible
//! with the original C agent so existing heapstream.py drivers keep working.

use crate::jvmti::*;
use crate::{send_line, NEXT_TAG};
use jni_sys::{jclass, jfieldID, jint, jlong, jmethodID, jobject, jstring, JNIEnv, JNI_TRUE};
use std::os::raw::{c_char, c_int, c_void};
use std::sync::atomic::Ordering;

const DEFAULT_LIMIT: i32 = 1000;
const MAX_STRING_LEN: usize = 512;
const ACC_STATIC: jint = 0x0008;

// ------------------------------------------------------------------
// Small helpers
// ------------------------------------------------------------------

/// "Lcom/example/Foo;" -> "com.example.Foo"; arrays and primitives as-is.
pub fn sig_to_readable(sig: &str) -> String {
    if let Some(inner) = sig.strip_prefix('L').and_then(|s| s.strip_suffix(';')) {
        inner.replace('/', ".")
    } else {
        sig.to_string()
    }
}

/// Field/return type signature -> human-readable type name.
fn format_field_type(sig: &str) -> String {
    match sig.as_bytes().first() {
        Some(b'L') => sig_to_readable(sig),
        Some(b'[') => sig.to_string(),
        Some(b'I') => "int".into(),
        Some(b'J') => "long".into(),
        Some(b'Z') => "boolean".into(),
        Some(b'B') => "byte".into(),
        Some(b'C') => "char".into(),
        Some(b'S') => "short".into(),
        Some(b'F') => "float".into(),
        Some(b'D') => "double".into(),
        _ => "?".into(),
    }
}

/// Escape control characters so the value stays a single protocol line.
fn escape(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('\n', "\\n")
        .replace('\r', "\\r")
        .replace('\t', "\\t")
}

/// Truncate to at most `max` bytes on a UTF-8 boundary.
fn truncate_utf8(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut end = max;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

fn send_fmt(fd: c_int, msg: String) {
    send_line(fd, &msg);
}

/// Get or assign a tag on an object. Returns the tag value.
pub unsafe fn ensure_tag(jvmti: Jvmti, obj: jobject) -> jlong {
    let mut tag = jvmti.get_tag(obj);
    if tag == 0 {
        tag = NEXT_TAG.fetch_add(1, Ordering::Relaxed);
        jvmti.set_tag(obj, tag);
    }
    tag
}

/// Resolve a tag back to a (JNI local ref) object. Sends ERR when missing.
unsafe fn lookup_tag(jvmti: Jvmti, fd: c_int, tag: jlong) -> Option<jobject> {
    match jvmti.get_objects_with_tags(&[tag]) {
        Ok((count, objects, out_tags)) => {
            let obj = if count > 0 { *objects } else { std::ptr::null_mut() };
            jvmti.deallocate_raw(objects);
            jvmti.deallocate_raw(out_tags);
            if obj.is_null() {
                send_fmt(fd, format!("ERR object not found for tag {}", tag));
                None
            } else {
                Some(obj)
            }
        }
        Err(_) => {
            send_fmt(fd, format!("ERR object not found for tag {}", tag));
            None
        }
    }
}

/// Copy a Java String's UTF-8 contents into a Rust String.
unsafe fn get_string(jni: *mut JNIEnv, s: jstring) -> Option<String> {
    let utf = ((**jni).GetStringUTFChars.unwrap())(jni, s, std::ptr::null_mut());
    if utf.is_null() {
        return None;
    }
    let out = std::ffi::CStr::from_ptr(utf).to_string_lossy().into_owned();
    ((**jni).ReleaseStringUTFChars.unwrap())(jni, s, utf);
    Some(out)
}

unsafe fn is_instance_of(jni: *mut JNIEnv, obj: jobject, class_name: &[u8]) -> bool {
    let klass = ((**jni).FindClass.unwrap())(jni, class_name.as_ptr() as *const c_char);
    if klass.is_null() {
        ((**jni).ExceptionClear.unwrap())(jni);
        return false;
    }
    let res = ((**jni).IsInstanceOf.unwrap())(jni, obj, klass) == JNI_TRUE;
    ((**jni).DeleteLocalRef.unwrap())(jni, klass);
    res
}

/// Check for a pending JNI exception. If found, send ERR and clear it.
/// Returns true if an exception was handled.
unsafe fn check_exception(jvmti: Jvmti, jni: *mut JNIEnv, fd: c_int) -> bool {
    let ex = ((**jni).ExceptionOccurred.unwrap())(jni);
    if ex.is_null() {
        return false;
    }
    ((**jni).ExceptionClear.unwrap())(jni);

    let throwable = ((**jni).FindClass.unwrap())(jni, b"java/lang/Throwable\0".as_ptr() as *const c_char);
    let get_message = ((**jni).GetMethodID.unwrap())(
        jni,
        throwable,
        b"getMessage\0".as_ptr() as *const c_char,
        b"()Ljava/lang/String;\0".as_ptr() as *const c_char,
    );
    let msg = ((**jni).CallObjectMethod.unwrap())(jni, ex, get_message) as jstring;
    ((**jni).ExceptionClear.unwrap())(jni); // in case getMessage itself threw

    if !msg.is_null() {
        match get_string(jni, msg) {
            Some(text) => send_fmt(fd, format!("ERR exception: {}", escape(&text))),
            None => {
                send_line(fd, "ERR exception (no message)");
            }
        }
        ((**jni).DeleteLocalRef.unwrap())(jni, msg);
    } else {
        let ex_class = ((**jni).GetObjectClass.unwrap())(jni, ex);
        match jvmti.get_class_signature(ex_class) {
            Some(sig) => send_fmt(fd, format!("ERR exception: {}", sig)),
            None => {
                send_line(fd, "ERR exception (unknown)");
            }
        }
        ((**jni).DeleteLocalRef.unwrap())(jni, ex_class);
    }

    ((**jni).DeleteLocalRef.unwrap())(jni, throwable);
    ((**jni).DeleteLocalRef.unwrap())(jni, ex);
    true
}

// ------------------------------------------------------------------
// CAPS
// ------------------------------------------------------------------

pub unsafe fn cmd_caps(jvmti: Jvmti, fd: c_int) {
    let caps = jvmti.get_capabilities();
    send_fmt(
        fd,
        format!(
            "OK can_tag_objects={} can_get_source_file_name={} can_generate_vm_object_alloc_events={}",
            caps.get(CAP_CAN_TAG_OBJECTS) as u8,
            caps.get(CAP_CAN_GET_SOURCE_FILE_NAME) as u8,
            caps.get(CAP_CAN_GENERATE_VM_OBJECT_ALLOC_EVENTS) as u8,
        ),
    );
}

// ------------------------------------------------------------------
// LIST_CLASSES [prefix]
// ------------------------------------------------------------------

pub unsafe fn cmd_list_classes(jvmti: Jvmti, jni: *mut JNIEnv, fd: c_int, args: &str) {
    let prefix = args.trim();

    // ART's GetLoadedClasses allocates a JNI local ref per class during
    // iteration. Real apps load 10-30k classes; the default local-frame
    // capacity (~512) overflows and ART calls Runtime::Abort, killing the
    // entire app process. Reserve a large frame to prevent the abort.
    if ((**jni).PushLocalFrame.unwrap())(jni, 65536) != 0 {
        ((**jni).ExceptionClear.unwrap())(jni);
        send_line(fd, "ERR PushLocalFrame failed");
        return;
    }

    let (count, classes) = match jvmti.get_loaded_classes() {
        Ok(v) => v,
        Err(e) => {
            send_fmt(fd, format!("ERR GetLoadedClasses: {}", e));
            ((**jni).PopLocalFrame.unwrap())(jni, std::ptr::null_mut());
            return;
        }
    };

    let mut sent = 0;
    for i in 0..count as isize {
        let klass = *classes.offset(i);
        let Some(sig) = jvmti.get_class_signature(klass) else {
            continue;
        };
        // Only plain object classes ("Lcom/example/Foo;"), like the C agent.
        if !sig.starts_with('L') {
            continue;
        }
        let name = sig_to_readable(&sig);
        if prefix.is_empty() || name.starts_with(prefix) {
            send_line(fd, &name);
            sent += 1;
        }
    }

    jvmti.deallocate_raw(classes);
    ((**jni).PopLocalFrame.unwrap())(jni, std::ptr::null_mut());
    send_fmt(fd, format!("END {}", sent));
}

// ------------------------------------------------------------------
// INSTANCES <fqcn> [limit]
// ------------------------------------------------------------------

struct InstancesCtx {
    fd: c_int,
    count: i32,
    total: i32,
    limit: i32,
    total_size: i64,
}

unsafe extern "C" fn instances_heap_cb(
    _class_tag: jlong,
    size: jlong,
    tag_ptr: *mut jlong,
    _length: jint,
    user_data: *mut c_void,
) -> jint {
    let ctx = &mut *(user_data as *mut InstancesCtx);

    ctx.total += 1;
    ctx.total_size += size;

    if ctx.count >= ctx.limit {
        // Keep counting but don't send or tag.
        return JVMTI_VISIT_OBJECTS;
    }

    if *tag_ptr == 0 {
        *tag_ptr = NEXT_TAG.fetch_add(1, Ordering::Relaxed);
    }

    send_line(ctx.fd, &format!("{} {}", *tag_ptr, size));
    ctx.count += 1;
    JVMTI_VISIT_OBJECTS
}

/// Resolve an FQCN to a jclass: FindClass first, then a loaded-classes scan
/// for classes FindClass can't see from the agent's class loader context.
pub unsafe fn find_class(jvmti: Jvmti, jni: *mut JNIEnv, fqcn: &str) -> jclass {
    let internal = fqcn.replace('.', "/");
    let Ok(c_internal) = std::ffi::CString::new(internal) else {
        return std::ptr::null_mut();
    };
    let klass = ((**jni).FindClass.unwrap())(jni, c_internal.as_ptr());
    if !klass.is_null() {
        return klass;
    }
    ((**jni).ExceptionClear.unwrap())(jni);

    // Fallback: scan loaded classes. Same JNI-local-ref-overflow risk as
    // cmd_list_classes; push a wide frame, then promote the single match
    // (if any) into the parent frame via PopLocalFrame's result argument.
    let wanted_sig = format!("L{};", fqcn.replace('.', "/"));
    if ((**jni).PushLocalFrame.unwrap())(jni, 65536) != 0 {
        ((**jni).ExceptionClear.unwrap())(jni);
        return std::ptr::null_mut();
    }
    let mut matched: jobject = std::ptr::null_mut();
    if let Ok((count, classes)) = jvmti.get_loaded_classes() {
        for i in 0..count as isize {
            let klass = *classes.offset(i);
            if let Some(sig) = jvmti.get_class_signature(klass) {
                if sig == wanted_sig {
                    matched = klass;
                    break;
                }
            }
        }
        jvmti.deallocate_raw(classes);
    }
    ((**jni).PopLocalFrame.unwrap())(jni, matched) as jclass
}

pub unsafe fn cmd_instances(jvmti: Jvmti, jni: *mut JNIEnv, fd: c_int, args: &str) {
    let mut parts = args.split_whitespace();
    let Some(fqcn) = parts.next() else {
        send_line(fd, "ERR usage: INSTANCES <fqcn> [limit]");
        return;
    };
    let limit = parts
        .next()
        .and_then(|s| s.parse::<i32>().ok())
        .unwrap_or(DEFAULT_LIMIT);

    let klass = find_class(jvmti, jni, fqcn);
    if klass.is_null() {
        send_fmt(fd, format!("ERR class not found: {}", fqcn));
        return;
    }

    let callbacks = jvmtiHeapCallbacks {
        heap_iteration_callback: Some(instances_heap_cb),
        ..Default::default()
    };
    let mut ctx = InstancesCtx {
        fd,
        count: 0,
        total: 0,
        limit,
        total_size: 0,
    };

    // klass restricts to exactly this class (no subclasses per JVMTI spec).
    let err = jvmti.iterate_through_heap(0, klass, &callbacks, &mut ctx as *mut _ as *mut c_void);
    if err != JVMTI_ERROR_NONE && ctx.count == 0 {
        send_fmt(fd, format!("ERR IterateThroughHeap: {}", err));
        return;
    }

    send_fmt(
        fd,
        format!(
            "END {} total={} total_bytes={}",
            ctx.count, ctx.total, ctx.total_size
        ),
    );
}

// ------------------------------------------------------------------
// FIELDS <tag> / STATICS <tag>
// ------------------------------------------------------------------

/// Render an object-reference value: tag it and, for Strings, inline a
/// preview. Deletes the ref before returning.
unsafe fn format_ref_value(jvmti: Jvmti, jni: *mut JNIEnv, r: jobject) -> String {
    if r.is_null() {
        return "null".to_string();
    }
    let ref_tag = ensure_tag(jvmti, r);
    let ref_class = ((**jni).GetObjectClass.unwrap())(jni, r);
    let ref_sig = jvmti.get_class_signature(ref_class);
    ((**jni).DeleteLocalRef.unwrap())(jni, ref_class);

    let out = if ref_sig.as_deref() == Some("Ljava/lang/String;") {
        match get_string(jni, r as jstring) {
            Some(s) if s.len() > MAX_STRING_LEN => {
                format!("tag={} \"{}...\"", ref_tag, escape(truncate_utf8(&s, 500)))
            }
            Some(s) => format!("tag={} \"{}\"", ref_tag, escape(&s)),
            None => format!("tag={}", ref_tag),
        }
    } else {
        format!("tag={}", ref_tag)
    };
    ((**jni).DeleteLocalRef.unwrap())(jni, r);
    out
}

/// Read one field (instance or static) and format its value.
unsafe fn read_field_value(
    jvmti: Jvmti,
    jni: *mut JNIEnv,
    target: jobject, // instance for non-static reads, jclass for static reads
    field: jfieldID,
    sig: &str,
    is_static: bool,
) -> String {
    let j = &**jni;
    let k = target as jclass;
    match sig.as_bytes().first() {
        Some(b'L') | Some(b'[') => {
            let r = if is_static {
                (j.GetStaticObjectField.unwrap())(jni, k, field)
            } else {
                (j.GetObjectField.unwrap())(jni, target, field)
            };
            format_ref_value(jvmti, jni, r)
        }
        Some(b'I') => format!(
            "{}",
            if is_static {
                (j.GetStaticIntField.unwrap())(jni, k, field)
            } else {
                (j.GetIntField.unwrap())(jni, target, field)
            }
        ),
        Some(b'J') => format!(
            "{}",
            if is_static {
                (j.GetStaticLongField.unwrap())(jni, k, field)
            } else {
                (j.GetLongField.unwrap())(jni, target, field)
            }
        ),
        Some(b'Z') => {
            let v = if is_static {
                (j.GetStaticBooleanField.unwrap())(jni, k, field)
            } else {
                (j.GetBooleanField.unwrap())(jni, target, field)
            };
            if v == JNI_TRUE { "true" } else { "false" }.to_string()
        }
        Some(b'B') => format!(
            "{}",
            if is_static {
                (j.GetStaticByteField.unwrap())(jni, k, field)
            } else {
                (j.GetByteField.unwrap())(jni, target, field)
            }
        ),
        Some(b'C') => {
            let v = if is_static {
                (j.GetStaticCharField.unwrap())(jni, k, field)
            } else {
                (j.GetCharField.unwrap())(jni, target, field)
            };
            format!("'{}'", char::from_u32(v as u32).unwrap_or('?'))
        }
        Some(b'S') => format!(
            "{}",
            if is_static {
                (j.GetStaticShortField.unwrap())(jni, k, field)
            } else {
                (j.GetShortField.unwrap())(jni, target, field)
            }
        ),
        Some(b'F') => {
            let v = if is_static {
                (j.GetStaticFloatField.unwrap())(jni, k, field)
            } else {
                (j.GetFloatField.unwrap())(jni, target, field)
            };
            format!("{}", v)
        }
        Some(b'D') => {
            let v = if is_static {
                (j.GetStaticDoubleField.unwrap())(jni, k, field)
            } else {
                (j.GetDoubleField.unwrap())(jni, target, field)
            };
            format!("{}", v)
        }
        _ => String::new(),
    }
}

pub unsafe fn cmd_fields(jvmti: Jvmti, jni: *mut JNIEnv, fd: c_int, args: &str) {
    let Some(tag) = args.split_whitespace().next().and_then(|s| s.parse::<jlong>().ok()) else {
        send_line(fd, "ERR usage: FIELDS <tag>");
        return;
    };
    if tag == 0 {
        send_line(fd, "ERR invalid tag");
        return;
    }
    let Some(obj) = lookup_tag(jvmti, fd, tag) else {
        return;
    };

    // Walk the class hierarchy to collect all instance fields.
    let mut field_count = 0;
    let mut klass = ((**jni).GetObjectClass.unwrap())(jni, obj);
    while !klass.is_null() {
        if let Ok((n, fields)) = jvmti.get_class_fields(klass) {
            for i in 0..n as isize {
                let field = *fields.offset(i);
                if jvmti.get_field_modifiers(klass, field) & ACC_STATIC != 0 {
                    continue;
                }
                let Some((name, sig)) = jvmti.get_field_name(klass, field) else {
                    continue;
                };
                let value = read_field_value(jvmti, jni, obj, field, &sig, false);
                send_fmt(
                    fd,
                    format!("{}\t{}\t{}", name, format_field_type(&sig), value),
                );
                field_count += 1;
            }
            jvmti.deallocate_raw(fields);
        }
        let super_class = ((**jni).GetSuperclass.unwrap())(jni, klass);
        ((**jni).DeleteLocalRef.unwrap())(jni, klass);
        klass = super_class;
    }

    send_fmt(fd, format!("END {}", field_count));
}

pub unsafe fn cmd_statics(jvmti: Jvmti, jni: *mut JNIEnv, fd: c_int, args: &str) {
    let Some(tag) = args.split_whitespace().next().and_then(|s| s.parse::<jlong>().ok()) else {
        send_line(fd, "ERR usage: STATICS <tag>");
        return;
    };
    if tag == 0 {
        send_line(fd, "ERR invalid tag");
        return;
    }
    let Some(obj) = lookup_tag(jvmti, fd, tag) else {
        return;
    };

    // The tag may refer to an instance (use its runtime class) or directly
    // to a java.lang.Class object (use it as-is) — lets callers introspect
    // Kotlin `object` singletons without resolving the Class tag separately.
    let klass = if is_instance_of(jni, obj, b"java/lang/Class\0") {
        obj as jclass
    } else {
        ((**jni).GetObjectClass.unwrap())(jni, obj)
    };

    let (n, fields) = match jvmti.get_class_fields(klass) {
        Ok(v) => v,
        Err(e) => {
            send_fmt(fd, format!("ERR GetClassFields: {}", e));
            return;
        }
    };

    let mut field_count = 0;
    for i in 0..n as isize {
        let field = *fields.offset(i);
        if jvmti.get_field_modifiers(klass, field) & ACC_STATIC == 0 {
            continue; // keep only statics
        }
        let Some((name, sig)) = jvmti.get_field_name(klass, field) else {
            continue;
        };
        let value = read_field_value(jvmti, jni, klass as jobject, field, &sig, true);
        send_fmt(
            fd,
            format!("{}\t{}\t{}", name, format_field_type(&sig), value),
        );
        field_count += 1;
    }
    jvmti.deallocate_raw(fields);

    send_fmt(fd, format!("END {}", field_count));
}

// ------------------------------------------------------------------
// STRING <tag>
// ------------------------------------------------------------------

pub unsafe fn cmd_string(jvmti: Jvmti, jni: *mut JNIEnv, fd: c_int, args: &str) {
    let Some(tag) = args.split_whitespace().next().and_then(|s| s.parse::<jlong>().ok()) else {
        send_line(fd, "ERR usage: STRING <tag>");
        return;
    };
    if tag == 0 {
        send_line(fd, "ERR invalid tag");
        return;
    }
    let Some(obj) = lookup_tag(jvmti, fd, tag) else {
        return;
    };

    if !is_instance_of(jni, obj, b"java/lang/String\0") {
        send_line(fd, "ERR object is not a java.lang.String");
        return;
    }

    match get_string(jni, obj as jstring) {
        Some(s) => send_fmt(fd, format!("OK {}", escape(&s))),
        None => {
            send_line(fd, "ERR GetStringUTFChars failed");
        }
    }
}

// ------------------------------------------------------------------
// METHODS <tag>
// ------------------------------------------------------------------

pub unsafe fn cmd_methods(jvmti: Jvmti, jni: *mut JNIEnv, fd: c_int, args: &str) {
    let Some(tag) = args.split_whitespace().next().and_then(|s| s.parse::<jlong>().ok()) else {
        send_line(fd, "ERR usage: METHODS <tag>");
        return;
    };
    if tag == 0 {
        send_line(fd, "ERR invalid tag");
        return;
    }
    let Some(obj) = lookup_tag(jvmti, fd, tag) else {
        return;
    };

    let mut method_count = 0;
    let mut klass = ((**jni).GetObjectClass.unwrap())(jni, obj);
    while !klass.is_null() {
        let class_name = jvmti
            .get_class_signature(klass)
            .map(|s| sig_to_readable(&s))
            .unwrap_or_else(|| "?".into());

        let Ok((n, methods)) = jvmti.get_class_methods(klass) else {
            ((**jni).DeleteLocalRef.unwrap())(jni, klass);
            break;
        };

        for i in 0..n as isize {
            let method = *methods.offset(i);
            let Some((name, sig)) = jvmti.get_method_name(method) else {
                continue;
            };
            // Skip constructors, static initializers, and static methods.
            if name.starts_with('<') {
                continue;
            }
            let modifiers = jvmti.get_method_modifiers(method);
            if modifiers & ACC_STATIC != 0 {
                continue;
            }
            send_fmt(
                fd,
                format!("{}\t{}\t0x{:04x}\t{}", name, sig, modifiers, class_name),
            );
            method_count += 1;
        }
        jvmti.deallocate_raw(methods);

        let super_class = ((**jni).GetSuperclass.unwrap())(jni, klass);
        ((**jni).DeleteLocalRef.unwrap())(jni, klass);
        klass = super_class;
    }

    send_fmt(fd, format!("END {}", method_count));
}

// ------------------------------------------------------------------
// INVOKE <tag> <method_name>
// ------------------------------------------------------------------

pub unsafe fn cmd_invoke(jvmti: Jvmti, jni: *mut JNIEnv, fd: c_int, args: &str) {
    let mut parts = args.split_whitespace();
    let (Some(tag), Some(method_name)) = (
        parts.next().and_then(|s| s.parse::<jlong>().ok()),
        parts.next(),
    ) else {
        send_line(fd, "ERR usage: INVOKE <tag> <method_name>");
        return;
    };
    if tag == 0 {
        send_line(fd, "ERR usage: INVOKE <tag> <method_name>");
        return;
    }
    let Some(obj) = lookup_tag(jvmti, fd, tag) else {
        return;
    };

    // Walk the class hierarchy for a no-arg method matching the name.
    let mut found: Option<(jmethodID, String)> = None;
    let mut klass = ((**jni).GetObjectClass.unwrap())(jni, obj);
    while !klass.is_null() && found.is_none() {
        if let Ok((n, methods)) = jvmti.get_class_methods(klass) {
            for i in 0..n as isize {
                let method = *methods.offset(i);
                if let Some((name, sig)) = jvmti.get_method_name(method) {
                    if name == method_name && sig.starts_with("()") {
                        found = Some((method, sig));
                        break;
                    }
                }
            }
            jvmti.deallocate_raw(methods);
        } else {
            break;
        }
        if found.is_none() {
            let super_class = ((**jni).GetSuperclass.unwrap())(jni, klass);
            ((**jni).DeleteLocalRef.unwrap())(jni, klass);
            klass = super_class;
        }
    }
    if !klass.is_null() {
        ((**jni).DeleteLocalRef.unwrap())(jni, klass);
    }

    let Some((method, sig)) = found else {
        send_fmt(fd, format!("ERR method not found: {}()", method_name));
        return;
    };

    // Dispatch on the return type (character after "()").
    let j = &**jni;
    match sig.as_bytes().get(2) {
        Some(b'Z') => {
            let v = (j.CallBooleanMethod.unwrap())(jni, obj, method);
            if check_exception(jvmti, jni, fd) {
                return;
            }
            send_fmt(fd, format!("OK {}", if v == JNI_TRUE { "true" } else { "false" }));
        }
        Some(b'I') => {
            let v = (j.CallIntMethod.unwrap())(jni, obj, method);
            if check_exception(jvmti, jni, fd) {
                return;
            }
            send_fmt(fd, format!("OK {}", v));
        }
        Some(b'J') => {
            let v = (j.CallLongMethod.unwrap())(jni, obj, method);
            if check_exception(jvmti, jni, fd) {
                return;
            }
            send_fmt(fd, format!("OK {}", v));
        }
        Some(b'F') => {
            let v = (j.CallFloatMethod.unwrap())(jni, obj, method);
            if check_exception(jvmti, jni, fd) {
                return;
            }
            send_fmt(fd, format!("OK {}", v));
        }
        Some(b'D') => {
            let v = (j.CallDoubleMethod.unwrap())(jni, obj, method);
            if check_exception(jvmti, jni, fd) {
                return;
            }
            send_fmt(fd, format!("OK {}", v));
        }
        Some(b'C') => {
            let v = (j.CallCharMethod.unwrap())(jni, obj, method);
            if check_exception(jvmti, jni, fd) {
                return;
            }
            send_fmt(fd, format!("OK '{}'", char::from_u32(v as u32).unwrap_or('?')));
        }
        Some(b'B') => {
            let v = (j.CallByteMethod.unwrap())(jni, obj, method);
            if check_exception(jvmti, jni, fd) {
                return;
            }
            send_fmt(fd, format!("OK {}", v));
        }
        Some(b'S') => {
            let v = (j.CallShortMethod.unwrap())(jni, obj, method);
            if check_exception(jvmti, jni, fd) {
                return;
            }
            send_fmt(fd, format!("OK {}", v));
        }
        Some(b'V') => {
            (j.CallVoidMethod.unwrap())(jni, obj, method);
            if check_exception(jvmti, jni, fd) {
                return;
            }
            send_line(fd, "OK void");
        }
        Some(b'L') | Some(b'[') => {
            let result = (j.CallObjectMethod.unwrap())(jni, obj, method);
            if check_exception(jvmti, jni, fd) {
                return;
            }
            if result.is_null() {
                send_line(fd, "OK null");
            } else if is_instance_of(jni, result, b"java/lang/String\0") {
                match get_string(jni, result as jstring) {
                    Some(s) => send_fmt(fd, format!("OK \"{}\"", escape(&s))),
                    None => {
                        let rtag = ensure_tag(jvmti, result);
                        send_fmt(fd, format!("OK tag={}", rtag));
                    }
                }
                ((**jni).DeleteLocalRef.unwrap())(jni, result);
            } else {
                let rtag = ensure_tag(jvmti, result);
                let rclass = ((**jni).GetObjectClass.unwrap())(jni, result);
                let rname = jvmti
                    .get_class_signature(rclass)
                    .map(|s| sig_to_readable(&s))
                    .unwrap_or_else(|| "?".into());
                ((**jni).DeleteLocalRef.unwrap())(jni, rclass);
                ((**jni).DeleteLocalRef.unwrap())(jni, result);
                send_fmt(fd, format!("OK tag={} {}", rtag, rname));
            }
        }
        _ => {
            send_fmt(fd, format!("ERR unsupported return type: {}", sig));
        }
    }
}

// ------------------------------------------------------------------
// CLASS_OF <tag>
// ------------------------------------------------------------------

pub unsafe fn cmd_class_of(jvmti: Jvmti, jni: *mut JNIEnv, fd: c_int, args: &str) {
    let Some(tag) = args.split_whitespace().next().and_then(|s| s.parse::<jlong>().ok()) else {
        send_line(fd, "ERR usage: CLASS_OF <tag>");
        return;
    };
    if tag == 0 {
        send_line(fd, "ERR invalid tag");
        return;
    }
    let Some(obj) = lookup_tag(jvmti, fd, tag) else {
        return;
    };

    let klass = ((**jni).GetObjectClass.unwrap())(jni, obj);
    match jvmti.get_class_signature(klass) {
        Some(sig) => send_fmt(fd, format!("OK {}", sig_to_readable(&sig))),
        None => {
            send_line(fd, "ERR failed to get class signature");
        }
    }
    ((**jni).DeleteLocalRef.unwrap())(jni, klass);
}

// ------------------------------------------------------------------
// RETAINERS <tag> [limit]
// ------------------------------------------------------------------

fn ref_kind_str(kind: jint) -> &'static str {
    match kind {
        JVMTI_HEAP_REFERENCE_FIELD => "FIELD",
        JVMTI_HEAP_REFERENCE_STATIC_FIELD => "STATIC_FIELD",
        JVMTI_HEAP_REFERENCE_ARRAY_ELEMENT => "ARRAY_ELEMENT",
        JVMTI_HEAP_REFERENCE_CLASS => "CLASS",
        JVMTI_HEAP_REFERENCE_CLASS_LOADER => "CLASS_LOADER",
        JVMTI_HEAP_REFERENCE_INTERFACE => "INTERFACE",
        JVMTI_HEAP_REFERENCE_SUPERCLASS => "SUPERCLASS",
        JVMTI_HEAP_REFERENCE_CONSTANT_POOL => "CONSTANT_POOL",
        JVMTI_HEAP_REFERENCE_SIGNERS => "SIGNERS",
        JVMTI_HEAP_REFERENCE_PROTECTION_DOMAIN => "PROTECTION_DOMAIN",
        JVMTI_HEAP_REFERENCE_JNI_GLOBAL => "ROOT_JNI_GLOBAL",
        JVMTI_HEAP_REFERENCE_SYSTEM_CLASS => "ROOT_SYSTEM_CLASS",
        JVMTI_HEAP_REFERENCE_MONITOR => "ROOT_MONITOR",
        JVMTI_HEAP_REFERENCE_STACK_LOCAL => "ROOT_STACK_LOCAL",
        JVMTI_HEAP_REFERENCE_JNI_LOCAL => "ROOT_JNI_LOCAL",
        JVMTI_HEAP_REFERENCE_THREAD => "ROOT_THREAD",
        JVMTI_HEAP_REFERENCE_OTHER => "ROOT_OTHER",
        _ => "UNKNOWN",
    }
}

struct RetainersCtx {
    fd: c_int,
    target_tag: jlong,
    count: i32,
    total: i32,
    limit: i32,
}

unsafe extern "C" fn retainers_ref_cb(
    reference_kind: jint,
    _reference_info: *const c_void,
    _class_tag: jlong,
    referrer_class_tag: jlong,
    _size: jlong,
    tag_ptr: *mut jlong,
    referrer_tag_ptr: *mut jlong,
    _length: jint,
    user_data: *mut c_void,
) -> jint {
    let ctx = &mut *(user_data as *mut RetainersCtx);

    // Only edges that point at our target.
    if tag_ptr.is_null() || *tag_ptr != ctx.target_tag {
        return JVMTI_VISIT_OBJECTS;
    }

    ctx.total += 1;
    if ctx.count >= ctx.limit {
        return JVMTI_VISIT_OBJECTS;
    }

    // Tag the referrer on the fly so the client can drill into it.
    // referrer_tag_ptr == NULL means the edge is a GC root (no parent).
    let mut rtag: jlong = 0;
    if !referrer_tag_ptr.is_null() {
        if *referrer_tag_ptr == 0 {
            *referrer_tag_ptr = NEXT_TAG.fetch_add(1, Ordering::Relaxed);
        }
        rtag = *referrer_tag_ptr;
    }

    send_line(
        ctx.fd,
        &format!(
            "{}\t{}\t{}",
            ref_kind_str(reference_kind),
            rtag,
            referrer_class_tag
        ),
    );
    ctx.count += 1;
    JVMTI_VISIT_OBJECTS
}

pub unsafe fn cmd_retainers(jvmti: Jvmti, fd: c_int, args: &str) {
    let mut parts = args.split_whitespace();
    let Some(tag) = parts.next().and_then(|s| s.parse::<jlong>().ok()) else {
        send_line(fd, "ERR usage: RETAINERS <tag> [limit]");
        return;
    };
    if tag == 0 {
        send_line(fd, "ERR usage: RETAINERS <tag> [limit]");
        return;
    }
    let limit = parts.next().and_then(|s| s.parse::<i32>().ok()).unwrap_or(100);

    // Verify the target is actually on the heap.
    if lookup_tag(jvmti, fd, tag).is_none() {
        return;
    }

    let callbacks = jvmtiHeapCallbacks {
        heap_reference_callback: Some(retainers_ref_cb),
        ..Default::default()
    };
    let mut ctx = RetainersCtx {
        fd,
        target_tag: tag,
        count: 0,
        total: 0,
        limit,
    };

    // heap_filter=0 (include all), start from GC roots.
    let err = jvmti.follow_references(0, &callbacks, &mut ctx as *mut _ as *mut c_void);
    if err != JVMTI_ERROR_NONE {
        send_fmt(fd, format!("ERR FollowReferences: {}", err));
        return;
    }

    send_fmt(fd, format!("END {} total={}", ctx.count, ctx.total));
}
