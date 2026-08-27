//! Hand-written JVMTI FFI bindings.
//!
//! Transcribed from `jvmti/jvmti.h` (kept in this repo as the ABI reference).
//! Only the functions heapstream actually calls get a typed signature; every
//! other slot is declared as an opaque pointer so the table layout — and
//! therefore every function's offset — matches the C header exactly.
//!
//! Slot numbers in the comments match the `/*  N : ... */` numbering in the
//! header. Do not reorder fields.

#![allow(non_camel_case_types, non_snake_case, dead_code)]

use jni_sys::{jboolean, jclass, jfieldID, jint, jlong, jmethodID, jobject, JNIEnv};
use std::os::raw::{c_char, c_void};

pub type jvmtiError = jint;
pub type jthread = jobject;

pub const JVMTI_VERSION_1_2: jint = 0x30010200;

pub const JVMTI_ERROR_NONE: jvmtiError = 0;

/* Event enable/disable (jvmtiEventMode) */
pub const JVMTI_ENABLE: jint = 1;
pub const JVMTI_DISABLE: jint = 0;

/* Event IDs */
pub const JVMTI_EVENT_VM_OBJECT_ALLOC: jint = 84;

/* Heap visit control flags */
pub const JVMTI_VISIT_OBJECTS: jint = 0x100;

/* Thread priority */
pub const JVMTI_THREAD_NORM_PRIORITY: jint = 5;

/* jvmtiHeapReferenceKind */
pub const JVMTI_HEAP_REFERENCE_CLASS: jint = 1;
pub const JVMTI_HEAP_REFERENCE_FIELD: jint = 2;
pub const JVMTI_HEAP_REFERENCE_ARRAY_ELEMENT: jint = 3;
pub const JVMTI_HEAP_REFERENCE_CLASS_LOADER: jint = 4;
pub const JVMTI_HEAP_REFERENCE_SIGNERS: jint = 5;
pub const JVMTI_HEAP_REFERENCE_PROTECTION_DOMAIN: jint = 6;
pub const JVMTI_HEAP_REFERENCE_INTERFACE: jint = 7;
pub const JVMTI_HEAP_REFERENCE_STATIC_FIELD: jint = 8;
pub const JVMTI_HEAP_REFERENCE_CONSTANT_POOL: jint = 9;
pub const JVMTI_HEAP_REFERENCE_SUPERCLASS: jint = 10;
pub const JVMTI_HEAP_REFERENCE_JNI_GLOBAL: jint = 21;
pub const JVMTI_HEAP_REFERENCE_SYSTEM_CLASS: jint = 22;
pub const JVMTI_HEAP_REFERENCE_MONITOR: jint = 23;
pub const JVMTI_HEAP_REFERENCE_STACK_LOCAL: jint = 24;
pub const JVMTI_HEAP_REFERENCE_JNI_LOCAL: jint = 25;
pub const JVMTI_HEAP_REFERENCE_THREAD: jint = 26;
pub const JVMTI_HEAP_REFERENCE_OTHER: jint = 27;

/// The env handle JVMTI functions take: pointer to a pointer to the table
/// (`typedef const struct jvmtiInterface_1_ *jvmtiEnv;` in C mode, and every
/// function takes `jvmtiEnv*`).
pub type JvmtiEnvPtr = *mut *const JvmtiInterface;

// ------------------------------------------------------------------
// jvmtiCapabilities — a 128-bit C bitfield struct. clang/gcc on Android
// allocate `unsigned int : 1` fields LSB-first, so named field i lives at
// bit (i % 32) of word (i / 32). Bit indices below match the field order
// in jvmti.h.
// ------------------------------------------------------------------

#[repr(C)]
#[derive(Copy, Clone, Default)]
pub struct jvmtiCapabilities {
    pub bits: [u32; 4],
}

pub const CAP_CAN_TAG_OBJECTS: u32 = 0;
pub const CAP_CAN_GET_SOURCE_FILE_NAME: u32 = 11;
pub const CAP_CAN_GENERATE_VM_OBJECT_ALLOC_EVENTS: u32 = 29;

impl jvmtiCapabilities {
    pub fn set(&mut self, bit: u32) {
        self.bits[(bit / 32) as usize] |= 1 << (bit % 32);
    }
    pub fn get(&self, bit: u32) -> bool {
        self.bits[(bit / 32) as usize] & (1 << (bit % 32)) != 0
    }
}

