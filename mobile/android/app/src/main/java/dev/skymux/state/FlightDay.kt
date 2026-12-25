package dev.skymux.state

import android.content.Context
import java.util.concurrent.TimeUnit

/** What has to be right before someone boards. */
internal enum class FlightTask { TEST, PAGES, PASS, CABIN }

/** What the phone knows about being ready to fly. */
internal data class FlightFacts(
    val testedAtMs: Long,
    val hasBoost: Boolean,
    /** Zero when there is no pass, such as with someone's own server. */
    val passEndsAtMs: Long,
    val saved: List<SavedPage>,
    val pack: PackList?,
    /** False when SkyMux should ask in the cabin but may not show notifications. */
    val canAskInCabin: Boolean,
) {
    /** The pages packed for a flight. Kept ones are for reading once, and nothing brings them up to date. */
    val pages: List<SavedPage> get() = saved.filterNot { it.isKept }

    /** When the pages were last brought up to date, or null without pages. */
    val pagesUpdatedAtMs: Long?
        get() {
            val oldest = pages.minOfOrNull { it.savedAtMs } ?: return null
            // A round of packing looks at every page, and leaves unchanged ones as they were.
            return maxOf(oldest, pack?.takeIf { it.choices.isOn && it.problem == null }?.packedAtMs ?: 0L)
        }

    fun left(nowMs: Long): Set<FlightTask> = buildSet {
        if (nowMs - testedAtMs !in 0..TEST_COUNTS_MS) add(FlightTask.TEST)
        // Without Boost there is no server to load pages, and SkyMux works without it.
        if (hasBoost && nowMs - (pagesUpdatedAtMs ?: 0L) > PAGES_COUNT_MS) add(FlightTask.PAGES)
        if (hasBoost && passEndsAtMs in 1..nowMs) add(FlightTask.PASS)
        if (!canAskInCabin) add(FlightTask.CABIN)
    }

    private companion object {
        val TEST_COUNTS_MS = TimeUnit.DAYS.toMillis(2)
        val PAGES_COUNT_MS = TimeUnit.DAYS.toMillis(1)
    }
}

/** What the "Get ready to fly" screen remembers. It stays on this phone. */
internal class FlightDay(context: Context) {
    private val prefs = context.applicationContext.getSharedPreferences("skymux_flight_day", Context.MODE_PRIVATE)

    /** The flight or airline, as it was typed. */
    var flight: String
        get() = prefs.getString("flight", null).orEmpty()
        set(value) = prefs.edit().putString("flight", value).apply()

    val testedAtMs: Long get() = prefs.getLong("tested_at", 0L)
    val testedWithBoost: Boolean get() = prefs.getBoolean("tested_with_boost", false)

    fun saveTest(withBoost: Boolean, nowMs: Long = System.currentTimeMillis()) = prefs.edit()
        .putLong("tested_at", nowMs)
        .putBoolean("tested_with_boost", withBoost)
        .apply()
}
