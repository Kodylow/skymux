package dev.skymux.state

import android.content.Context
import android.content.SharedPreferences
import android.util.Log
import dev.skymux.engine.SkyMuxBridge
import dev.skymux.engine.VpnState
import java.net.IDN
import java.net.URI
import org.json.JSONArray

/**
 * Sites the person chose to open without Boost, because some turn away visitors that come through a
 * server. They see the phone's own address, so only the person adds one, after being told so.
 */
internal class DirectSites(context: Context) {
    private val prefs: SharedPreferences =
        context.applicationContext.getSharedPreferences("skymux_direct_sites", Context.MODE_PRIVATE)

    val all: List<String> get() = prefs.getStringSet(KEY, null).orEmpty().sorted()

    fun add(site: String) = save(all + site)

    fun remove(site: String) = save(all - site)

    fun toJson(): JSONArray = JSONArray(all)

    /** The chosen site that [host] belongs to, if any. */
    fun covering(host: String): String? = covering(all, host)

    private fun save(sites: List<String>) {
        prefs.edit().putStringSet(KEY, sites.toSet()).apply()
        // Turning SkyMux on reads the list by itself.
        if (!VpnState.isOn) return
        val json = toJson().toString()
        Background.execute {
            if (SkyMuxBridge.setDirectSites(json) != 0) Log.w("SkyMux", "The engine refused the list of sites")
        }
    }

    companion object {
        private const val KEY = "sites"
        private val NAME = Regex("""(?:[a-z0-9-]+\.)+[a-z][a-z0-9-]*""")

        fun covering(sites: List<String>, host: String): String? =
            sites.firstOrNull { host == it || host.endsWith(".$it") }

        /** The site a typed name or a page's address stands for, or null if it isn't one. */
        fun siteOf(text: String): String? = try {
            val typed = text.trim()
            val address = if ("://" in typed) typed else "https://$typed"
            val authority = URI(address.substringBefore('?').substringBefore('#')).rawAuthority.orEmpty()
            val host = authority.substringAfterLast('@').substringBefore(':').removeSuffix(".")
            IDN.toASCII(host).lowercase().removePrefix("www.").takeIf(NAME::matches)
        } catch (_: Exception) { // Neither a name nor an address.
            null
        }
    }
}