// ------------------------------------------------------------------
// Structs
// ------------------------------------------------------------------

#[repr(C)]
pub struct jvmtiFrameInfo {
    pub method: jmethodID,
    pub location: jlong, // jlocation
}

#[repr(C)]
pub struct jvmtiThreadInfo {
    pub name: *mut c_char,
    pub priority: jint,
    pub is_daemon: jboolean,
    pub thread_group: jobject,
    pub context_class_loader: jobject,
}

pub type jvmtiStartFunction =
    Option<unsafe extern "C" fn(jvmti_env: JvmtiEnvPtr, jni_env: *mut JNIEnv, arg: *mut c_void)>;

pub type jvmtiHeapIterationCallback = Option<
    unsafe extern "C" fn(
        class_tag: jlong,
        size: jlong,
        tag_ptr: *mut jlong,
        length: jint,
        user_data: *mut c_void,
    ) -> jint,
>;

pub type jvmtiHeapReferenceCallback = Option<
    unsafe extern "C" fn(
        reference_kind: jint,
        reference_info: *const c_void,
        class_tag: jlong,
        referrer_class_tag: jlong,
        size: jlong,
        tag_ptr: *mut jlong,
        referrer_tag_ptr: *mut jlong,
        length: jint,
        user_data: *mut c_void,
    ) -> jint,
>;

/// jvmtiHeapCallbacks — 2 typed slots + 14 opaque ones (unused).
#[repr(C)]
pub struct jvmtiHeapCallbacks {
    pub heap_iteration_callback: jvmtiHeapIterationCallback,
    pub heap_reference_callback: jvmtiHeapReferenceCallback,
    pub primitive_field_callback: *const c_void,
    pub array_primitive_value_callback: *const c_void,
    pub string_primitive_value_callback: *const c_void,
    pub reserved5: *const c_void,
    pub reserved6: *const c_void,
    pub reserved7: *const c_void,
    pub reserved8: *const c_void,
    pub reserved9: *const c_void,
    pub reserved10: *const c_void,
    pub reserved11: *const c_void,
    pub reserved12: *const c_void,
    pub reserved13: *const c_void,
    pub reserved14: *const c_void,
    pub reserved15: *const c_void,
}

impl Default for jvmtiHeapCallbacks {
    fn default() -> Self {
        unsafe { std::mem::zeroed() }
    }
}

pub type jvmtiEventVMObjectAlloc = Option<
    unsafe extern "C" fn(
        jvmti_env: JvmtiEnvPtr,
        jni_env: *mut JNIEnv,
        thread: jthread,
        object: jobject,
        object_klass: jclass,
        size: jlong,
    ),
>;

/// jvmtiEventCallbacks — one slot per event 50..=88 (39 slots).
/// Only VMObjectAlloc (event 84, slot index 34) is typed.
#[repr(C)]
pub struct jvmtiEventCallbacks {
    pub VMInit: *const c_void,                  /* 50 */
    pub VMDeath: *const c_void,                 /* 51 */
    pub ThreadStart: *const c_void,             /* 52 */
    pub ThreadEnd: *const c_void,               /* 53 */
    pub ClassFileLoadHook: *const c_void,       /* 54 */
    pub ClassLoad: *const c_void,               /* 55 */
    pub ClassPrepare: *const c_void,            /* 56 */
    pub VMStart: *const c_void,                 /* 57 */
    pub Exception: *const c_void,               /* 58 */
    pub ExceptionCatch: *const c_void,          /* 59 */
    pub SingleStep: *const c_void,              /* 60 */
    pub FramePop: *const c_void,                /* 61 */
    pub Breakpoint: *const c_void,              /* 62 */
    pub FieldAccess: *const c_void,             /* 63 */
    pub FieldModification: *const c_void,       /* 64 */
    pub MethodEntry: *const c_void,             /* 65 */
    pub MethodExit: *const c_void,              /* 66 */
    pub NativeMethodBind: *const c_void,        /* 67 */
    pub CompiledMethodLoad: *const c_void,      /* 68 */
    pub CompiledMethodUnload: *const c_void,    /* 69 */
    pub DynamicCodeGenerated: *const c_void,    /* 70 */
    pub DataDumpRequest: *const c_void,         /* 71 */
    pub reserved72: *const c_void,              /* 72 */
    pub MonitorWait: *const c_void,             /* 73 */
    pub MonitorWaited: *const c_void,           /* 74 */
    pub MonitorContendedEnter: *const c_void,   /* 75 */
    pub MonitorContendedEntered: *const c_void, /* 76 */
    pub reserved77: *const c_void,              /* 77 */
    pub reserved78: *const c_void,              /* 78 */
    pub reserved79: *const c_void,              /* 79 */
    pub ResourceExhausted: *const c_void,       /* 80 */
    pub GarbageCollectionStart: *const c_void,  /* 81 */
    pub GarbageCollectionFinish: *const c_void, /* 82 */
    pub ObjectFree: *const c_void,              /* 83 */
    pub VMObjectAlloc: jvmtiEventVMObjectAlloc, /* 84 */
    pub reserved85: *const c_void,              /* 85 */
    pub SampledObjectAlloc: *const c_void,      /* 86 */
    pub VirtualThreadStart: *const c_void,      /* 87 */
    pub VirtualThreadEnd: *const c_void,        /* 88 */
}

