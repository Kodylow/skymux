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
     * Lets the running engine use a second network, or stops that when [optionsJson] is null. The
     * options are described at `skymux_use_extra_network` in skymux.h. Returns 0 on success.
     */
    external fun useExtraNetwork(optionsJson: String?): Int

    /** Replaces the sites that skip the server, as a JSON array of names. Returns 0 on success. */
    external fun setDirectSites(sitesJson: String): Int

    /** Names the network's own DNS servers, as a JSON array of addresses. Returns 0 on success. */
    external fun useDnsServers(serversJson: String): Int

    /** Starts or stops asking Cloudflare for website addresses without Boost. Off after every [start]. */
    external fun useFastNames(on: Boolean)

    /** Starts or stops loading the stories that an open Express page links to. Off after every [start]. */
    external fun loadNextPages(on: Boolean)

    /** Starts or stops trying settings and sharing how they did, in the running engine. */
    external fun shareLearning(share: Boolean)

    /** Where the engine keeps what the server found to work best. Android leaves it out of backups. */
    fun lessonFile(context: Context): String = File(context.noBackupFilesDir, "lesson").path

    /** Where the engine keeps what checks found until it reaches the server. */
    fun waitingResults(context: Context): File = File(context.noBackupFilesDir, "checkups")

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

    /** A saved page as described at `skymux_saved_page_json` in skymux.h, or null when it is gone. Needs no engine. */
    external fun savedPageJson(dir: String, url: String): String?

    /**
     * Writes the page at [url], or all that someone asked for if it is null, to the file [path] for another device.
     * Returns 0 on success. This and the next one need no engine.
     */
    external fun sendPages(dir: String, url: String?, path: String): Int

    /** Keeps the pages in the file [path]. The answer is described at `skymux_receive_pages` in skymux.h. */
    external fun receivePages(dir: String, path: String): String?

    /** What SkyMux packs by itself in the folder [dir]. This and the next one need no engine. */
    external fun packJson(dir: String): String?

    /** Changes that. [changeJson] is described at `skymux_pack_change` in skymux.h. Returns 0 on success. */
    external fun packChange(dir: String, changeJson: String): Int

    /**
     * Loads what is due over connections of its own, whether or not SkyMux is on. [configJson] is the
     * one for [start]. Blocks for as long as it takes, which can be minutes.
     */
    external fun pack(configJson: String, userAgent: String, acceptLanguage: String, isMetered: Boolean): String?
    external fun stopPacking()

    /** Where the engine keeps saved pages. Android leaves this folder out of backups. */
    fun savedPagesDir(context: Context): String = File(context.noBackupFilesDir, "pages").path

    external fun stop()

    /** Blocks for about a minute. The answer is described at `skymux_record_wifi` in skymux.h. */
    external fun recordWifi(dir: String, contextJson: String): String?
    external fun recordStep(): Int
    external fun stopRecording()

    /** Blocks for up to a minute. Options and answer are described at `skymux_fix` in skymux.h. */
    external fun fix(optionsJson: String): String?
    external fun fixStep(): Int
    external fun stopFixing()

    /** All bytes this phone has moved so far, so that [fix] notices apps that load in the background. */
    external fun fixTraffic(received: Long, sent: Long)
}
