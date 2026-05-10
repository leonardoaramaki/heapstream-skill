/**
 * heapstream JVMTI agent — loaded into an Android app process to provide
 * fast, targeted heap inspection over a socket.
 *
 * Commands:
 *   PING                        -> PONG
 *   CAPS                        -> OK can_tag_objects=1 ...
 *   LIST_CLASSES [prefix]       -> multi-line class list, END
 *   INSTANCES <fqcn> [limit]    -> tagged instance rows, END
 *   FIELDS <tag>                -> field rows, END
 *   STRING <tag>                -> OK <string_value>
 *   METHODS <tag>               -> method rows, END
 *   INVOKE <tag> <method_name>  -> OK <value>
 *   CLASS_OF <tag>              -> OK <fqcn>
 *   RETAINERS <tag> [limit]     -> retainer rows (one heap walk), END
 *   STATICS <tag>               -> static-field rows of the tag's class, END
 *   QUIT                        -> BYE
 *
 * Multi-line responses are terminated by a line containing just "END".
 * Error lines start with "ERR ".
 */

#include "jvmti.h"
#include <jni.h>
#include <string.h>
#include <stdio.h>
#include <stdlib.h>
#include <unistd.h>
#include <errno.h>
#include <sys/socket.h>
#include <sys/un.h>
#include <stddef.h>
#include <inttypes.h>

#include <android/log.h>

#define TAG "heapstream"
#define LOGI(...) __android_log_print(ANDROID_LOG_INFO,  TAG, __VA_ARGS__)
#define LOGE(...) __android_log_print(ANDROID_LOG_ERROR, TAG, __VA_ARGS__)

#define SOCKET_NAME       "heapstream"
#define MAX_CMD_LEN       4096
#define MAX_RESP_LINE     4096
#define DEFAULT_LIMIT     1000
#define MAX_STRING_LEN    512

/* ------------------------------------------------------------------ */
/*  Globals                                                           */
/* ------------------------------------------------------------------ */

static jvmtiEnv *g_jvmti = NULL;
static JavaVM   *g_jvm   = NULL;

/* Monotonic tag counter — each tagged object gets a unique ID. */
static jlong g_next_tag = 1;

/* ------------------------------------------------------------------ */
/*  I/O helpers                                                       */
/* ------------------------------------------------------------------ */

static int read_line(int fd, char *buf, int max) {
    int pos = 0;
    while (pos < max - 1) {
        int n = read(fd, &buf[pos], 1);
        if (n <= 0) return -1;
        if (buf[pos] == '\n') break;
        pos++;
    }
    if (pos > 0 && buf[pos - 1] == '\r') pos--;
    buf[pos] = '\0';
    return pos;
}

static int write_all(int fd, const char *buf, int len) {
    int sent = 0;
    while (sent < len) {
        int n = write(fd, buf + sent, len - sent);
        if (n <= 0) return -1;
        sent += n;
    }
    return sent;
}

static void send_line(int fd, const char *line) {
    write_all(fd, line, strlen(line));
    write_all(fd, "\n", 1);
}

static void send_fmt(int fd, const char *fmt, ...) {
    char buf[MAX_RESP_LINE];
    va_list ap;
    va_start(ap, fmt);
    vsnprintf(buf, sizeof(buf), fmt, ap);
    va_end(ap);
    send_line(fd, buf);
}

/* ------------------------------------------------------------------ */
/*  JNI env helper — get a JNIEnv for the current thread              */
/* ------------------------------------------------------------------ */

static JNIEnv *get_jni_env(void) {
    JNIEnv *jni = NULL;
    jint rc = (*g_jvm)->GetEnv(g_jvm, (void **)&jni, JNI_VERSION_1_6);
    if (rc == JNI_EDETACHED) {
        (*g_jvm)->AttachCurrentThread(g_jvm, &jni, NULL);
    }
    return jni;
}

/* ------------------------------------------------------------------ */
/*  JVMTI helpers                                                     */
/* ------------------------------------------------------------------ */

/** Get or assign a tag on an object.  Returns the tag value. */
static jlong ensure_tag(jobject obj) {
    jlong tag = 0;
    (*g_jvmti)->GetTag(g_jvmti, obj, &tag);
    if (tag == 0) {
        tag = g_next_tag++;
        (*g_jvmti)->SetTag(g_jvmti, obj, tag);
    }
    return tag;
}

/** Check for pending JNI exception. If found, send ERR and clear it.
 *  Returns 1 if exception was handled, 0 if no exception. */
static int check_exception(JNIEnv *jni, int fd) {
    jthrowable ex = (*jni)->ExceptionOccurred(jni);
    if (ex == NULL) return 0;

    (*jni)->ExceptionClear(jni);

    jclass throwable_class = (*jni)->FindClass(jni, "java/lang/Throwable");
    jmethodID getMessage = (*jni)->GetMethodID(jni, throwable_class,
                                                "getMessage", "()Ljava/lang/String;");
    jstring msg = (jstring)(*jni)->CallObjectMethod(jni, ex, getMessage);
    (*jni)->ExceptionClear(jni);  /* in case getMessage itself threw */

    if (msg) {
        const char *utf = (*jni)->GetStringUTFChars(jni, msg, NULL);
        if (utf) {
            send_fmt(fd, "ERR exception: %s", utf);
            (*jni)->ReleaseStringUTFChars(jni, msg, utf);
        } else {
            send_line(fd, "ERR exception (no message)");
        }
        (*jni)->DeleteLocalRef(jni, msg);
    } else {
        jclass ex_class = (*jni)->GetObjectClass(jni, ex);
        char *ex_sig = NULL;
        (*g_jvmti)->GetClassSignature(g_jvmti, ex_class, &ex_sig, NULL);
        if (ex_sig) {
            send_fmt(fd, "ERR exception: %s", ex_sig);
            (*g_jvmti)->Deallocate(g_jvmti, (unsigned char *)ex_sig);
        } else {
            send_line(fd, "ERR exception (unknown)");
        }
        (*jni)->DeleteLocalRef(jni, ex_class);
    }

    (*jni)->DeleteLocalRef(jni, throwable_class);
    (*jni)->DeleteLocalRef(jni, ex);
    return 1;
}

/** Convert JNI class signature to readable form in-place.
 *  "Lcom/example/Foo;" -> "com.example.Foo"
 *  "[I" -> "[I" (left as-is for arrays) */
static void sig_to_readable(const char *sig, char *out, int out_len) {
    if (sig[0] == 'L') {
        int slen = strlen(sig);
        if (slen > 2 && sig[slen - 1] == ';') {
            strncpy(out, sig + 1, out_len - 1);
            out[out_len - 1] = '\0';
            int tlen = strlen(out);
            if (tlen > 0 && out[tlen - 1] == ';') out[tlen - 1] = '\0';
            for (char *p = out; *p; p++)
                if (*p == '/') *p = '.';
        } else {
            strncpy(out, sig, out_len);
            out[out_len - 1] = '\0';
        }
    } else {
        strncpy(out, sig, out_len);
        out[out_len - 1] = '\0';
    }
}

/* ------------------------------------------------------------------ */
/*  PING / CAPS / QUIT                                                */
/* ------------------------------------------------------------------ */

static void cmd_ping(int fd) {
    send_line(fd, "PONG");
}

static void cmd_caps(int fd) {
    jvmtiCapabilities caps;
    memset(&caps, 0, sizeof(caps));
    jvmtiError err = (*g_jvmti)->GetCapabilities(g_jvmti, &caps);
    if (err != JVMTI_ERROR_NONE) {
        send_fmt(fd, "ERR GetCapabilities: %d", err);
        return;
    }
    send_fmt(fd, "OK can_tag_objects=%d can_get_source_file_name=%d",
             caps.can_tag_objects, caps.can_get_source_file_name);
}