impl Default for jvmtiEventCallbacks {
    fn default() -> Self {
        unsafe { std::mem::zeroed() }
    }
}

// ------------------------------------------------------------------
// The function table (struct jvmtiInterface_1_). 156 slots.
// ------------------------------------------------------------------

#[repr(C)]
pub struct JvmtiInterface {
    /*   1 : RESERVED */
    pub reserved1: *mut c_void,
    /*   2 : Set Event Notification Mode */
    pub SetEventNotificationMode: unsafe extern "C" fn(
        env: JvmtiEnvPtr,
        mode: jint,
        event_type: jint,
        event_thread: jthread,
        ...
    ) -> jvmtiError,
    /*   3 */ pub GetAllModules: *mut c_void,
    /*   4 */ pub GetAllThreads: *mut c_void,
    /*   5 */ pub SuspendThread: *mut c_void,
    /*   6 */ pub ResumeThread: *mut c_void,
    /*   7 */ pub StopThread: *mut c_void,
    /*   8 */ pub InterruptThread: *mut c_void,
    /*   9 : Get Thread Info */
    pub GetThreadInfo: unsafe extern "C" fn(
        env: JvmtiEnvPtr,
        thread: jthread,
        info_ptr: *mut jvmtiThreadInfo,
    ) -> jvmtiError,
    /*  10 */ pub GetOwnedMonitorInfo: *mut c_void,
    /*  11 */ pub GetCurrentContendedMonitor: *mut c_void,
    /*  12 : Run Agent Thread */
    pub RunAgentThread: unsafe extern "C" fn(
        env: JvmtiEnvPtr,
        thread: jthread,
        proc_fn: jvmtiStartFunction,
        arg: *const c_void,
        priority: jint,
    ) -> jvmtiError,
    /*  13 */ pub GetTopThreadGroups: *mut c_void,
    /*  14 */ pub GetThreadGroupInfo: *mut c_void,
    /*  15 */ pub GetThreadGroupChildren: *mut c_void,
    /*  16 */ pub GetFrameCount: *mut c_void,
    /*  17 */ pub GetThreadState: *mut c_void,
    /*  18 */ pub GetCurrentThread: *mut c_void,
    /*  19 */ pub GetFrameLocation: *mut c_void,
    /*  20 */ pub NotifyFramePop: *mut c_void,
    /*  21 */ pub GetLocalObject: *mut c_void,
    /*  22 */ pub GetLocalInt: *mut c_void,
    /*  23 */ pub GetLocalLong: *mut c_void,
    /*  24 */ pub GetLocalFloat: *mut c_void,
    /*  25 */ pub GetLocalDouble: *mut c_void,
    /*  26 */ pub SetLocalObject: *mut c_void,
    /*  27 */ pub SetLocalInt: *mut c_void,
    /*  28 */ pub SetLocalLong: *mut c_void,
    /*  29 */ pub SetLocalFloat: *mut c_void,
    /*  30 */ pub SetLocalDouble: *mut c_void,
    /*  31 */ pub CreateRawMonitor: *mut c_void,
    /*  32 */ pub DestroyRawMonitor: *mut c_void,
    /*  33 */ pub RawMonitorEnter: *mut c_void,
    /*  34 */ pub RawMonitorExit: *mut c_void,
    /*  35 */ pub RawMonitorWait: *mut c_void,
    /*  36 */ pub RawMonitorNotify: *mut c_void,
    /*  37 */ pub RawMonitorNotifyAll: *mut c_void,
    /*  38 */ pub SetBreakpoint: *mut c_void,
    /*  39 */ pub ClearBreakpoint: *mut c_void,
    /*  40 */ pub GetNamedModule: *mut c_void,
    /*  41 */ pub SetFieldAccessWatch: *mut c_void,
    /*  42 */ pub ClearFieldAccessWatch: *mut c_void,
    /*  43 */ pub SetFieldModificationWatch: *mut c_void,
    /*  44 */ pub ClearFieldModificationWatch: *mut c_void,
    /*  45 */ pub IsModifiableClass: *mut c_void,
    /*  46 */ pub Allocate: *mut c_void,
    /*  47 : Deallocate */
    pub Deallocate: unsafe extern "C" fn(env: JvmtiEnvPtr, mem: *mut u8) -> jvmtiError,
    /*  48 : Get Class Signature */
    pub GetClassSignature: unsafe extern "C" fn(
        env: JvmtiEnvPtr,
        klass: jclass,
        signature_ptr: *mut *mut c_char,
        generic_ptr: *mut *mut c_char,
    ) -> jvmtiError,
    /*  49 */ pub GetClassStatus: *mut c_void,
    /*  50 */ pub GetSourceFileName: *mut c_void,
    /*  51 */ pub GetClassModifiers: *mut c_void,
    /*  52 : Get Class Methods */
    pub GetClassMethods: unsafe extern "C" fn(
        env: JvmtiEnvPtr,
        klass: jclass,
        method_count_ptr: *mut jint,
        methods_ptr: *mut *mut jmethodID,
    ) -> jvmtiError,
    /*  53 : Get Class Fields */
    pub GetClassFields: unsafe extern "C" fn(
        env: JvmtiEnvPtr,
        klass: jclass,
        field_count_ptr: *mut jint,
        fields_ptr: *mut *mut jfieldID,
    ) -> jvmtiError,
    /*  54 */ pub GetImplementedInterfaces: *mut c_void,
    /*  55 */ pub IsInterface: *mut c_void,
    /*  56 */ pub IsArrayClass: *mut c_void,
    /*  57 */ pub GetClassLoader: *mut c_void,
    /*  58 */ pub GetObjectHashCode: *mut c_void,
    /*  59 */ pub GetObjectMonitorUsage: *mut c_void,
    /*  60 : Get Field Name (and Signature) */
    pub GetFieldName: unsafe extern "C" fn(
        env: JvmtiEnvPtr,
        klass: jclass,
        field: jfieldID,
        name_ptr: *mut *mut c_char,
        signature_ptr: *mut *mut c_char,
        generic_ptr: *mut *mut c_char,
    ) -> jvmtiError,
    /*  61 */ pub GetFieldDeclaringClass: *mut c_void,
    /*  62 : Get Field Modifiers */
    pub GetFieldModifiers: unsafe extern "C" fn(
        env: JvmtiEnvPtr,
        klass: jclass,
        field: jfieldID,
        modifiers_ptr: *mut jint,
    ) -> jvmtiError,
    /*  63 */ pub IsFieldSynthetic: *mut c_void,
    /*  64 : Get Method Name (and Signature) */
    pub GetMethodName: unsafe extern "C" fn(
        env: JvmtiEnvPtr,
        method: jmethodID,
        name_ptr: *mut *mut c_char,
        signature_ptr: *mut *mut c_char,
        generic_ptr: *mut *mut c_char,
    ) -> jvmtiError,
    /*  65 : Get Method Declaring Class */
    pub GetMethodDeclaringClass: unsafe extern "C" fn(
        env: JvmtiEnvPtr,
        method: jmethodID,
        declaring_class_ptr: *mut jclass,
    ) -> jvmtiError,
    /*  66 : Get Method Modifiers */
    pub GetMethodModifiers: unsafe extern "C" fn(
        env: JvmtiEnvPtr,
        method: jmethodID,
        modifiers_ptr: *mut jint,
    ) -> jvmtiError,
    /*  67 */ pub ClearAllFramePops: *mut c_void,
    /*  68 */ pub GetMaxLocals: *mut c_void,
    /*  69 */ pub GetArgumentsSize: *mut c_void,
    /*  70 */ pub GetLineNumberTable: *mut c_void,
    /*  71 */ pub GetMethodLocation: *mut c_void,
    /*  72 */ pub GetLocalVariableTable: *mut c_void,
    /*  73 */ pub SetNativeMethodPrefix: *mut c_void,
    /*  74 */ pub SetNativeMethodPrefixes: *mut c_void,
    /*  75 */ pub GetBytecodes: *mut c_void,
    /*  76 */ pub IsMethodNative: *mut c_void,
    /*  77 */ pub IsMethodSynthetic: *mut c_void,
    /*  78 : Get Loaded Classes */
    pub GetLoadedClasses: unsafe extern "C" fn(
        env: JvmtiEnvPtr,
        class_count_ptr: *mut jint,
        classes_ptr: *mut *mut jclass,
    ) -> jvmtiError,
    /*  79 */ pub GetClassLoaderClasses: *mut c_void,
    /*  80 */ pub PopFrame: *mut c_void,
    /*  81 */ pub ForceEarlyReturnObject: *mut c_void,
    /*  82 */ pub ForceEarlyReturnInt: *mut c_void,
    /*  83 */ pub ForceEarlyReturnLong: *mut c_void,
    /*  84 */ pub ForceEarlyReturnFloat: *mut c_void,
    /*  85 */ pub ForceEarlyReturnDouble: *mut c_void,
    /*  86 */ pub ForceEarlyReturnVoid: *mut c_void,
    /*  87 */ pub RedefineClasses: *mut c_void,
    /*  88 */ pub GetVersionNumber: *mut c_void,
    /*  89 : Get Capabilities */
    pub GetCapabilities: unsafe extern "C" fn(
        env: JvmtiEnvPtr,
        capabilities_ptr: *mut jvmtiCapabilities,
    ) -> jvmtiError,
    /*  90 */ pub GetSourceDebugExtension: *mut c_void,
    /*  91 */ pub IsMethodObsolete: *mut c_void,
    /*  92 */ pub SuspendThreadList: *mut c_void,
    /*  93 */ pub ResumeThreadList: *mut c_void,
    /*  94 */ pub AddModuleReads: *mut c_void,
    /*  95 */ pub AddModuleExports: *mut c_void,
    /*  96 */ pub AddModuleOpens: *mut c_void,
    /*  97 */ pub AddModuleUses: *mut c_void,
    /*  98 */ pub AddModuleProvides: *mut c_void,
    /*  99 */ pub IsModifiableModule: *mut c_void,
    /* 100 */ pub GetAllStackTraces: *mut c_void,
    /* 101 */ pub GetThreadListStackTraces: *mut c_void,
    /* 102 */ pub GetThreadLocalStorage: *mut c_void,
    /* 103 */ pub SetThreadLocalStorage: *mut c_void,
    /* 104 : Get Stack Trace */
    pub GetStackTrace: unsafe extern "C" fn(
        env: JvmtiEnvPtr,
        thread: jthread,
        start_depth: jint,
        max_frame_count: jint,
        frame_buffer: *mut jvmtiFrameInfo,
        count_ptr: *mut jint,
    ) -> jvmtiError,
    /* 105 */ pub reserved105: *mut c_void,
    /* 106 : Get Tag */
    pub GetTag:
        unsafe extern "C" fn(env: JvmtiEnvPtr, object: jobject, tag_ptr: *mut jlong) -> jvmtiError,
    /* 107 : Set Tag */
    pub SetTag: unsafe extern "C" fn(env: JvmtiEnvPtr, object: jobject, tag: jlong) -> jvmtiError,
    /* 108 */ pub ForceGarbageCollection: *mut c_void,
    /* 109 */ pub IterateOverObjectsReachableFromObject: *mut c_void,
    /* 110 */ pub IterateOverReachableObjects: *mut c_void,
    /* 111 */ pub IterateOverHeap: *mut c_void,
    /* 112 */ pub IterateOverInstancesOfClass: *mut c_void,
    /* 113 */ pub reserved113: *mut c_void,
    /* 114 : Get Objects With Tags */
    pub GetObjectsWithTags: unsafe extern "C" fn(
        env: JvmtiEnvPtr,
        tag_count: jint,
        tags: *const jlong,
        count_ptr: *mut jint,
        object_result_ptr: *mut *mut jobject,
        tag_result_ptr: *mut *mut jlong,
    ) -> jvmtiError,
    /* 115 : Follow References */
    pub FollowReferences: unsafe extern "C" fn(
        env: JvmtiEnvPtr,
        heap_filter: jint,
        klass: jclass,
        initial_object: jobject,
        callbacks: *const jvmtiHeapCallbacks,
        user_data: *const c_void,
    ) -> jvmtiError,
    /* 116 : Iterate Through Heap */
    pub IterateThroughHeap: unsafe extern "C" fn(
        env: JvmtiEnvPtr,
        heap_filter: jint,
        klass: jclass,
        callbacks: *const jvmtiHeapCallbacks,
        user_data: *const c_void,
    ) -> jvmtiError,
    /* 117 */ pub reserved117: *mut c_void,
    /* 118 */ pub SuspendAllVirtualThreads: *mut c_void,
    /* 119 */ pub ResumeAllVirtualThreads: *mut c_void,
    /* 120 */ pub SetJNIFunctionTable: *mut c_void,
    /* 121 */ pub GetJNIFunctionTable: *mut c_void,
    /* 122 : Set Event Callbacks */
    pub SetEventCallbacks: unsafe extern "C" fn(
        env: JvmtiEnvPtr,
        callbacks: *const jvmtiEventCallbacks,
        size_of_callbacks: jint,
    ) -> jvmtiError,
    /* 123 */ pub GenerateEvents: *mut c_void,
    /* 124 */ pub GetExtensionFunctions: *mut c_void,
    /* 125 */ pub GetExtensionEvents: *mut c_void,
    /* 126 */ pub SetExtensionEventCallback: *mut c_void,
    /* 127 */ pub DisposeEnvironment: *mut c_void,
    /* 128 */ pub GetErrorName: *mut c_void,
    /* 129 */ pub GetJLocationFormat: *mut c_void,
    /* 130 */ pub GetSystemProperties: *mut c_void,
    /* 131 */ pub GetSystemProperty: *mut c_void,
    /* 132 */ pub SetSystemProperty: *mut c_void,
    /* 133 */ pub GetPhase: *mut c_void,
    /* 134 */ pub GetCurrentThreadCpuTimerInfo: *mut c_void,
    /* 135 */ pub GetCurrentThreadCpuTime: *mut c_void,
    /* 136 */ pub GetThreadCpuTimerInfo: *mut c_void,
    /* 137 */ pub GetThreadCpuTime: *mut c_void,
    /* 138 */ pub GetTimerInfo: *mut c_void,
    /* 139 */ pub GetTime: *mut c_void,
    /* 140 */ pub GetPotentialCapabilities: *mut c_void,
    /* 141 */ pub reserved141: *mut c_void,
    /* 142 : Add Capabilities */
    pub AddCapabilities: unsafe extern "C" fn(
        env: JvmtiEnvPtr,
        capabilities_ptr: *const jvmtiCapabilities,
    ) -> jvmtiError,
    /* 143 */ pub RelinquishCapabilities: *mut c_void,
    /* 144 */ pub GetAvailableProcessors: *mut c_void,
    /* 145 */ pub GetClassVersionNumbers: *mut c_void,
    /* 146 */ pub GetConstantPool: *mut c_void,
    /* 147 */ pub GetEnvironmentLocalStorage: *mut c_void,
    /* 148 */ pub SetEnvironmentLocalStorage: *mut c_void,
    /* 149 */ pub AddToBootstrapClassLoaderSearch: *mut c_void,
    /* 150 */ pub SetVerboseFlag: *mut c_void,
    /* 151 */ pub AddToSystemClassLoaderSearch: *mut c_void,
    /* 152 */ pub RetransformClasses: *mut c_void,
    /* 153 */ pub GetOwnedMonitorStackDepthInfo: *mut c_void,
    /* 154 */ pub GetObjectSize: *mut c_void,
    /* 155 */ pub GetLocalInstance: *mut c_void,
    /* 156 */ pub SetHeapSamplingInterval: *mut c_void,
}

