package dev.skymux.engine

import org.json.JSONException
import org.json.JSONObject

/** The numbers the engine reports, already free of JSON. */
internal data class EngineStatus(
    val direct: Boolean,
    val healthy: Int,
    val target: Int,
    val delayMs: Double,
    val backupWins: Long,
    val stuckReplaced: Long,
    val lookupsSaved: Long,
    val opened: Long,
    /** About how many pages and app screens were opened. */
    val pagesOpened: Long,
    val sentBytes: Long,
    val receivedBytes: Long,
    /** Sent and received over mobile data beside Wi-Fi. */
    val mobileBytes: Long,
    /** Mobile data may be used beside Wi-Fi right now. */
    val addsMobileData: Boolean,
    /** The server answered and turned this phone's pass or token away, so retrying won't help. */
    val refused: Boolean,
) {
    companion object {
        fun parse(json: String?): EngineStatus? {
            val m = try {
                JSONObject(json ?: return null)
            } catch (_: JSONException) {
                return null
            }
            return EngineStatus(
                direct = m.optString("mode") == "direct",
                healthy = m.optInt("healthy_carriers"),
                target = m.optInt("target_carriers"),
                delayMs = m.optDouble("avg_rtt_ms", 0.0),
                backupWins = m.optLong("hedged_failovers"),
                stuckReplaced = m.optLong("blackhole_evictions"),
                lookupsSaved = m.optLong("dns_cache_hits"),
                opened = m.optLong("total_streams_opened"),
                pagesOpened = m.optLong("pages_opened"),
                sentBytes = m.optLong("bytes_tx"),
                receivedBytes = m.optLong("bytes_rx"),
                mobileBytes = m.optJSONObject("extra_network")?.optLong("used_bytes") ?: 0L,
                addsMobileData = m.optJSONObject("extra_network")?.optBoolean("on") ?: false,
                refused = m.optJSONObject("last_failure")?.optString("reason") == "pass_rejected",
            )
        }
    }
}

/** True while Boost has a working connection. */
internal val EngineStatus?.canReachServer: Boolean get() = this != null && !direct && healthy > 0