static void cmd_quit(int fd) {
    send_line(fd, "BYE");
}

/* ------------------------------------------------------------------ */
/*  LIST_CLASSES [prefix]                                             */
/*  Returns one line per loaded class: <fqcn>                         */
/* ------------------------------------------------------------------ */

static void cmd_list_classes(int fd, const char *args) {
    const char *prefix = NULL;
    int prefix_len = 0;
    if (args && args[0] != '\0') {
        prefix = args;
        prefix_len = strlen(prefix);
    }

    JNIEnv *jni = get_jni_env();

    /* ART's GetLoadedClasses allocates a JNI local ref per class during
     * iteration. Real apps load 10–30k classes; the default local-frame
     * capacity (~512) overflows and ART calls Runtime::Abort, killing the
     * entire app process. Reserve a large frame to prevent the abort.
     * Refs in this frame are released by PopLocalFrame below. */
    if ((*jni)->PushLocalFrame(jni, 65536) != 0) {
        (*jni)->ExceptionClear(jni);
        send_line(fd, "ERR PushLocalFrame failed");
        return;
    }

    jint class_count = 0;
    jclass *classes = NULL;
    jvmtiError err = (*g_jvmti)->GetLoadedClasses(g_jvmti, &class_count, &classes);
    if (err != JVMTI_ERROR_NONE) {
        send_fmt(fd, "ERR GetLoadedClasses: %d", err);
        (*jni)->PopLocalFrame(jni, NULL);
        return;
    }

    int sent = 0;

    for (int i = 0; i < class_count; i++) {
        char *sig = NULL;
        err = (*g_jvmti)->GetClassSignature(g_jvmti, classes[i], &sig, NULL);
        if (err != JVMTI_ERROR_NONE || sig == NULL) continue;

        /* Convert JNI signature "Lcom/example/Foo;" -> "com.example.Foo" */
        if (sig[0] == 'L') {
            int len = strlen(sig);
            /* Strip L prefix and ; suffix */
            if (len > 2 && sig[len - 1] == ';') {
                sig[len - 1] = '\0';
                char *name = sig + 1;
                /* Replace / with . */
                for (char *p = name; *p; p++) {
                    if (*p == '/') *p = '.';
                }
                if (prefix == NULL || strncmp(name, prefix, prefix_len) == 0) {
                    send_line(fd, name);
                    sent++;
                }
            }
        }
        (*g_jvmti)->Deallocate(g_jvmti, (unsigned char *)sig);
    }

    (*g_jvmti)->Deallocate(g_jvmti, (unsigned char *)classes);
    (*jni)->PopLocalFrame(jni, NULL);
    send_fmt(fd, "END %d", sent);
}

/* ------------------------------------------------------------------ */
/*  INSTANCES <fqcn> [limit]                                          */
/*  Returns: <tag> <size_bytes>  per instance, then END <count>       */
/* ------------------------------------------------------------------ */

/* Callback context for IterateThroughHeap */
typedef struct {
    int    fd;
    int    count;     /* instances sent to client */
    int    total;     /* total instances seen (including past limit) */
    int    limit;
    jlong  total_size;
} instances_ctx;

static jint JNICALL instances_heap_cb(jlong class_tag, jlong size,
                                       jlong *tag_ptr, jint length,
                                       void *user_data) {
    (void)class_tag; (void)length;
    instances_ctx *ctx = (instances_ctx *)user_data;

    ctx->total++;
    ctx->total_size += size;

    if (ctx->count >= ctx->limit) {
        /* Keep counting but don't send or tag */
        return JVMTI_VISIT_OBJECTS;
    }

    /* Assign a tag if not already tagged */
    if (*tag_ptr == 0) {
        *tag_ptr = g_next_tag++;
    }

    send_fmt(ctx->fd, "%" PRId64 " %" PRId64, (int64_t)*tag_ptr, (int64_t)size);
    ctx->count++;
    return JVMTI_VISIT_OBJECTS;
}

static void cmd_instances(int fd, const char *args) {
    if (!args || args[0] == '\0') {
        send_line(fd, "ERR usage: INSTANCES <fqcn> [limit]");
        return;
    }

    /* Parse "com.example.Foo 100" */
    char fqcn[1024];
    int limit = DEFAULT_LIMIT;
    if (sscanf(args, "%1023s %d", fqcn, &limit) < 1) {
        send_line(fd, "ERR usage: INSTANCES <fqcn> [limit]");
        return;
    }

    /* Convert dots to slashes for JNI signature */
    char jni_sig[1100];
    jni_sig[0] = 'L';
    int j = 1;
    for (int i = 0; fqcn[i] && j < (int)sizeof(jni_sig) - 2; i++) {
        jni_sig[j++] = (fqcn[i] == '.') ? '/' : fqcn[i];
    }
    jni_sig[j++] = ';';
    jni_sig[j] = '\0';

    JNIEnv *jni = get_jni_env();

    /* Find the class by converting fqcn to JNI internal form */
    char internal[1024];
    for (int i = 0; fqcn[i] && i < (int)sizeof(internal) - 1; i++) {
        internal[i] = (fqcn[i] == '.') ? '/' : fqcn[i];
        internal[i + 1] = '\0';
    }
    jclass klass = (*jni)->FindClass(jni, internal);
    if (klass == NULL) {
        /* FindClass can fail for non-system classes — fall back to loaded classes search.
         * Same JNI-local-ref-overflow risk as cmd_list_classes; push a wide frame to
         * absorb the per-class refs ART allocates during iteration, then promote the
         * single match (if any) into the parent frame via PopLocalFrame's result arg. */
        (*jni)->ExceptionClear(jni);

        if ((*jni)->PushLocalFrame(jni, 65536) == 0) {
            jint class_count = 0;
            jclass *classes = NULL;
            jclass match = NULL;
            (*g_jvmti)->GetLoadedClasses(g_jvmti, &class_count, &classes);
            for (int i = 0; i < class_count; i++) {
                char *sig = NULL;
                (*g_jvmti)->GetClassSignature(g_jvmti, classes[i], &sig, NULL);
                if (sig && strcmp(sig, jni_sig) == 0) {
                    match = classes[i];
                    (*g_jvmti)->Deallocate(g_jvmti, (unsigned char *)sig);
                    break;
                }
                if (sig) (*g_jvmti)->Deallocate(g_jvmti, (unsigned char *)sig);
            }
            (*g_jvmti)->Deallocate(g_jvmti, (unsigned char *)classes);
            klass = (jclass)(*jni)->PopLocalFrame(jni, match);
        } else {
            (*jni)->ExceptionClear(jni);
        }
    }

    if (klass == NULL) {
        send_fmt(fd, "ERR class not found: %s", fqcn);
        return;
    }

    jvmtiHeapCallbacks callbacks;
    memset(&callbacks, 0, sizeof(callbacks));
    callbacks.heap_iteration_callback = instances_heap_cb;

    instances_ctx ctx = { .fd = fd, .count = 0, .total = 0,
                          .limit = limit, .total_size = 0 };

    /* klass restricts to exactly this class (no subclasses per JVMTI spec).
       heap_filter=0: no additional filtering needed. */
    jvmtiError err = (*g_jvmti)->IterateThroughHeap(
        g_jvmti, 0, klass, &callbacks, &ctx);
    if (err != JVMTI_ERROR_NONE && ctx.count == 0) {
        send_fmt(fd, "ERR IterateThroughHeap: %d", err);
        return;
    }

    /* END line includes: returned count, total on heap, total bytes */
    send_fmt(fd, "END %d total=%d total_bytes=%" PRId64,
             ctx.count, ctx.total, (int64_t)ctx.total_size);
}