// ------------------------------------------------------------------
// Thin ergonomic wrapper. All methods are unsafe: the caller guarantees the
// env pointer is a live JVMTI environment and JVMTI's threading rules hold.
// ------------------------------------------------------------------

#[derive(Copy, Clone)]
pub struct Jvmti(pub JvmtiEnvPtr);

unsafe impl Send for Jvmti {}
unsafe impl Sync for Jvmti {}

impl Jvmti {
    #[inline]
    unsafe fn tbl(&self) -> &JvmtiInterface {
        &**self.0
    }

    pub unsafe fn deallocate(&self, mem: *mut c_char) {
        if !mem.is_null() {
            (self.tbl().Deallocate)(self.0, mem as *mut u8);
        }
    }

    /// Fetch a JVMTI-allocated C string, copy it into a Rust String
    /// (lossily), and deallocate the original.
    pub unsafe fn take_string(&self, ptr: *mut c_char) -> Option<String> {
        if ptr.is_null() {
            return None;
        }
        let s = std::ffi::CStr::from_ptr(ptr).to_string_lossy().into_owned();
        self.deallocate(ptr);
        Some(s)
    }

    pub unsafe fn get_class_signature(&self, klass: jclass) -> Option<String> {
        let mut sig: *mut c_char = std::ptr::null_mut();
        let err = (self.tbl().GetClassSignature)(self.0, klass, &mut sig, std::ptr::null_mut());
        if err != JVMTI_ERROR_NONE {
            return None;
        }
        self.take_string(sig)
    }

