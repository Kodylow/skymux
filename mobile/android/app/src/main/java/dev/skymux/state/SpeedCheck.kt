package dev.skymux.state

import dev.skymux.engine.SkyMuxBridge
import org.json.JSONException
import org.json.JSONObject

/** Measured page-load times. Exists only when every load, both ways, really returned a page. */
internal data class SpeedResult(val withoutMs: Double, val withMs: Double, val rounds: Int) {
    /** How many times sooner pages start with SkyMux. */
    val ratio: Double get() = withoutMs / withMs

    val isBetter: Boolean get() = ratio >= WORTH_CLAIMING

    companion object {
        /** Smaller gains are within the noise of a few page loads. */
        private const val WORTH_CLAIMING = 1.1

        fun parse(json: String?): SpeedResult? = try {
            val run = JSONObject(json ?: "")
            val without = time(run.getJSONObject("baseline_direct"))
            val with = time(run.getJSONObject("skymux_socks_e2e"))
            if (without == null || with == null) null else SpeedResult(without, with, run.getInt("rounds"))
        } catch (_: JSONException) {
            null
        }

        /** Null if any load failed or came back empty: a closed connection is fast, but proves nothing. */
        private fun time(stats: JSONObject): Double? {
            val complete = stats.optInt("ok") > 0 && stats.optInt("ok") == stats.optInt("total") && stats.optLong("bytes") > 0
            return stats.optDouble("p50_ms", 0.0).takeIf { complete && it > 0.0 }
        }
    }
}

internal object SpeedCheck : LongTask<SpeedCheck.State>(State.Ready) {
    sealed interface State {
        data object Ready : State
        data object Checking : State
        data object Failed : State
        data class Finished(val result: SpeedResult, val boosted: Boolean) : State
    }

    private const val BOOST_ROUNDS = 3

    // Without Boost, SkyMux keeps a spare connection to a site it has just used, so a second load
    // would look far quicker than a first visit really is.
    private const val DIRECT_ROUNDS = 1

    fun start(boosted: Boolean) {
        if (state == State.Checking) return
        run(during = State.Checking) {
            val json = SkyMuxBridge.runAbProbe(null, if (boosted) BOOST_ROUNDS else DIRECT_ROUNDS)
            if (json == null) AppLogBuffer.log("SPEED", "Check failed: ${SkyMuxBridge.lastError()}")
            val result = SpeedResult.parse(json)
            if (result == null) State.Failed else State.Finished(result, boosted)
        }
    }

    /** An old result says nothing about the Wi-Fi the phone is on now. */
    fun forget() {
        if (state != State.Checking) set(State.Ready)
    }
}