/* ------------------------------------------------------------------ */
/*  FIELDS <tag>                                                      */
/*  Returns: <name> <type_sig> <value_str>  per field, then END       */
/* ------------------------------------------------------------------ */

static void cmd_fields(int fd, const char *args) {
    if (!args || args[0] == '\0') {
        send_line(fd, "ERR usage: FIELDS <tag>");
        return;
    }

    jlong target_tag = 0;
    if (sscanf(args, "%" SCNd64, &target_tag) != 1 || target_tag == 0) {
        send_line(fd, "ERR invalid tag");
        return;
    }

    /* Retrieve the object by its tag */
    jint count = 0;
    jobject *objects = NULL;
    jlong *tags = NULL;
    jvmtiError err = (*g_jvmti)->GetObjectsWithTags(
        g_jvmti, 1, &target_tag, &count, &objects, &tags);
    if (err != JVMTI_ERROR_NONE || count == 0) {
        send_fmt(fd, "ERR object not found for tag %" PRId64, (int64_t)target_tag);
        if (objects) (*g_jvmti)->Deallocate(g_jvmti, (unsigned char *)objects);
        if (tags)    (*g_jvmti)->Deallocate(g_jvmti, (unsigned char *)tags);
        return;
    }

    jobject obj = objects[0];
    JNIEnv *jni = get_jni_env();

    /* Walk the class hierarchy to collect all fields */
    jclass klass = (*jni)->GetObjectClass(jni, obj);
    int field_count = 0;

    while (klass != NULL) {
        jint n_fields = 0;
        jfieldID *fields = NULL;
        err = (*g_jvmti)->GetClassFields(g_jvmti, klass, &n_fields, &fields);
        if (err != JVMTI_ERROR_NONE) break;

        for (int i = 0; i < n_fields; i++) {
            /* Skip static fields */
            jint modifiers = 0;
            (*g_jvmti)->GetFieldModifiers(g_jvmti, klass, fields[i], &modifiers);
            if (modifiers & 0x0008) continue;  /* ACC_STATIC */

            char *name = NULL;
            char *sig = NULL;
            (*g_jvmti)->GetFieldName(g_jvmti, klass, fields[i], &name, &sig, NULL);
            if (!name || !sig) {
                if (name) (*g_jvmti)->Deallocate(g_jvmti, (unsigned char *)name);
                if (sig)  (*g_jvmti)->Deallocate(g_jvmti, (unsigned char *)sig);
                continue;
            }

            char val_buf[MAX_RESP_LINE];
            val_buf[0] = '\0';

            if (sig[0] == 'L' || sig[0] == '[') {
                /* Object / array reference */
                jobject ref = (*jni)->GetObjectField(jni, obj, fields[i]);
                if (ref == NULL) {
                    snprintf(val_buf, sizeof(val_buf), "null");
                } else {
                    jlong ref_tag = ensure_tag(ref);
                    /* Try to get a short string preview for the value */
                    jclass ref_class = (*jni)->GetObjectClass(jni, ref);
                    char *ref_sig = NULL;
                    (*g_jvmti)->GetClassSignature(g_jvmti, ref_class, &ref_sig, NULL);

                    if (ref_sig && strcmp(ref_sig, "Ljava/lang/String;") == 0) {
                        const char *utf = (*jni)->GetStringUTFChars(jni, (jstring)ref, NULL);
                        if (utf) {
                            int slen = strlen(utf);
                            if (slen > MAX_STRING_LEN) {
                                snprintf(val_buf, sizeof(val_buf),
                                         "tag=%" PRId64 " \"%.500s...\"",
                                         (int64_t)ref_tag, utf);
                            } else {
                                snprintf(val_buf, sizeof(val_buf),
                                         "tag=%" PRId64 " \"%s\"",
                                         (int64_t)ref_tag, utf);
                            }
                            (*jni)->ReleaseStringUTFChars(jni, (jstring)ref, utf);
                        } else {
                            snprintf(val_buf, sizeof(val_buf),
                                     "tag=%" PRId64, (int64_t)ref_tag);
                        }
                    } else {
                        snprintf(val_buf, sizeof(val_buf),
                                 "tag=%" PRId64, (int64_t)ref_tag);
                    }
                    if (ref_sig) (*g_jvmti)->Deallocate(g_jvmti, (unsigned char *)ref_sig);
                    (*jni)->DeleteLocalRef(jni, ref_class);
                    (*jni)->DeleteLocalRef(jni, ref);
                }
            } else if (sig[0] == 'I') {
                jint v = (*jni)->GetIntField(jni, obj, fields[i]);
                snprintf(val_buf, sizeof(val_buf), "%d", v);
            } else if (sig[0] == 'J') {
                jlong v = (*jni)->GetLongField(jni, obj, fields[i]);
                snprintf(val_buf, sizeof(val_buf), "%" PRId64, (int64_t)v);
            } else if (sig[0] == 'Z') {
                jboolean v = (*jni)->GetBooleanField(jni, obj, fields[i]);
                snprintf(val_buf, sizeof(val_buf), "%s", v ? "true" : "false");
            } else if (sig[0] == 'B') {
                jbyte v = (*jni)->GetByteField(jni, obj, fields[i]);
                snprintf(val_buf, sizeof(val_buf), "%d", v);
            } else if (sig[0] == 'C') {
                jchar v = (*jni)->GetCharField(jni, obj, fields[i]);
                snprintf(val_buf, sizeof(val_buf), "'%c'", (char)v);
            } else if (sig[0] == 'S') {
                jshort v = (*jni)->GetShortField(jni, obj, fields[i]);
                snprintf(val_buf, sizeof(val_buf), "%d", v);
            } else if (sig[0] == 'F') {
                jfloat v = (*jni)->GetFloatField(jni, obj, fields[i]);
                snprintf(val_buf, sizeof(val_buf), "%g", v);
            } else if (sig[0] == 'D') {
                jdouble v = (*jni)->GetDoubleField(jni, obj, fields[i]);
                snprintf(val_buf, sizeof(val_buf), "%g", v);
            }

            /* Convert field type sig to readable form for the response */
            char type_readable[256];
            if (sig[0] == 'L') {
                /* Lcom/example/Foo; -> com.example.Foo */
                int slen = strlen(sig);
                if (slen > 2) {
                    strncpy(type_readable, sig + 1, sizeof(type_readable) - 1);
                    type_readable[sizeof(type_readable) - 1] = '\0';
                    int tlen = strlen(type_readable);
                    if (tlen > 0 && type_readable[tlen - 1] == ';')
                        type_readable[tlen - 1] = '\0';
                    for (char *p = type_readable; *p; p++)
                        if (*p == '/') *p = '.';
                } else {
                    strncpy(type_readable, sig, sizeof(type_readable));
                }
            } else if (sig[0] == '[') {
                strncpy(type_readable, sig, sizeof(type_readable));
                type_readable[sizeof(type_readable) - 1] = '\0';
            } else {
                /* Primitive: I->int, J->long, etc. */
                const char *prim = "?";
                switch (sig[0]) {
                    case 'I': prim = "int"; break;
                    case 'J': prim = "long"; break;
                    case 'Z': prim = "boolean"; break;
                    case 'B': prim = "byte"; break;
                    case 'C': prim = "char"; break;
                    case 'S': prim = "short"; break;
                    case 'F': prim = "float"; break;
                    case 'D': prim = "double"; break;
                }
                strncpy(type_readable, prim, sizeof(type_readable));
            }

            send_fmt(fd, "%s\t%s\t%s", name, type_readable, val_buf);
            field_count++;

            (*g_jvmti)->Deallocate(g_jvmti, (unsigned char *)name);
            (*g_jvmti)->Deallocate(g_jvmti, (unsigned char *)sig);
        }

        if (fields) (*g_jvmti)->Deallocate(g_jvmti, (unsigned char *)fields);

        /* Walk up to superclass */
        jclass super = (*jni)->GetSuperclass(jni, klass);
        (*jni)->DeleteLocalRef(jni, klass);
        klass = super;
    }

    (*g_jvmti)->Deallocate(g_jvmti, (unsigned char *)objects);
    (*g_jvmti)->Deallocate(g_jvmti, (unsigned char *)tags);

    send_fmt(fd, "END %d", field_count);
}