    pub unsafe fn get_loaded_classes(&self) -> Result<(jint, *mut jclass), jvmtiError> {
        let mut count: jint = 0;
        let mut classes: *mut jclass = std::ptr::null_mut();
        let err = (self.tbl().GetLoadedClasses)(self.0, &mut count, &mut classes);
        if err != JVMTI_ERROR_NONE {
            return Err(err);
        }
        Ok((count, classes))
    }

    pub unsafe fn deallocate_raw<T>(&self, mem: *mut T) {
        if !mem.is_null() {
            (self.tbl().Deallocate)(self.0, mem as *mut u8);
        }
    }

    pub unsafe fn get_tag(&self, obj: jobject) -> jlong {
        let mut tag: jlong = 0;
        (self.tbl().GetTag)(self.0, obj, &mut tag);
        tag
    }

    pub unsafe fn set_tag(&self, obj: jobject, tag: jlong) -> jvmtiError {
        (self.tbl().SetTag)(self.0, obj, tag)
    }

    pub unsafe fn get_objects_with_tags(
        &self,
        tags: &[jlong],
    ) -> Result<(jint, *mut jobject, *mut jlong), jvmtiError> {
        let mut count: jint = 0;
        let mut objects: *mut jobject = std::ptr::null_mut();
        let mut out_tags: *mut jlong = std::ptr::null_mut();
        let err = (self.tbl().GetObjectsWithTags)(
            self.0,
            tags.len() as jint,
            tags.as_ptr(),
            &mut count,
            &mut objects,
            &mut out_tags,
        );
        if err != JVMTI_ERROR_NONE {
            return Err(err);
        }
        Ok((count, objects, out_tags))
    }

