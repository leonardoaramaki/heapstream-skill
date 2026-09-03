package dev.heapstream;

/**
 * The Java half of a heapstream probe. LSPlant needs the hook callback to be a
 * Java method with the signature {@code public Object callback(Object[] args)}
 * on a per-probe "hooker" object; this class is that object. Every call is
 * forwarded to native code with the probe id so all timing, bookkeeping and
 * the invocation of the original method happen in Rust.
 *
 * This source is compiled by gen_bridge.sh into bridge.dex, which is embedded
 * in libheapstream.so and loaded on the first PROBE_ADD. It never ships in an
 * APK.
 */
public final class HsBridge {
    private final long probeId;

    public HsBridge(long probeId) {
        this.probeId = probeId;
    }

    /** LSPlant callback: args[0] is the receiver for instance methods. */
    public Object callback(Object[] args) throws Throwable {
        return dispatch(probeId, args);
    }

    /** Implemented in Rust (registered via RegisterNatives). */
    private static native Object dispatch(long probeId, Object[] args) throws Throwable;

    /** Hooked once at init to measure the fixed per-call overhead of the hook path. */
    public static Object noop(Object[] args) {
        return null;
    }
}