/* ------------------------------------------------------------------ */
/*  STRING <tag>                                                      */
/*  Shortcut to resolve a String object's value.                      */
/*  Returns: OK <value>   or   ERR ...                                */
/* ------------------------------------------------------------------ */

static void cmd_string(int fd, const char *args) {
    if (!args || args[0] == '\0') {
        send_line(fd, "ERR usage: STRING <tag>");
        return;
    }

    jlong target_tag = 0;
    if (sscanf(args, "%" SCNd64, &target_tag) != 1 || target_tag == 0) {
        send_line(fd, "ERR invalid tag");
        return;
    }

    jint count = 0;
    jobject *objects = NULL;
    jlong *tags_out = NULL;
    jvmtiError err = (*g_jvmti)->GetObjectsWithTags(
        g_jvmti, 1, &target_tag, &count, &objects, &tags_out);
    if (err != JVMTI_ERROR_NONE || count == 0) {
        send_fmt(fd, "ERR object not found for tag %" PRId64, (int64_t)target_tag);
        if (objects)  (*g_jvmti)->Deallocate(g_jvmti, (unsigned char *)objects);
        if (tags_out) (*g_jvmti)->Deallocate(g_jvmti, (unsigned char *)tags_out);
        return;
    }

    jobject obj = objects[0];
    JNIEnv *jni = get_jni_env();

    /* Verify it's a String */
    jclass str_class = (*jni)->FindClass(jni, "java/lang/String");
    if (!(*jni)->IsInstanceOf(jni, obj, str_class)) {
        send_line(fd, "ERR object is not a java.lang.String");
        (*jni)->DeleteLocalRef(jni, str_class);
        (*g_jvmti)->Deallocate(g_jvmti, (unsigned char *)objects);
        (*g_jvmti)->Deallocate(g_jvmti, (unsigned char *)tags_out);
        return;
    }
    (*jni)->DeleteLocalRef(jni, str_class);

    const char *utf = (*jni)->GetStringUTFChars(jni, (jstring)obj, NULL);
    if (utf) {
        /* Escape newlines in the value to keep it single-line */
        char escaped[MAX_RESP_LINE];
        int ei = 0;
        for (int i = 0; utf[i] && ei < (int)sizeof(escaped) - 4; i++) {
            if (utf[i] == '\n') {
                escaped[ei++] = '\\'; escaped[ei++] = 'n';
            } else if (utf[i] == '\r') {
                escaped[ei++] = '\\'; escaped[ei++] = 'r';
            } else if (utf[i] == '\t') {
                escaped[ei++] = '\\'; escaped[ei++] = 't';
            } else {
                escaped[ei++] = utf[i];
            }
        }
        escaped[ei] = '\0';

        send_fmt(fd, "OK %s", escaped);
        (*jni)->ReleaseStringUTFChars(jni, (jstring)obj, utf);
    } else {
        send_line(fd, "ERR GetStringUTFChars failed");
    }

    (*g_jvmti)->Deallocate(g_jvmti, (unsigned char *)objects);
    (*g_jvmti)->Deallocate(g_jvmti, (unsigned char *)tags_out);
}

/* ------------------------------------------------------------------ */
/*  METHODS <tag>                                                     */
/*  Returns: <name>\t<sig>\t<modifiers_hex>\t<declaring_class>        */
/* ------------------------------------------------------------------ */

static void cmd_methods(int fd, const char *args) {
    if (!args || args[0] == '\0') {
        send_line(fd, "ERR usage: METHODS <tag>");
        return;
    }

    jlong target_tag = 0;
    if (sscanf(args, "%" SCNd64, &target_tag) != 1 || target_tag == 0) {
        send_line(fd, "ERR invalid tag");
        return;
    }

    jint count = 0;
    jobject *objects = NULL;
    jlong *tags_out = NULL;
    jvmtiError err = (*g_jvmti)->GetObjectsWithTags(
        g_jvmti, 1, &target_tag, &count, &objects, &tags_out);
    if (err != JVMTI_ERROR_NONE || count == 0) {
        send_fmt(fd, "ERR object not found for tag %" PRId64, (int64_t)target_tag);
        if (objects)  (*g_jvmti)->Deallocate(g_jvmti, (unsigned char *)objects);
        if (tags_out) (*g_jvmti)->Deallocate(g_jvmti, (unsigned char *)tags_out);
        return;
    }

    jobject obj = objects[0];
    JNIEnv *jni = get_jni_env();
    jclass klass = (*jni)->GetObjectClass(jni, obj);
    int method_count = 0;

    while (klass != NULL) {
        /* Get declaring class name for this level */
        char *class_sig = NULL;
        (*g_jvmti)->GetClassSignature(g_jvmti, klass, &class_sig, NULL);
        char class_name[512] = "?";
        if (class_sig) {
            sig_to_readable(class_sig, class_name, sizeof(class_name));
            (*g_jvmti)->Deallocate(g_jvmti, (unsigned char *)class_sig);
        }

        jint n_methods = 0;
        jmethodID *methods = NULL;
        err = (*g_jvmti)->GetClassMethods(g_jvmti, klass, &n_methods, &methods);
        if (err != JVMTI_ERROR_NONE) break;

        for (int i = 0; i < n_methods; i++) {
            char *mname = NULL;
            char *msig = NULL;
            (*g_jvmti)->GetMethodName(g_jvmti, methods[i], &mname, &msig, NULL);
            if (!mname || !msig) {
                if (mname) (*g_jvmti)->Deallocate(g_jvmti, (unsigned char *)mname);
                if (msig)  (*g_jvmti)->Deallocate(g_jvmti, (unsigned char *)msig);
                continue;
            }

            /* Skip constructors and static initializers */
            if (mname[0] == '<') {
                (*g_jvmti)->Deallocate(g_jvmti, (unsigned char *)mname);
                (*g_jvmti)->Deallocate(g_jvmti, (unsigned char *)msig);
                continue;
            }

            jint modifiers = 0;
            (*g_jvmti)->GetMethodModifiers(g_jvmti, methods[i], &modifiers);

            /* Skip static methods */
            if (modifiers & 0x0008) {
                (*g_jvmti)->Deallocate(g_jvmti, (unsigned char *)mname);
                (*g_jvmti)->Deallocate(g_jvmti, (unsigned char *)msig);
                continue;
            }

            send_fmt(fd, "%s\t%s\t0x%04x\t%s", mname, msig, modifiers, class_name);
            method_count++;

            (*g_jvmti)->Deallocate(g_jvmti, (unsigned char *)mname);
            (*g_jvmti)->Deallocate(g_jvmti, (unsigned char *)msig);
        }

        if (methods) (*g_jvmti)->Deallocate(g_jvmti, (unsigned char *)methods);

        jclass super = (*jni)->GetSuperclass(jni, klass);
        (*jni)->DeleteLocalRef(jni, klass);
        klass = super;
    }

    (*g_jvmti)->Deallocate(g_jvmti, (unsigned char *)objects);
    (*g_jvmti)->Deallocate(g_jvmti, (unsigned char *)tags_out);
    send_fmt(fd, "END %d", method_count);
}

/* ------------------------------------------------------------------ */
/*  INVOKE <tag> <method_name>                                        */
/*  Call a no-arg method on a tagged object.                          */
/*  Returns: OK <value>  or  ERR <message>                            */
/* ------------------------------------------------------------------ */