    pub unsafe fn get_class_fields(
        &self,
        klass: jclass,
    ) -> Result<(jint, *mut jfieldID), jvmtiError> {
        let mut n: jint = 0;
        let mut fields: *mut jfieldID = std::ptr::null_mut();
        let err = (self.tbl().GetClassFields)(self.0, klass, &mut n, &mut fields);
        if err != JVMTI_ERROR_NONE {
            return Err(err);
        }
        Ok((n, fields))
    }

    pub unsafe fn get_class_methods(
        &self,
        klass: jclass,
    ) -> Result<(jint, *mut jmethodID), jvmtiError> {
        let mut n: jint = 0;
        let mut methods: *mut jmethodID = std::ptr::null_mut();
        let err = (self.tbl().GetClassMethods)(self.0, klass, &mut n, &mut methods);
        if err != JVMTI_ERROR_NONE {
            return Err(err);
        }
        Ok((n, methods))
    }

    pub unsafe fn get_field_name(
        &self,
        klass: jclass,
        field: jfieldID,
    ) -> Option<(String, String)> {
        let mut name: *mut c_char = std::ptr::null_mut();
        let mut sig: *mut c_char = std::ptr::null_mut();
        let err = (self.tbl().GetFieldName)(
            self.0,
            klass,
            field,
            &mut name,
            &mut sig,
            std::ptr::null_mut(),
        );
        if err != JVMTI_ERROR_NONE {
            return None;
        }
        let n = self.take_string(name);
        let s = self.take_string(sig);
        match (n, s) {
            (Some(n), Some(s)) => Some((n, s)),
            _ => None,
        }
    }

