package dev.skymux.state

import java.util.concurrent.TimeUnit
import kotlin.math.abs
import org.json.JSONArray
import org.json.JSONException
import org.json.JSONObject

/** The airline and route of a flight, as far as its Wi-Fi told them. */
internal data class FlightName(val airline: String?, val route: String?) {
    val isEmpty: Boolean get() = airline == null && route == null
}

/**
 * What SkyMux did from when it was turned on until it was turned off for good, which is a flight if
 * the phone was on cabin Wi-Fi. Kept on the phone and never sent anywhere. SkyMux never learns
 * which pages were opened, so nothing here can name one.
 */
internal data class Trip(
    val startedAt: Long,
    val endedAt: Long,
    /** Shorter than from start to end when SkyMux was off in between, as during a sign-in. */
    val onMs: Long,
    /** Null when this was not a flight. */
    val flight: FlightName? = null,
    /** Bytes that arrived in each [SLICE_MS] since the start. */
    val received: List<Long> = emptyList(),
    /** About how many pages and app screens were opened. */
    val pages: Long = 0,
    /** Those of them that somebody waited for while Boost was working. */
    val boostPages: Long = 0,
    /** For each check with and without SkyMux, how many milliseconds sooner a site answered with it. */
    val checks: List<Int> = emptyList(),
    /** When the Wi-Fi came back or stuck connections were replaced, in milliseconds since the start. */
    val roughPatches: List<Long> = emptyList(),
) {
    val receivedBytes: Long get() = received.sum()

    val isWorthShowing: Boolean get() = onMs >= SHORTEST_MS

    fun toJson(): String = JSONObject()
        .put("started_at", startedAt)
        .put("ended_at", endedAt)
        .put("on_ms", onMs)
        .put("is_flight", flight != null)
        .put("airline", flight?.airline)
        .put("route", flight?.route)
        .put("received", JSONArray(received))
        .put("pages", pages)
        .put("boost_pages", boostPages)
        .put("checks", JSONArray(checks))
        .put("rough_patches", JSONArray(roughPatches))
        .toString()

    companion object {
        val SLICE_MS = TimeUnit.MINUTES.toMillis(5)
        private val SHORTEST_MS = TimeUnit.MINUTES.toMillis(10)

        fun parse(json: String?): Trip? = try {
            val trip = JSONObject(json ?: "")
            Trip(
                startedAt = trip.getLong("started_at"),
                endedAt = trip.getLong("ended_at"),
                onMs = trip.getLong("on_ms"),
                flight = if (trip.getBoolean("is_flight")) FlightName(trip.text("airline"), trip.text("route")) else null,
                received = trip.getJSONArray("received").run { List(length(), ::getLong) },
                pages = trip.getLong("pages"),
                boostPages = trip.getLong("boost_pages"),
                checks = trip.getJSONArray("checks").run { List(length(), ::getInt) },
                roughPatches = trip.getJSONArray("rough_patches").run { List(length(), ::getLong) },
            )
        } catch (_: JSONException) {
            null
        }

        private fun JSONObject.text(key: String): String? = if (isNull(key)) null else getString(key)
    }
}

/**
 * An estimate of how much less somebody waited: for each page they opened with Boost, the time that
 * a site answered sooner in the middle one of the checks. It leaves out what pages gain or lose after
 * their first answer, so it is not a measurement of those pages.
 */
internal data class TimeSaved(val perPageMs: Int, val pages: Long, val checks: Int) {
    val minutes: Long get() = TimeUnit.MILLISECONDS.toMinutes(perPageMs * pages)

    companion object {
        private const val FEWEST_CHECKS = 4

        /**
         * On recordings of plane Wi-Fi, small gains here were gains for whole pages too. On cafe
         * Wi-Fi and mobile data they weren't, so there only a large one counts.
         */
        private const val LEAST_ON_GROUND_MS = 300

        /** Null when there is no honest number: too few checks, mostly no gain, or under a minute. */
        fun of(trip: Trip): TimeSaved? {
            val checks = trip.checks.sorted()
            if (checks.size < FEWEST_CHECKS) return null
            // Three out of four checks must have shown a gain, or it could be chance.
            if (checks[checks.size / 4] <= 0) return null
            // The lower of the two in the middle, when there are two.
            val usual = checks[(checks.size - 1) / 2]
            if (trip.flight == null && usual < LEAST_ON_GROUND_MS) return null
            return TimeSaved(usual, trip.boostPages, checks.size).takeIf { it.minutes >= 1 }
        }
    }
}

