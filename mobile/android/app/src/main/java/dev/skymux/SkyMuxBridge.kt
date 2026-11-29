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

    external fun start(configJson: String): Int
    external fun statusJson(): String?
    external fun diagnosticsJson(): String?
    external fun runAbProbe(targetUrl: String?, rounds: Int): String?
    external fun lastError(): String?
    external fun stop()
}
