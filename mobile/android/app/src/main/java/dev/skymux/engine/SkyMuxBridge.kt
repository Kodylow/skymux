package dev.skymux.engine

import android.content.Context
import androidx.annotation.Keep
import java.io.File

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

    /** Hands the VPN interface to the engine, which owns and closes [fd] from then on, even on failure. */
    external fun attachTun(fd: Int, optionsJson: String): Int
    external fun statusJson(): String?
    external fun diagnosticsJson(): String?
    external fun runAbProbe(targetUrl: String?, rounds: Int): String?
    external fun lastError(): String?
    external fun networkEvent(event: Int)

    /**
     * Saves the page at [url] for the flight, or loads what changed in it. Returns one of the
     * `SKYMUX_SAVE_*` values in skymux.h, where 0 is success. Needs Boost on. Blocks for seconds
     * and at worst about a minute, so call it on a background thread.
     */
    external fun savePage(url: String, userAgent: String, acceptLanguage: String): Int

    /** The pages saved in the folder [dir], newest first. This and the next two need no engine. */
    external fun savedPagesJson(dir: String): String?

    /** 1 when the page opens from this phone, 0 when it is not saved. */
    external fun isPageSaved(dir: String, url: String): Int
    external fun removeSavedPage(dir: String, url: String): Int

    /** Where the engine keeps saved pages. Android leaves this folder out of backups. */
    fun savedPagesDir(context: Context): String = File(context.noBackupFilesDir, "pages").path

    external fun stop()

    /** Blocks for about a minute. The answer is described at `skymux_record_wifi` in skymux.h. */
    external fun recordWifi(dir: String, contextJson: String): String?
    external fun recordStep(): Int
    external fun stopRecording()
}
