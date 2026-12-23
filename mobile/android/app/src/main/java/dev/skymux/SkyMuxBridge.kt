package dev.skymux

import androidx.annotation.Keep

/**
 * Kotlin JNI bridge to the shared Rust `libskymux_ffi.so` engine.
 * Works on arm64-v8a (modern Android phones) and x86_64 (emulators).
 */
@Keep
object SkyMuxBridge {
    init {
        System.loadLibrary("skymux_jni")
    }

    /** Values for [networkEvent]; they match `SKYMUX_NETWORK_*` and `SKYMUX_DEVICE_WOKE` in skymux.h. */
    const val NETWORK_LOST = 0
    const val NETWORK_CHANGED = 1
    const val DEVICE_WOKE = 2

    external fun start(configJson: String): Int
    external fun statusJson(): String?
    external fun diagnosticsJson(): String?
    external fun runAbProbe(targetUrl: String?, rounds: Int): String?
    external fun lastError(): String?
    external fun networkEvent(event: Int)
    external fun stop()

    /** Blocks for about a minute. The answer is described at `skymux_record_wifi` in skymux.h. */
    external fun recordWifi(dir: String, contextJson: String): String?
    external fun recordStep(): Int
    external fun stopRecording()
}