    pub unsafe fn get_field_modifiers(&self, klass: jclass, field: jfieldID) -> jint {
        let mut m: jint = 0;
        (self.tbl().GetFieldModifiers)(self.0, klass, field, &mut m);
        m
    }

    pub unsafe fn get_method_name(&self, method: jmethodID) -> Option<(String, String)> {
        let mut name: *mut c_char = std::ptr::null_mut();
        let mut sig: *mut c_char = std::ptr::null_mut();
        let err =
            (self.tbl().GetMethodName)(self.0, method, &mut name, &mut sig, std::ptr::null_mut());
        if err != JVMTI_ERROR_NONE {
            return None;
        }
        let n = self.take_string(name);
        let s = self.take_string(sig);
        match (n, s) {
            (Some(n), Some(s)) => Some((n, s)),
            _ => None,
        }
    }

    pub unsafe fn get_method_modifiers(&self, method: jmethodID) -> jint {
        let mut m: jint = 0;
        (self.tbl().GetMethodModifiers)(self.0, method, &mut m);
        m
    }

    /// Call stack of `thread` as method IDs, outermost-callee first.
    pub unsafe fn get_stack_trace(&self, thread: jthread, max_frames: usize) -> Vec<jmethodID> {
        let mut frames: Vec<jvmtiFrameInfo> = Vec::with_capacity(max_frames);
        let mut count: jint = 0;
        let err = (self.tbl().GetStackTrace)(
            self.0,
            thread,
            0,
            max_frames as jint,
            frames.as_mut_ptr(),
            &mut count,
        );
        if err != JVMTI_ERROR_NONE || count < 0 {
            return Vec::new();
        }
        frames.set_len(count as usize);
        frames.iter().map(|f| f.method).collect()
    }