static void cmd_invoke(int fd, const char *args) {
    if (!args || args[0] == '\0') {
        send_line(fd, "ERR usage: INVOKE <tag> <method_name>");
        return;
    }

    jlong target_tag = 0;
    char method_name[256];
    if (sscanf(args, "%" SCNd64 " %255s", &target_tag, method_name) < 2
        || target_tag == 0) {
        send_line(fd, "ERR usage: INVOKE <tag> <method_name>");
        return;
    }

    jint count = 0;
    jobject *objects = NULL;
    jlong *tags_out = NULL;
    jvmtiError err = (*g_jvmti)->GetObjectsWithTags(
        g_jvmti, 1, &target_tag, &count, &objects, &tags_out);
    if (err != JVMTI_ERROR_NONE || count == 0) {
        send_fmt(fd, "ERR object not found for tag %" PRId64, (int64_t)target_tag);
        if (objects)  (*g_jvmti)->Deallocate(g_jvmti, (unsigned char *)objects);
        if (tags_out) (*g_jvmti)->Deallocate(g_jvmti, (unsigned char *)tags_out);
        return;
    }

    jobject obj = objects[0];
    JNIEnv *jni = get_jni_env();

    /* Walk the class hierarchy to find a no-arg method matching the name */
    jclass klass = (*jni)->GetObjectClass(jni, obj);
    jmethodID found_method = NULL;
    char found_sig[512] = {0};

    while (klass != NULL && found_method == NULL) {
        jint n_methods = 0;
        jmethodID *methods = NULL;
        err = (*g_jvmti)->GetClassMethods(g_jvmti, klass, &n_methods, &methods);
        if (err != JVMTI_ERROR_NONE) break;

        for (int i = 0; i < n_methods; i++) {
            char *mname = NULL;
            char *msig = NULL;
            (*g_jvmti)->GetMethodName(g_jvmti, methods[i], &mname, &msig, NULL);
            if (mname && msig
                && strcmp(mname, method_name) == 0
                && msig[0] == '(' && msig[1] == ')') {
                /* No-arg method matched */
                found_method = methods[i];
                strncpy(found_sig, msig, sizeof(found_sig) - 1);
            }
            if (mname) (*g_jvmti)->Deallocate(g_jvmti, (unsigned char *)mname);
            if (msig)  (*g_jvmti)->Deallocate(g_jvmti, (unsigned char *)msig);
            if (found_method) break;
        }
        (*g_jvmti)->Deallocate(g_jvmti, (unsigned char *)methods);

        if (found_method == NULL) {
            jclass super = (*jni)->GetSuperclass(jni, klass);
            (*jni)->DeleteLocalRef(jni, klass);
            klass = super;
        }
    }

    if (found_method == NULL) {
        send_fmt(fd, "ERR method not found: %s()", method_name);
        if (klass) (*jni)->DeleteLocalRef(jni, klass);
        (*g_jvmti)->Deallocate(g_jvmti, (unsigned char *)objects);
        (*g_jvmti)->Deallocate(g_jvmti, (unsigned char *)tags_out);
        return;
    }

    /* Dispatch based on return type (character after "()") */
    char ret_type = found_sig[2];

    switch (ret_type) {
    case 'Z': {
        jboolean v = (*jni)->CallBooleanMethod(jni, obj, found_method);
        if (check_exception(jni, fd)) break;
        send_fmt(fd, "OK %s", v ? "true" : "false");
        break;
    }
    case 'I': {
        jint v = (*jni)->CallIntMethod(jni, obj, found_method);
        if (check_exception(jni, fd)) break;
        send_fmt(fd, "OK %d", v);
        break;
    }
    case 'J': {
        jlong v = (*jni)->CallLongMethod(jni, obj, found_method);
        if (check_exception(jni, fd)) break;
        send_fmt(fd, "OK %" PRId64, (int64_t)v);
        break;
    }
    case 'F': {
        jfloat v = (*jni)->CallFloatMethod(jni, obj, found_method);
        if (check_exception(jni, fd)) break;
        send_fmt(fd, "OK %g", (double)v);
        break;
    }
    case 'D': {
        jdouble v = (*jni)->CallDoubleMethod(jni, obj, found_method);
        if (check_exception(jni, fd)) break;
        send_fmt(fd, "OK %g", v);
        break;
    }
    case 'C': {
        jchar v = (*jni)->CallCharMethod(jni, obj, found_method);
        if (check_exception(jni, fd)) break;
        send_fmt(fd, "OK '%c'", (char)v);
        break;
    }
    case 'B': {
        jbyte v = (*jni)->CallByteMethod(jni, obj, found_method);
        if (check_exception(jni, fd)) break;
        send_fmt(fd, "OK %d", v);
        break;
    }
    case 'S': {
        jshort v = (*jni)->CallShortMethod(jni, obj, found_method);
        if (check_exception(jni, fd)) break;
        send_fmt(fd, "OK %d", v);
        break;
    }
    case 'V': {
        (*jni)->CallVoidMethod(jni, obj, found_method);
        if (check_exception(jni, fd)) break;
        send_line(fd, "OK void");
        break;
    }
    case 'L':
    case '[': {
        jobject result = (*jni)->CallObjectMethod(jni, obj, found_method);
        if (check_exception(jni, fd)) break;
        if (result == NULL) {
            send_line(fd, "OK null");
        } else {
            jclass str_class = (*jni)->FindClass(jni, "java/lang/String");
            if ((*jni)->IsInstanceOf(jni, result, str_class)) {
                const char *utf = (*jni)->GetStringUTFChars(jni, (jstring)result, NULL);
                if (utf) {
                    char escaped[MAX_RESP_LINE];
                    int ei = 0;
                    for (int i = 0; utf[i] && ei < (int)sizeof(escaped) - 4; i++) {
                        if (utf[i] == '\n')      { escaped[ei++] = '\\'; escaped[ei++] = 'n'; }
                        else if (utf[i] == '\r')  { escaped[ei++] = '\\'; escaped[ei++] = 'r'; }
                        else if (utf[i] == '\t')  { escaped[ei++] = '\\'; escaped[ei++] = 't'; }
                        else                      { escaped[ei++] = utf[i]; }
                    }
                    escaped[ei] = '\0';
                    send_fmt(fd, "OK \"%s\"", escaped);
                    (*jni)->ReleaseStringUTFChars(jni, (jstring)result, utf);
                } else {
                    jlong rtag = ensure_tag(result);
                    send_fmt(fd, "OK tag=%" PRId64, (int64_t)rtag);
                }
            } else {
                jlong rtag = ensure_tag(result);
                jclass rclass = (*jni)->GetObjectClass(jni, result);
                char *rsig = NULL;
                (*g_jvmti)->GetClassSignature(g_jvmti, rclass, &rsig, NULL);
                char rname[512] = "?";
                if (rsig) {
                    sig_to_readable(rsig, rname, sizeof(rname));
                    (*g_jvmti)->Deallocate(g_jvmti, (unsigned char *)rsig);
                }
                send_fmt(fd, "OK tag=%" PRId64 " %s", (int64_t)rtag, rname);
                (*jni)->DeleteLocalRef(jni, rclass);
            }
            (*jni)->DeleteLocalRef(jni, str_class);
            (*jni)->DeleteLocalRef(jni, result);
        }
        break;
    }
    default:
        send_fmt(fd, "ERR unsupported return type: %s", found_sig);
        break;
    }

    if (klass) (*jni)->DeleteLocalRef(jni, klass);
    (*g_jvmti)->Deallocate(g_jvmti, (unsigned char *)objects);
    (*g_jvmti)->Deallocate(g_jvmti, (unsigned char *)tags_out);
}

