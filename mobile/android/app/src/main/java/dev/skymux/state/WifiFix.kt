package dev.skymux.state

import android.content.Context
import android.net.TrafficStats
import dev.skymux.engine.SkyMuxBridge
import java.net.Inet4Address
import org.json.JSONArray
import org.json.JSONException
import org.json.JSONObject

/** One thing that slows the internet down, in the native library's words. */
internal data class SlowCause(val name: String, val title: String, val explanation: String, val advice: String)

/** What the check found, worst cause first, and what SkyMux could do about it. */
internal data class FixResult(
    val causes: List<SlowCause>,
    /** False when the network blocked part of the check. */
    val isComplete: Boolean,
    /** What was tried, if anything. */
    val fix: Fix?,
    /** Boost fits what was found, but there is no server to try it with. */
    val boostMayHelp: Boolean,
    /** Seconds to open the test page. */
    val pageWithout: Double?,
    val pageWith: Double?,
    val isBetter: Boolean,
    val wifiMs: Double?,
    val internetMs: Double?,
    val busyMs: Double?,
    val downloadMbps: Double?,
    val uploadMbps: Double?,
) {
    enum class Fix(val key: String) {
        BOOST("turn_on_boost"),
        FAST_NAMES("fast_names"),
        SKYMUX("turn_on"),
    }

    companion object {
        /** Null if [json] isn't a finished check. */
        fun parse(json: JSONObject): FixResult? = try {
            val causes = json.getJSONArray("findings")
            val fix = json.text("tried")
            FixResult(
                causes = List(causes.length()) { causes.getJSONObject(it).toCause() },
                isComplete = json.getBoolean("is_complete"),
                fix = Fix.entries.find { it.key == fix },
                boostMayHelp = json.getBoolean("boost_may_help"),
                pageWithout = json.number("page_without"),
                pageWith = json.number("page_with"),
                isBetter = json.getBoolean("is_better"),
                wifiMs = json.number("wifi_ms"),
                internetMs = json.number("internet_ms"),
                busyMs = json.number("busy_ms"),
                downloadMbps = json.number("download_mbps"),
                uploadMbps = json.number("upload_mbps"),
            )
        } catch (_: JSONException) {
            null
        }

        private fun JSONObject.toCause() =
            SlowCause(getString("cause"), getString("title"), getString("explanation"), getString("you"))

        private fun JSONObject.number(key: String): Double? = if (isNull(key)) null else getDouble(key)

        private fun JSONObject.text(key: String): String? = if (isNull(key)) null else getString(key)
    }
}

/** Finds out why the internet is slow, with the native library. */
internal object WifiFix : LongTask<WifiFix.State>(State.Ready) {
    sealed interface State {
        data object Ready : State
        data object Checking : State
        data object Failed : State

        /** Stopped because the screen went away. */
        data object Left : State

        /** [before] is the last result on this screen, to show whether a change helped. */
        data class Finished(val result: FixResult, val before: FixResult?) : State
    }

    private const val COUNT_EVERY_MS = 100L

    /** What to show instead of a failure, once someone or something has stopped the check. */
    @Volatile
    private var stoppedAs: State? = null
    private var last: FixResult? = null

    fun start(context: Context) {
        if (state == State.Checking) return
        val app = context.applicationContext
        val before = last
        stoppedAs = null
        run(during = State.Checking) {
            val result = try {
                check(app)
            } catch (e: LinkageError) {
                AppLogBuffer.log("FIX", "Native engine is missing: $e")
                null
            }
            when {
                result != null -> State.Finished(result, before).also { last = result }
                else -> stoppedAs ?: State.Failed
            }
        }
    }

    fun stop() = stop(State.Ready)

    /** Android slows apps down in the background, which would look like slow Wi-Fi. */
    fun leave() = stop(State.Left)

    private fun stop(next: State) {
        if (state != State.Checking) return
        stoppedAs = next
        SkyMuxBridge.stopFixing()
    }

    /** An old result says nothing about the Wi-Fi the phone is on now. */
    fun forget() {
        if (state == State.Checking) return
        last = null
        set(State.Ready)
    }

    /** Blocks for up to a minute. Null if it failed, was stopped or is running already. */
    fun check(context: Context): FixResult? {
        val counting = Thread({ countTraffic() }, "skymux-traffic").apply { isDaemon = true }
        counting.start()
        val answer = try {
            SkyMuxBridge.fix(options(context).toString())
        } finally {
            counting.interrupt()
        }
        if (answer == null) AppLogBuffer.log("FIX", "Failed: ${SkyMuxBridge.lastError()}")
        return FixResult.parse(JSONObject(answer ?: "{}"))
    }

    private fun countTraffic() {
        try {
            while (true) {
                SkyMuxBridge.fixTraffic(TrafficStats.getTotalRxBytes(), TrafficStats.getTotalTxBytes())
                Thread.sleep(COUNT_EVERY_MS)
            }
        } catch (_: InterruptedException) {
            // The check is over.
        }
    }

    private fun options(context: Context) = JSONObject().apply {
        val link = RealNetwork.link(context)
        // The answer to "where does everything go" is the router.
        val router = link?.routes?.firstOrNull { it.isDefaultRoute && it.gateway is Inet4Address }?.gateway
        put("router", router?.takeUnless { it.isAnyLocalAddress }?.hostAddress ?: JSONObject.NULL)
        // A provider chosen as Private DNS answers instead of the network's own servers. Link-local
        // servers need an interface name, which the engine doesn't take.
        val names = link?.takeUnless(RealNetwork::hasPrivateDns)?.dnsServers.orEmpty()
            .filterNot { it.isLinkLocalAddress }
        put("name_servers", JSONArray(names.map { it.hostAddress }))
        RealNetwork.wifi(context)?.let { wifi ->
            val radio = JSONObject()
            // Android answers with these when it doesn't know.
            if (wifi.rssi in -120..-1) radio.put("signal_dbm", wifi.rssi)
            if (wifi.frequency > 0) radio.put("frequency_mhz", wifi.frequency)
            put("wifi", radio)
        }
        // A damaged server setup must not keep anyone from checking their Wi-Fi.
        val server = try {
            CredentialStore(context).loadConfig()?.also { CredentialStore.validateForVpnStart(it) }
        } catch (e: RuntimeException) {
            AppLogBuffer.log("FIX", "Checking without the server: ${e.message}")
            null
        }
        put("config", server?.let { EngineConfig.relay(context, it) } ?: JSONObject.NULL)
    }
}
