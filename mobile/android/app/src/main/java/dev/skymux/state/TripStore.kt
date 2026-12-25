package dev.skymux.state

import android.content.Context
import java.util.concurrent.TimeUnit

/** Keeps the trip in progress, so nothing is lost if Android ends the app, and the last one worth showing. */
internal class TripStore(context: Context) {
    private val prefs = context.applicationContext.getSharedPreferences("skymux_trip", Context.MODE_PRIVATE)

    /** The trip that this start belongs to: the one from just before a pause, or else a new one. */
    fun begin(now: Long = System.currentTimeMillis()): Trip {
        val before = Trip.parse(prefs.getString(KEY_CURRENT, null))
        val goesOn = before != null &&
            now - before.endedAt in 0..LONGEST_PAUSE_MS &&
            prefs.getLong(KEY_LANDED_AT, 0L) < before.startedAt
        return if (goesOn && before != null) before else Trip(startedAt = now, endedAt = now, onMs = 0)
    }

    fun save(trip: Trip) {
        val edit = prefs.edit().putString(KEY_CURRENT, trip.toJson())
        if (trip.isWorthShowing && replacesLast(trip)) edit.putString(KEY_LAST, trip.toJson())
        edit.apply()
    }

    /** Whatever starts from now on is another trip. */
    fun landed(now: Long = System.currentTimeMillis()) = prefs.edit().putLong(KEY_LANDED_AT, now).apply()

    /** The trip to show, while it is recent enough for anyone to care. */
    fun last(now: Long = System.currentTimeMillis()): Trip? =
        Trip.parse(prefs.getString(KEY_LAST, null))?.takeIf { now - it.endedAt in 0..shownFor(it) }

    /** Using SkyMux at the airport or at home must not take the flight's recap away. */
    private fun replacesLast(trip: Trip): Boolean {
        val last = last(trip.endedAt) ?: return true
        return trip.flight != null || last.flight == null || last.startedAt == trip.startedAt
    }

    private fun shownFor(trip: Trip): Long = if (trip.flight != null) FLIGHT_SHOWN_MS else OTHER_SHOWN_MS

    private companion object {
        const val KEY_CURRENT = "current"
        const val KEY_LAST = "last"
        const val KEY_LANDED_AT = "landed_at"

        /** Long enough to sign in to the Wi-Fi again, or to restart the phone. */
        val LONGEST_PAUSE_MS = TimeUnit.MINUTES.toMillis(45)
        val FLIGHT_SHOWN_MS = TimeUnit.DAYS.toMillis(3)
        val OTHER_SHOWN_MS = TimeUnit.DAYS.toMillis(1)
    }
}
