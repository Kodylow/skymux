package dev.skymux.background

import android.content.Context
import android.net.NetworkCapabilities
import android.os.Handler
import android.os.HandlerThread
import dev.skymux.engine.SkyMuxBridge
import dev.skymux.state.AppLogBuffer
import dev.skymux.state.AppPrefs
import dev.skymux.state.CredentialStore
import dev.skymux.state.EngineConfig
import dev.skymux.state.PackList
import dev.skymux.state.SavedPages

/** Loads the pages that wait, packs what is due, and says which kept pages are here. */
internal object PackRound {
    /** Takes seconds to minutes. Returns what the list holds afterwards, or null when trying again is pointless. */
    @Synchronized
    fun load(context: Context, isMetered: Boolean): PackList? {
        val before = SavedPages.readPackListNow(context)?.arrived.orEmpty()
        try {
            start(context, isMetered)
        } catch (e: Exception) {
            AppLogBuffer.log("PAGES", "Packing failed: ${e.javaClass.simpleName}")
        } catch (e: LinkageError) {
            AppLogBuffer.log("PAGES", "Packing failed: ${e.javaClass.simpleName}")
        }
        val list = SavedPages.readPackListNow(context)
        if (list == null || AppPrefs(context).passEnded()) return null
        // Pages that came earlier are in there too, because nobody has opened them yet.
        if (!before.containsAll(list.arrived)) PageNotifications.tell(context, list.arrived)
        return list
    }

    private fun start(context: Context, isMetered: Boolean) {
        val config = CredentialStore(context).loadConfig() ?: return
        CredentialStore.validateForVpnStart(config)
        val report = SavedPages.pack(context, EngineConfig.relay(context, config).toString(), isMetered)
        // Counts only: what someone reads doesn't belong in a log.
        AppLogBuffer.log("PAGES", if (report == null) "Packing did not start" else "Packing ended: $report")
    }

    fun isMetered(network: NetworkCapabilities?): Boolean =
        network?.hasCapability(NetworkCapabilities.NET_CAPABILITY_NOT_METERED) != true
}

/**
 * Loads kept pages while SkyMux is on. Android then judges the network of SkyMux's jobs by the VPN, which
 * it always counts as one that costs money, so a job that waits for Wi-Fi would never start.
 */
internal object KeptWhileOn {
    private const val RETRY_MS = 60_000L
    private val handler by lazy { Handler(HandlerThread("kept-pages").apply { start() }.looper) }

    /** The network beneath the VPN, or null while SkyMux is off or no such network may be used. */
    @Volatile
    private var beneath: NetworkCapabilities? = null

    private var isFreeWifi = false

    @Volatile
    private var isLoading = false

    fun networkChanged(context: Context, network: NetworkCapabilities?) {
        val before = beneath
        val now = network?.takeIf {
            it.hasCapability(NetworkCapabilities.NET_CAPABILITY_VALIDATED) &&
                it.hasCapability(NetworkCapabilities.NET_CAPABILITY_NOT_ROAMING)
        }
        beneath = now
        // Without a network nothing loads anyway, and stopping would drop the stories that are here.
        if (network != null) {
            chooseNextPages(context, network.hasTransport(NetworkCapabilities.TRANSPORT_WIFI) && !PackRound.isMetered(network))
        }
        // Android also reports each change of the signal strength.
        if ((before == null) == (now == null) && PackRound.isMetered(before) == PackRound.isMetered(now)) return
        if (isLoading) SkyMuxBridge.stopPacking()
        if (now != null) listChanged(context)
    }

    /** SkyMux is off now, and the next network may be another one. */
    fun ended(context: Context) {
        networkChanged(context, null)
        chooseNextPages(context, false)
    }

    /**
     * Lets the engine load the next stories if the person turned that on, on Wi-Fi that costs nothing.
     * Called from several threads, so one at a time: the engine must hear the last choice last.
     */
    @Synchronized
    fun chooseNextPages(context: Context, nowOnFreeWifi: Boolean? = null) {
        isFreeWifi = nowOnFreeWifi ?: isFreeWifi
        try {
            SkyMuxBridge.loadNextPages(isFreeWifi && AppPrefs(context).loadsNextPages)
        } catch (e: LinkageError) {
            AppLogBuffer.log("PAGES", "Next pages failed: ${e.javaClass.simpleName}")
        }
    }

    /** Loads what may load now, if SkyMux is on. */
    fun listChanged(context: Context) {
        val app = context.applicationContext
        handler.removeCallbacksAndMessages(null)
        handler.post { loadKept(app) }
    }

    private fun loadKept(app: Context) {
        val isMetered = PackRound.isMetered(beneath ?: return)
        if (SavedPages.readPackListNow(app)?.canLoadKept(isMetered) != true) return
        isLoading = true
        val list = PackRound.load(app, isMetered)
        isLoading = false
        // The engine waits longer after each failure, and a round without a page that is due does nothing.
        if (list?.canLoadKept(isMetered) == true) handler.postDelayed({ loadKept(app) }, RETRY_MS)
    }
}