/** What the engine has counted since it started. */
internal data class EngineCounts(
    val boosted: Boolean,
    val receivedBytes: Long,
    val stuckReplaced: Long,
    val pages: Long,
)

/** Adds up one trip, across every engine that runs during it. Times are in milliseconds since 1970. */
internal class TripMeter(private var trip: Trip) {
    private var last = NOTHING
    private var updatedAt = trip.endedAt
    private var lastRough = Long.MIN_VALUE

    @Synchronized
    fun trip(): Trip = trip

    /** The engine is about to run, or runs again after a pause that doesn't count. */
    @Synchronized
    fun engineStarts(now: Long) {
        last = NOTHING
        updatedAt = maxOf(updatedAt, now)
    }

    /** Call now and then, whenever [screenOn] changes, and just before the engine stops. */
    @Synchronized
    fun update(now: Long, counts: EngineCounts?, screenOn: Boolean) {
        val time = maxOf(updatedAt, now)
        trip = trip.copy(endedAt = time, onMs = trip.onMs + time - updatedAt)
        updatedAt = time
        if (counts == null) return
        val pages = grown(last.pages, counts.pages)
        val stuck = grown(last.stuckReplaced, counts.stuckReplaced)
        trip = trip.copy(
            received = received(time, grown(last.receivedBytes, counts.receivedBytes)),
            pages = trip.pages + pages,
            boostPages = trip.boostPages + if (counts.boosted && screenOn) pages else 0,
        )
        last = counts
        if (stuck > 0) roughPatch(time)
    }

    @Synchronized
    fun checked(soonerMs: Int) {
        trip = trip.copy(checks = trip.checks + soonerMs)
    }

    /** Troubles close to each other are one patch. */
    @Synchronized
    fun roughPatch(at: Long) {
        val isNew = lastRough == Long.MIN_VALUE || abs(at - lastRough) > SAME_PATCH_MS
        lastRough = maxOf(lastRough, at)
        if (isNew) trip = trip.copy(roughPatches = trip.roughPatches + maxOf(0, at - trip.startedAt))
    }

    /** The phone is on cabin Wi-Fi. What SkyMux did for long before that isn't part of the flight. */
    @Synchronized
    fun onFlight(now: Long, name: FlightName) {
        val known = trip.flight
        if (known == null && trip.onMs > BEFORE_FLIGHT_MS) {
            updatedAt = maxOf(updatedAt, now)
            trip = Trip(startedAt = updatedAt, endedAt = updatedAt, onMs = 0)
            lastRough = Long.MIN_VALUE
        }
        trip = trip.copy(flight = FlightName(name.airline ?: known?.airline, name.route ?: known?.route))
    }

    private fun received(at: Long, bytes: Long): List<Long> {
        val slice = ((at - trip.startedAt) / Trip.SLICE_MS).toInt().coerceIn(0, MOST_SLICES - 1)
        return List(maxOf(trip.received.size, slice + 1)) { i ->
            (trip.received.getOrNull(i) ?: 0) + if (i == slice) bytes else 0
        }
    }

    private fun grown(before: Long, now: Long) = maxOf(0, now - before)

    private companion object {
        val NOTHING = EngineCounts(boosted = false, receivedBytes = 0, stuckReplaced = 0, pages = 0)
        val SAME_PATCH_MS = TimeUnit.MINUTES.toMillis(3)
        val BEFORE_FLIGHT_MS = TimeUnit.MINUTES.toMillis(30)

        /** One day. Whatever comes later goes into the last one. */
        const val MOST_SLICES = 288
    }
}
