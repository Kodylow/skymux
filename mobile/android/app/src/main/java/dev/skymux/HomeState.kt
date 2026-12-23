package dev.skymux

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
    val sentBytes: Long,
    val receivedBytes: Long,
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
                sentBytes = m.optLong("bytes_tx"),
                receivedBytes = m.optLong("bytes_rx"),
                refused = m.optJSONObject("last_failure")?.optString("reason") == "pass_rejected",
            )
        }
    }
}

/** Everything the main screen can say. The words and order are shared by every SkyMux app. */
internal enum class HomeState(
    val title: Int,
    val text: Int,
    val action: Int = 0,
    val secondAction: Int = 0,
    val icon: Int = 0,
    val failed: Boolean = false,
    val moving: Boolean = false,
) {
    PERMISSION(
        R.string.state_permission, R.string.state_permission_text,
        action = R.string.state_permission_action, icon = R.drawable.ic_alert,
    ),
    OFF(R.string.state_off, R.string.state_off_text),
    TAKEN_OVER(
        R.string.state_taken_over, R.string.state_taken_over_text,
        action = R.string.state_taken_over_action, icon = R.drawable.ic_alert,
    ),
    SIGN_IN(
        R.string.state_sign_in, R.string.state_sign_in_text,
        action = R.string.state_sign_in_action, icon = R.drawable.ic_wifi_alert,
    ),
    NO_INTERNET(R.string.state_no_internet, R.string.state_no_internet_text, icon = R.drawable.ic_wifi_off),
    FAILED(
        R.string.state_failed, R.string.state_failed_text,
        action = R.string.state_failed_action, icon = R.drawable.ic_alert, failed = true,
    ),
    STUCK(
        R.string.state_stuck, R.string.state_stuck_text,
        action = R.string.state_stuck_action, icon = R.drawable.ic_alert, failed = true,
    ),
    BOOST_FAILED(
        R.string.state_boost_failed, R.string.state_boost_failed_text,
        action = R.string.state_boost_failed_action, icon = R.drawable.ic_alert, failed = true,
    ),
    PASS_ENDED(
        R.string.state_pass_ended, R.string.state_pass_ended_text,
        action = R.string.state_boost_failed_action, secondAction = R.string.get_another, icon = R.drawable.ic_alert,
    ),
    REFUSED(
        R.string.state_refused, R.string.state_refused_text,
        action = R.string.state_refused_action, secondAction = R.string.state_boost_failed_action,
        icon = R.drawable.ic_alert, failed = true,
    ),
    CONNECTING(R.string.state_connecting, R.string.state_connecting_text, moving = true),
    RECONNECTING(
        R.string.state_reconnecting, R.string.state_reconnecting_text,
        icon = R.drawable.ic_wifi_alert, moving = true,
    ),
    SLOW(
        R.string.state_slow, R.string.state_slow_text,
        action = R.string.state_slow_action, icon = R.drawable.ic_wifi_alert,
    ),
    ON(R.string.state_on, R.string.state_on_text),
    BOOST(R.string.state_boost, R.string.state_boost_text),
}

internal enum class Internet { WORKING, NEEDS_SIGN_IN, NONE }

internal data class HomeInputs(
    val service: SkyMuxVpnService.State,
    val internet: Internet,
    val boost: Boolean,
    val engine: EngineStatus?,
    /** Only checked without Boost, which has a server that answers for it. */
    val pages: Pages = Pages.UNKNOWN,
    val waitingForSignIn: Boolean = false,
    val permissionRefused: Boolean = false,
    val takenOver: Boolean = false,
    val passEnded: Boolean = false,
)

/** Turns what the phone and the engine report into the one state to show. */
internal class HomeStateTracker {
    private var startedAt = NEVER
    private var droppedAt = NEVER
    private var offlineAt = NEVER
    private var wasHealthy = false
    private var slow = false

    /** Call when SkyMux is turned on or changes mode, so old timings don't count against it. */
    fun restart() {
        startedAt = NEVER
        droppedAt = NEVER
        offlineAt = NEVER
        wasHealthy = false
        slow = false
    }

    fun next(now: Long, input: HomeInputs): HomeState = when (input.service) {
        SkyMuxVpnService.State.DISCONNECTED -> {
            restart()
            when {
                input.permissionRefused -> HomeState.PERMISSION
                input.waitingForSignIn -> HomeState.SIGN_IN
                input.takenOver -> HomeState.TAKEN_OVER
                else -> HomeState.OFF
            }
        }
        SkyMuxVpnService.State.ERROR -> {
            restart()
            HomeState.FAILED
        }
        SkyMuxVpnService.State.CONNECTING, SkyMuxVpnService.State.CONNECTED -> running(now, input)
    }

    private fun running(now: Long, input: HomeInputs): HomeState {
        if (startedAt == NEVER) startedAt = now
        if (input.internet == Internet.NEEDS_SIGN_IN) return HomeState.SIGN_IN
        if (input.internet == Internet.NONE) {
            if (offlineAt == NEVER) offlineAt = now
            if (now - offlineAt >= SHORT_DROP_MS) {
                // Being offline is not Boost's fault, so its time limit starts again afterwards.
                startedAt = NEVER
                droppedAt = NEVER
                return HomeState.NO_INTERNET
            }
        } else {
            offlineAt = NEVER
        }
        val engine = input.engine
        return when {
            input.service == SkyMuxVpnService.State.CONNECTING || engine == null -> HomeState.CONNECTING
            input.boost && engine.direct -> HomeState.CONNECTING // Still switching over.
            input.boost -> boosting(now, engine, input.passEnded)
            else -> when (input.pages) {
                Pages.UNKNOWN -> HomeState.CONNECTING
                Pages.NO_INTERNET -> HomeState.NO_INTERNET
                Pages.STUCK -> HomeState.STUCK
                Pages.LOADING -> withoutBoost(engine)
            }
        }
    }

    private fun boosting(now: Long, engine: EngineStatus, passEnded: Boolean): HomeState {
        if (engine.healthy > 0) {
            wasHealthy = true
            droppedAt = NEVER
            return HomeState.BOOST
        }
        if (passEnded) return HomeState.PASS_ENDED
        if (engine.refused) return HomeState.REFUSED
        if (!wasHealthy) {
            return if (now - startedAt >= GIVE_UP_MS) HomeState.BOOST_FAILED else HomeState.CONNECTING
        }
        if (droppedAt == NEVER) droppedAt = now
        val down = now - droppedAt
        return when {
            down < SHORT_DROP_MS -> HomeState.BOOST
            down < GIVE_UP_MS -> HomeState.RECONNECTING
            else -> HomeState.BOOST_FAILED
        }
    }

    private fun withoutBoost(engine: EngineStatus): HomeState {
        // Two limits, so a delay near one of them doesn't make the screen flicker.
        slow = engine.delayMs >= if (slow) SLOW_ENDS_MS else SLOW_STARTS_MS
        return if (slow) HomeState.SLOW else HomeState.ON
    }

    private companion object {
        const val NEVER = -1L
        const val SHORT_DROP_MS = 2_000L
        const val GIVE_UP_MS = 20_000L
        const val SLOW_STARTS_MS = 350.0
        const val SLOW_ENDS_MS = 300.0
    }
}