/* ------------------------------------------------------------------ */
/*  STATICS <tag>                                                     */
/*  Read static fields of the class of a tagged object. The tag may   */
/*  refer to either:                                                  */
/*    - an instance (we use its runtime class), or                    */
/*    - a java.lang.Class object (we use it directly).                */
/*  This lets callers introspect Kotlin `object` singletons without   */
/*  needing to resolve the Class tag separately.                      */
/*  Format mirrors FIELDS: <name>\t<type>\t<value>, terminated END N. */
/* ------------------------------------------------------------------ */

static void format_field_type(const char *sig, char *out, int out_len) {
    if (sig[0] == 'L') {
        int slen = strlen(sig);
        if (slen > 2 && sig[slen - 1] == ';') {
            strncpy(out, sig + 1, out_len - 1);
            out[out_len - 1] = '\0';
            int tlen = strlen(out);
            if (tlen > 0 && out[tlen - 1] == ';') out[tlen - 1] = '\0';
            for (char *p = out; *p; p++)
                if (*p == '/') *p = '.';
        } else {
            strncpy(out, sig, out_len);
            out[out_len - 1] = '\0';
        }
    } else if (sig[0] == '[') {
        strncpy(out, sig, out_len);
        out[out_len - 1] = '\0';
    } else {
        const char *prim = "?";
        switch (sig[0]) {
            case 'I': prim = "int"; break;
            case 'J': prim = "long"; break;
            case 'Z': prim = "boolean"; break;
            case 'B': prim = "byte"; break;
            case 'C': prim = "char"; break;
            case 'S': prim = "short"; break;
            case 'F': prim = "float"; break;
            case 'D': prim = "double"; break;
        }
        strncpy(out, prim, out_len);
        out[out_len - 1] = '\0';
    }
}

static void cmd_statics(int fd, const char *args) {
    if (!args || args[0] == '\0') {
        send_line(fd, "ERR usage: STATICS <tag>");
        return;
    }

    jlong target_tag = 0;
    if (sscanf(args, "%" SCNd64, &target_tag) != 1 || target_tag == 0) {
        send_line(fd, "ERR invalid tag");
        return;
    }

    jint count = 0;
    jobject *objects = NULL;
    jlong *tags_out = NULL;
    jvmtiError err = (*g_jvmti)->GetObjectsWithTags(
        g_jvmti, 1, &target_tag, &count, &objects, &tags_out);
    if (err != JVMTI_ERROR_NONE || count == 0) {
        send_fmt(fd, "ERR object not found for tag %" PRId64, (int64_t)target_tag);
        if (objects)  (*g_jvmti)->Deallocate(g_jvmti, (unsigned char *)objects);
        if (tags_out) (*g_jvmti)->Deallocate(g_jvmti, (unsigned char *)tags_out);
        return;
    }

    jobject obj = objects[0];
    JNIEnv *jni = get_jni_env();

    /* Resolve the target class: if `obj` IS a Class, use it directly;
     * otherwise use its runtime class. */
    jclass class_class = (*jni)->FindClass(jni, "java/lang/Class");
    jclass klass;
    int klass_is_obj = 0;
    if ((*jni)->IsInstanceOf(jni, obj, class_class)) {
        klass = (jclass)obj;
        klass_is_obj = 1;
    } else {
        klass = (*jni)->GetObjectClass(jni, obj);
    }
    (*jni)->DeleteLocalRef(jni, class_class);

    jint n_fields = 0;
    jfieldID *fields = NULL;
    err = (*g_jvmti)->GetClassFields(g_jvmti, klass, &n_fields, &fields);
    if (err != JVMTI_ERROR_NONE) {
        send_fmt(fd, "ERR GetClassFields: %d", err);
        if (!klass_is_obj) (*jni)->DeleteLocalRef(jni, klass);
        (*g_jvmti)->Deallocate(g_jvmti, (unsigned char *)objects);
        (*g_jvmti)->Deallocate(g_jvmti, (unsigned char *)tags_out);
        return;
    }

    int field_count = 0;
    for (int i = 0; i < n_fields; i++) {
        jint modifiers = 0;
        (*g_jvmti)->GetFieldModifiers(g_jvmti, klass, fields[i], &modifiers);
        if (!(modifiers & 0x0008)) continue;  /* keep only ACC_STATIC */

        char *name = NULL;
        char *sig = NULL;
        (*g_jvmti)->GetFieldName(g_jvmti, klass, fields[i], &name, &sig, NULL);
        if (!name || !sig) {
            if (name) (*g_jvmti)->Deallocate(g_jvmti, (unsigned char *)name);
            if (sig)  (*g_jvmti)->Deallocate(g_jvmti, (unsigned char *)sig);
            continue;
        }

        char val_buf[MAX_RESP_LINE];
        val_buf[0] = '\0';

        if (sig[0] == 'L' || sig[0] == '[') {
            jobject ref = (*jni)->GetStaticObjectField(jni, klass, fields[i]);
            if (ref == NULL) {
                snprintf(val_buf, sizeof(val_buf), "null");
            } else {
                jlong ref_tag = ensure_tag(ref);
                jclass ref_class = (*jni)->GetObjectClass(jni, ref);
                char *ref_sig = NULL;
                (*g_jvmti)->GetClassSignature(g_jvmti, ref_class, &ref_sig, NULL);

                if (ref_sig && strcmp(ref_sig, "Ljava/lang/String;") == 0) {
                    const char *utf = (*jni)->GetStringUTFChars(jni, (jstring)ref, NULL);
                    if (utf) {
                        int slen = strlen(utf);
                        if (slen > MAX_STRING_LEN) {
                            snprintf(val_buf, sizeof(val_buf),
                                     "tag=%" PRId64 " \"%.500s...\"",
                                     (int64_t)ref_tag, utf);
                        } else {
                            snprintf(val_buf, sizeof(val_buf),
                                     "tag=%" PRId64 " \"%s\"",
                                     (int64_t)ref_tag, utf);
                        }
                        (*jni)->ReleaseStringUTFChars(jni, (jstring)ref, utf);
                    } else {
                        snprintf(val_buf, sizeof(val_buf),
                                 "tag=%" PRId64, (int64_t)ref_tag);
                    }
                } else {
                    snprintf(val_buf, sizeof(val_buf),
                             "tag=%" PRId64, (int64_t)ref_tag);
                }
                if (ref_sig) (*g_jvmti)->Deallocate(g_jvmti, (unsigned char *)ref_sig);
                (*jni)->DeleteLocalRef(jni, ref_class);
                (*jni)->DeleteLocalRef(jni, ref);
            }
        } else if (sig[0] == 'I') {
            jint v = (*jni)->GetStaticIntField(jni, klass, fields[i]);
            snprintf(val_buf, sizeof(val_buf), "%d", v);
        } else if (sig[0] == 'J') {
            jlong v = (*jni)->GetStaticLongField(jni, klass, fields[i]);
            snprintf(val_buf, sizeof(val_buf), "%" PRId64, (int64_t)v);
        } else if (sig[0] == 'Z') {
            jboolean v = (*jni)->GetStaticBooleanField(jni, klass, fields[i]);
            snprintf(val_buf, sizeof(val_buf), "%s", v ? "true" : "false");
        } else if (sig[0] == 'B') {
            jbyte v = (*jni)->GetStaticByteField(jni, klass, fields[i]);
            snprintf(val_buf, sizeof(val_buf), "%d", v);
        } else if (sig[0] == 'C') {
            jchar v = (*jni)->GetStaticCharField(jni, klass, fields[i]);
            snprintf(val_buf, sizeof(val_buf), "'%c'", (char)v);
        } else if (sig[0] == 'S') {
            jshort v = (*jni)->GetStaticShortField(jni, klass, fields[i]);
            snprintf(val_buf, sizeof(val_buf), "%d", v);
        } else if (sig[0] == 'F') {
            jfloat v = (*jni)->GetStaticFloatField(jni, klass, fields[i]);
            snprintf(val_buf, sizeof(val_buf), "%g", v);
        } else if (sig[0] == 'D') {
            jdouble v = (*jni)->GetStaticDoubleField(jni, klass, fields[i]);
            snprintf(val_buf, sizeof(val_buf), "%g", v);
        }

        char type_readable[256];
        format_field_type(sig, type_readable, sizeof(type_readable));

        send_fmt(fd, "%s\t%s\t%s", name, type_readable, val_buf);
        field_count++;

        (*g_jvmti)->Deallocate(g_jvmti, (unsigned char *)name);
        (*g_jvmti)->Deallocate(g_jvmti, (unsigned char *)sig);
    }

    if (fields) (*g_jvmti)->Deallocate(g_jvmti, (unsigned char *)fields);
    if (!klass_is_obj) (*jni)->DeleteLocalRef(jni, klass);
    (*g_jvmti)->Deallocate(g_jvmti, (unsigned char *)objects);
    (*g_jvmti)->Deallocate(g_jvmti, (unsigned char *)tags_out);

    send_fmt(fd, "END %d", field_count);
}

