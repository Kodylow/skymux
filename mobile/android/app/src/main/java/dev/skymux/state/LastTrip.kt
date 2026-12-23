package dev.skymux.state

import android.content.Context
import android.icu.text.MeasureFormat
import android.icu.util.Measure
import android.icu.util.MeasureUnit
import android.text.format.Formatter
import dev.skymux.R
import dev.skymux.engine.EngineStatus
import java.util.Locale
import java.util.concurrent.TimeUnit

/** What SkyMux did the last time it was on. Kept on the phone and never sent anywhere. */
internal data class Trip(val minutes: Long, val receivedBytes: Long, val stuckReplaced: Long)

/** Adds up one trip. The engine counts from zero again each time it starts, such as when Boost is switched. */
internal class TripMeter {
    private var startedAt: Long? = null
    private var receivedBytes = 0L
    private var stuckReplaced = 0L

    @get:Synchronized
    val isRunning: Boolean get() = startedAt != null

    @Synchronized
    fun start(now: Long) {
        if (startedAt == null) startedAt = now
    }

    /** Call once for each engine, just before it stops. */
    @Synchronized
    fun add(status: EngineStatus?) {
        if (startedAt == null || status == null) return
        receivedBytes += status.receivedBytes
        stuckReplaced += status.stuckReplaced
    }

    /** The finished trip, or null when it was too short to say anything about. */
    @Synchronized
    fun finish(now: Long): Trip? {
        val minutes = TimeUnit.MILLISECONDS.toMinutes(now - (startedAt ?: return null))
        val trip = Trip(minutes, receivedBytes, stuckReplaced)
        startedAt = null
        receivedBytes = 0
        stuckReplaced = 0
        return trip.takeIf { minutes >= SHORTEST_MINUTES }
    }

    private companion object {
        const val SHORTEST_MINUTES = 10L
    }
}

internal class LastTrip(context: Context) {
    private val app = context.applicationContext
    private val prefs = app.getSharedPreferences("skymux_last_trip", Context.MODE_PRIVATE)

    fun save(trip: Trip, nowMs: Long = System.currentTimeMillis()) = prefs.edit()
        .putLong("minutes", trip.minutes)
        .putLong("received", trip.receivedBytes)
        .putLong("replaced", trip.stuckReplaced)
        .putLong("ended_at", nowMs)
        .apply()

    /** One line about the last trip, or null when there was none in the past day. */
    fun summary(nowMs: Long = System.currentTimeMillis()): String? {
        if (nowMs - prefs.getLong("ended_at", 0L) !in 0..SHOWN_FOR_MS) return null
        val received = prefs.getLong("received", 0L)
        val replaced = prefs.getLong("replaced", 0L).toInt()
        return listOfNotNull(
            app.getString(R.string.last_trip_time, duration(prefs.getLong("minutes", 0L))),
            if (received < SMALLEST_BYTES) null
            else app.getString(R.string.last_trip_received, Formatter.formatShortFileSize(app, received)),
            if (replaced == 0) null
            else app.resources.getQuantityString(R.plurals.last_trip_replaced, replaced, replaced),
        ).joinToString(" · ")
    }

    private fun duration(minutes: Long): String {
        val parts = listOf(
            Measure(minutes / MINUTES_IN_HOUR, MeasureUnit.HOUR),
            Measure(minutes % MINUTES_IN_HOUR, MeasureUnit.MINUTE),
        ).filter { it.number.toLong() > 0 }
        return MeasureFormat.getInstance(Locale.getDefault(), MeasureFormat.FormatWidth.SHORT)
            .formatMeasures(*parts.toTypedArray())
    }

    private companion object {
        val SHOWN_FOR_MS = TimeUnit.DAYS.toMillis(1)
        const val MINUTES_IN_HOUR = 60L
        const val SMALLEST_BYTES = 1_000_000L
    }
}