    /// Declaring class of a method (a JNI local ref the caller must delete).
    pub unsafe fn get_method_declaring_class(&self, method: jmethodID) -> Option<jclass> {
        let mut klass: jclass = std::ptr::null_mut();
        let err = (self.tbl().GetMethodDeclaringClass)(self.0, method, &mut klass);
        if err != JVMTI_ERROR_NONE || klass.is_null() {
            return None;
        }
        Some(klass)
    }

    pub unsafe fn get_thread_name(&self, jni: *mut JNIEnv, thread: jthread) -> Option<String> {
        if thread.is_null() {
            return None;
        }
        let mut info: jvmtiThreadInfo = std::mem::zeroed();
        let err = (self.tbl().GetThreadInfo)(self.0, thread, &mut info);
        if err != JVMTI_ERROR_NONE {
            return None;
        }
        let name = self.take_string(info.name);
        // GetThreadInfo hands back local refs we must release.
        if !info.thread_group.is_null() {
            ((**jni).DeleteLocalRef.unwrap())(jni, info.thread_group);
        }
        if !info.context_class_loader.is_null() {
            ((**jni).DeleteLocalRef.unwrap())(jni, info.context_class_loader);
        }
        name
    }

    pub unsafe fn add_capabilities(&self, caps: &jvmtiCapabilities) -> jvmtiError {
        (self.tbl().AddCapabilities)(self.0, caps)
    }

    pub unsafe fn get_capabilities(&self) -> jvmtiCapabilities {
        let mut caps = jvmtiCapabilities::default();
        (self.tbl().GetCapabilities)(self.0, &mut caps);
        caps
    }

    pub unsafe fn set_event_callbacks(&self, cbs: &jvmtiEventCallbacks) -> jvmtiError {
        (self.tbl().SetEventCallbacks)(
            self.0,
            cbs,
            std::mem::size_of::<jvmtiEventCallbacks>() as jint,
        )
    }

    pub unsafe fn set_event_notification_mode(&self, mode: jint, event: jint) -> jvmtiError {
        (self.tbl().SetEventNotificationMode)(self.0, mode, event, std::ptr::null_mut())
    }

    pub unsafe fn run_agent_thread(
        &self,
        thread: jthread,
        proc_fn: jvmtiStartFunction,
        priority: jint,
    ) -> jvmtiError {
        (self.tbl().RunAgentThread)(self.0, thread, proc_fn, std::ptr::null(), priority)
    }

    pub unsafe fn iterate_through_heap(
        &self,
        heap_filter: jint,
        klass: jclass,
        callbacks: &jvmtiHeapCallbacks,
        user_data: *mut c_void,
    ) -> jvmtiError {
        (self.tbl().IterateThroughHeap)(self.0, heap_filter, klass, callbacks, user_data)
    }

    pub unsafe fn follow_references(
        &self,
        heap_filter: jint,
        callbacks: &jvmtiHeapCallbacks,
        user_data: *mut c_void,
    ) -> jvmtiError {
        (self.tbl().FollowReferences)(
            self.0,
            heap_filter,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            callbacks,
            user_data,
        )
    }
}