/* ------------------------------------------------------------------ */
/*  CLASS_OF <tag>                                                    */
/*  Returns: OK <fqcn>  or  ERR ...                                   */
/* ------------------------------------------------------------------ */

static void cmd_class_of(int fd, const char *args) {
    if (!args || args[0] == '\0') {
        send_line(fd, "ERR usage: CLASS_OF <tag>");
        return;
    }

    jlong target_tag = 0;
    if (sscanf(args, "%" SCNd64, &target_tag) != 1 || target_tag == 0) {
        send_line(fd, "ERR invalid tag");
        return;
    }

    jint count = 0;
    jobject *objects = NULL;
    jlong *tags_out = NULL;
    jvmtiError err = (*g_jvmti)->GetObjectsWithTags(
        g_jvmti, 1, &target_tag, &count, &objects, &tags_out);
    if (err != JVMTI_ERROR_NONE || count == 0) {
        send_fmt(fd, "ERR object not found for tag %" PRId64, (int64_t)target_tag);
        if (objects)  (*g_jvmti)->Deallocate(g_jvmti, (unsigned char *)objects);
        if (tags_out) (*g_jvmti)->Deallocate(g_jvmti, (unsigned char *)tags_out);
        return;
    }

    JNIEnv *jni = get_jni_env();
    jclass klass = (*jni)->GetObjectClass(jni, objects[0]);
    char *sig = NULL;
    (*g_jvmti)->GetClassSignature(g_jvmti, klass, &sig, NULL);

    if (sig) {
        char readable[1024];
        sig_to_readable(sig, readable, sizeof(readable));
        send_fmt(fd, "OK %s", readable);
        (*g_jvmti)->Deallocate(g_jvmti, (unsigned char *)sig);
    } else {
        send_line(fd, "ERR failed to get class signature");
    }

    (*jni)->DeleteLocalRef(jni, klass);
    (*g_jvmti)->Deallocate(g_jvmti, (unsigned char *)objects);
    (*g_jvmti)->Deallocate(g_jvmti, (unsigned char *)tags_out);
}

/* ------------------------------------------------------------------ */
/*  RETAINERS <tag> [limit]                                           */
/*  Walks the reachable heap once via FollowReferences and emits one  */
/*  line per inbound edge to the target object:                       */
/*      <kind>\t<referrer_tag>\t<referrer_class_tag>                  */
/*  referrer_tag=0 means the edge is a GC root (no parent object).    */
/*  Untagged referrer objects are tagged on the fly so the client can */
/*  follow up with FIELDS / CLASS_OF.                                 */
/* ------------------------------------------------------------------ */

static const char *ref_kind_str(jvmtiHeapReferenceKind k) {
    switch (k) {
        case JVMTI_HEAP_REFERENCE_FIELD:             return "FIELD";
        case JVMTI_HEAP_REFERENCE_STATIC_FIELD:      return "STATIC_FIELD";
        case JVMTI_HEAP_REFERENCE_ARRAY_ELEMENT:     return "ARRAY_ELEMENT";
        case JVMTI_HEAP_REFERENCE_CLASS:             return "CLASS";
        case JVMTI_HEAP_REFERENCE_CLASS_LOADER:      return "CLASS_LOADER";
        case JVMTI_HEAP_REFERENCE_INTERFACE:         return "INTERFACE";
        case JVMTI_HEAP_REFERENCE_SUPERCLASS:        return "SUPERCLASS";
        case JVMTI_HEAP_REFERENCE_CONSTANT_POOL:     return "CONSTANT_POOL";
        case JVMTI_HEAP_REFERENCE_SIGNERS:           return "SIGNERS";
        case JVMTI_HEAP_REFERENCE_PROTECTION_DOMAIN: return "PROTECTION_DOMAIN";
        case JVMTI_HEAP_REFERENCE_JNI_GLOBAL:        return "ROOT_JNI_GLOBAL";
        case JVMTI_HEAP_REFERENCE_SYSTEM_CLASS:      return "ROOT_SYSTEM_CLASS";
        case JVMTI_HEAP_REFERENCE_MONITOR:           return "ROOT_MONITOR";
        case JVMTI_HEAP_REFERENCE_STACK_LOCAL:       return "ROOT_STACK_LOCAL";
        case JVMTI_HEAP_REFERENCE_JNI_LOCAL:         return "ROOT_JNI_LOCAL";
        case JVMTI_HEAP_REFERENCE_THREAD:            return "ROOT_THREAD";
        case JVMTI_HEAP_REFERENCE_OTHER:             return "ROOT_OTHER";
        default:                                     return "UNKNOWN";
    }
}

typedef struct {
    int   fd;
    jlong target_tag;
    int   count;       /* sent to client */
    int   total;       /* total found (incl. past limit) */
    int   limit;
} retainers_ctx;

static jint JNICALL retainers_ref_cb(
    jvmtiHeapReferenceKind ref_kind,
    const jvmtiHeapReferenceInfo *info,
    jlong class_tag, jlong referrer_class_tag,
    jlong size,
    jlong *tag_ptr, jlong *referrer_tag_ptr,
    jint length, void *user_data) {

    (void)info; (void)class_tag; (void)size; (void)length;
    retainers_ctx *ctx = (retainers_ctx *)user_data;

    /* Only edges that point at our target. */
    if (tag_ptr == NULL || *tag_ptr != ctx->target_tag) {
        return JVMTI_VISIT_OBJECTS;
    }

    ctx->total++;
    if (ctx->count >= ctx->limit) return JVMTI_VISIT_OBJECTS;

    /* Tag the referrer on the fly so the client can drill into it. */
    jlong rtag = 0;
    if (referrer_tag_ptr != NULL) {
        if (*referrer_tag_ptr == 0) {
            *referrer_tag_ptr = g_next_tag++;
        }
        rtag = *referrer_tag_ptr;
    }

    send_fmt(ctx->fd, "%s\t%" PRId64 "\t%" PRId64,
             ref_kind_str(ref_kind),
             (int64_t)rtag, (int64_t)referrer_class_tag);
    ctx->count++;
    return JVMTI_VISIT_OBJECTS;
}

static void cmd_retainers(int fd, const char *args) {
    if (!args || args[0] == '\0') {
        send_line(fd, "ERR usage: RETAINERS <tag> [limit]");
        return;
    }

    jlong target_tag = 0;
    int limit = 100;
    if (sscanf(args, "%" SCNd64 " %d", &target_tag, &limit) < 1
        || target_tag == 0) {
        send_line(fd, "ERR usage: RETAINERS <tag> [limit]");
        return;
    }

    /* Verify the target is actually on the heap. */
    jint count = 0;
    jobject *objects = NULL;
    jlong *tags_out = NULL;
    jvmtiError err = (*g_jvmti)->GetObjectsWithTags(
        g_jvmti, 1, &target_tag, &count, &objects, &tags_out);
    if (err != JVMTI_ERROR_NONE || count == 0) {
        send_fmt(fd, "ERR object not found for tag %" PRId64, (int64_t)target_tag);
        if (objects)  (*g_jvmti)->Deallocate(g_jvmti, (unsigned char *)objects);
        if (tags_out) (*g_jvmti)->Deallocate(g_jvmti, (unsigned char *)tags_out);
        return;
    }
    (*g_jvmti)->Deallocate(g_jvmti, (unsigned char *)objects);
    (*g_jvmti)->Deallocate(g_jvmti, (unsigned char *)tags_out);

    jvmtiHeapCallbacks callbacks;
    memset(&callbacks, 0, sizeof(callbacks));
    callbacks.heap_reference_callback = retainers_ref_cb;

    retainers_ctx ctx = { .fd = fd, .target_tag = target_tag,
                          .count = 0, .total = 0, .limit = limit };

    /* heap_filter=0 (include all), class=NULL (all classes),
       initial_object=NULL (start from GC roots). */
    err = (*g_jvmti)->FollowReferences(
        g_jvmti, 0, NULL, NULL, &callbacks, &ctx);
    if (err != JVMTI_ERROR_NONE) {
        send_fmt(fd, "ERR FollowReferences: %d", err);
        return;
    }

    send_fmt(fd, "END %d total=%d", ctx.count, ctx.total);
}

/* ------------------------------------------------------------------ */
/*  Command dispatch                                                  */
/* ------------------------------------------------------------------ */

static void handle_command(int client_fd, const char *cmd) {
    /* Split command from arguments at first space */
    const char *args = strchr(cmd, ' ');
    int cmd_len = args ? (int)(args - cmd) : (int)strlen(cmd);
    if (args) args++;  /* skip the space */

    if (cmd_len == 4 && strncmp(cmd, "PING", 4) == 0) {
        cmd_ping(client_fd);
    } else if (cmd_len == 4 && strncmp(cmd, "CAPS", 4) == 0) {
        cmd_caps(client_fd);
    } else if (cmd_len == 4 && strncmp(cmd, "QUIT", 4) == 0) {
        cmd_quit(client_fd);
    } else if (cmd_len == 12 && strncmp(cmd, "LIST_CLASSES", 12) == 0) {
        cmd_list_classes(client_fd, args);
    } else if (cmd_len == 9 && strncmp(cmd, "INSTANCES", 9) == 0) {
        cmd_instances(client_fd, args);
    } else if (cmd_len == 6 && strncmp(cmd, "FIELDS", 6) == 0) {
        cmd_fields(client_fd, args);
    } else if (cmd_len == 6 && strncmp(cmd, "STRING", 6) == 0) {
        cmd_string(client_fd, args);
    } else if (cmd_len == 7 && strncmp(cmd, "METHODS", 7) == 0) {
        cmd_methods(client_fd, args);
    } else if (cmd_len == 6 && strncmp(cmd, "INVOKE", 6) == 0) {
        cmd_invoke(client_fd, args);
    } else if (cmd_len == 8 && strncmp(cmd, "CLASS_OF", 8) == 0) {
        cmd_class_of(client_fd, args);
    } else if (cmd_len == 9 && strncmp(cmd, "RETAINERS", 9) == 0) {
        cmd_retainers(client_fd, args);
    } else if (cmd_len == 7 && strncmp(cmd, "STATICS", 7) == 0) {
        cmd_statics(client_fd, args);
    } else {
        send_line(client_fd, "ERR unknown command");
    }
}

/* ------------------------------------------------------------------ */
/*  Socket listener thread                                            */
/* ------------------------------------------------------------------ */

static void JNICALL socket_listener(jvmtiEnv *jvmti, JNIEnv *jni, void *arg) {
    (void)jvmti; (void)jni; (void)arg;

    int server_fd = socket(AF_UNIX, SOCK_STREAM, 0);
    if (server_fd < 0) {
        LOGE("socket(): %s", strerror(errno));
        return;
    }

    struct sockaddr_un addr;
    memset(&addr, 0, sizeof(addr));
    addr.sun_family = AF_UNIX;
    addr.sun_path[0] = '\0';
    strncpy(addr.sun_path + 1, SOCKET_NAME, sizeof(addr.sun_path) - 2);
    socklen_t addr_len = offsetof(struct sockaddr_un, sun_path)
                         + 1 + strlen(SOCKET_NAME);

    if (bind(server_fd, (struct sockaddr *)&addr, addr_len) < 0) {
        LOGE("bind(): %s", strerror(errno));
        close(server_fd);
        return;
    }

    if (listen(server_fd, 1) < 0) {
        LOGE("listen(): %s", strerror(errno));
        close(server_fd);
        return;
    }

    LOGI("Listening on abstract socket '%s'", SOCKET_NAME);

    for (;;) {
        int client_fd = accept(server_fd, NULL, NULL);
        if (client_fd < 0) {
            LOGE("accept(): %s", strerror(errno));
            continue;
        }

        LOGI("Client connected");

        char cmd[MAX_CMD_LEN];
        while (read_line(client_fd, cmd, sizeof(cmd)) >= 0) {
            if (cmd[0] == '\0') continue;
            LOGI(">> %s", cmd);
            handle_command(client_fd, cmd);
            if (strncmp(cmd, "QUIT", 4) == 0) break;
        }

        close(client_fd);
        LOGI("Client disconnected");
    }

    close(server_fd);
}

/* ------------------------------------------------------------------ */
/*  Agent entry point                                                 */
/* ------------------------------------------------------------------ */

JNIEXPORT jint JNICALL Agent_OnAttach(JavaVM *vm, char *options, void *reserved) {
    (void)options; (void)reserved;

    LOGI("Agent attaching (options=%s)...", options ? options : "");

    g_jvm = vm;
    jvmtiEnv *jvmti = NULL;

    jint rc = (*vm)->GetEnv(vm, (void **)&jvmti, JVMTI_VERSION_1_2);
    if (rc != JNI_OK || jvmti == NULL) {
        LOGE("GetEnv(JVMTI) failed: %d", rc);
        return rc;
    }
    g_jvmti = jvmti;

    jvmtiCapabilities caps;
    memset(&caps, 0, sizeof(caps));
    caps.can_tag_objects          = 1;
    caps.can_get_source_file_name = 1;

    jvmtiError err = (*jvmti)->AddCapabilities(jvmti, &caps);
    if (err != JVMTI_ERROR_NONE) {
        LOGE("AddCapabilities failed: %d (non-fatal)", err);
    }

    JNIEnv *jni = NULL;
    (*vm)->AttachCurrentThread(vm, &jni, NULL);

    jclass thread_class = (*jni)->FindClass(jni, "java/lang/Thread");
    if (!thread_class) {
        LOGE("FindClass(Thread) failed");
        return JNI_ERR;
    }
    jmethodID thread_ctor = (*jni)->GetMethodID(jni, thread_class, "<init>", "()V");
    jobject thread_obj = (*jni)->NewObject(jni, thread_class, thread_ctor);
    if (!thread_obj) {
        LOGE("NewObject(Thread) failed");
        return JNI_ERR;
    }

    err = (*jvmti)->RunAgentThread(jvmti, thread_obj,
                                   socket_listener, NULL,
                                   JVMTI_THREAD_NORM_PRIORITY);
    if (err != JVMTI_ERROR_NONE) {
        LOGE("RunAgentThread failed: %d", err);
        return JNI_ERR;
    }

    LOGI("Agent attached — socket listener started");
    return JNI_OK;
}
