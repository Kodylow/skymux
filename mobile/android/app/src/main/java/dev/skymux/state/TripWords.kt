package dev.skymux.state

import android.content.Context
import android.icu.text.MeasureFormat
import android.icu.util.Measure
import android.icu.util.MeasureUnit
import android.text.format.Formatter
import dev.skymux.R
import java.text.NumberFormat
import java.util.Locale
import java.util.concurrent.TimeUnit

/** Says a trip in words, the same on the main screen, in the recap and on the picture. */
internal class TripWords(private val context: Context, val trip: Trip) {
    val saved: TimeSaved? = TimeSaved.of(trip)

    /** The one line about it on the main screen. */
    val line: String
        get() {
            val isFlight = trip.flight != null
            return if (saved != null) {
                context.getString(if (isFlight) R.string.trip_line_flight_saved else R.string.trip_line_saved, minutes(saved.minutes))
            } else {
                context.getString(if (isFlight) R.string.trip_line_flight else R.string.trip_line, timeOn)
            }
        }

    /** The large number, and what it is. */
    val headline: String get() = saved?.let { about(minutes(it.minutes)) } ?: timeOn
    val headlineText: String
        get() = context.getString(
            when {
                saved != null -> R.string.trip_less_waiting
                trip.flight != null -> R.string.trip_in_the_air
                else -> R.string.trip_with_skymux
            },
        )

    val timeOn: String get() = minutes(TimeUnit.MILLISECONDS.toMinutes(trip.onMs))

    /** From start to end, which is what the picture's time line shows. */
    val length: String get() = minutes(TimeUnit.MILLISECONDS.toMinutes(trip.endedAt - trip.startedAt))

    /** Values with their labels, leaving out what there is nothing to say about. */
    val facts: List<Pair<String, String>>
        get() = buildList {
            if (saved != null) add(timeOn to context.getString(R.string.trip_with_skymux))
            if (trip.pages > 0) add(about(number(trip.pages)) to plural(R.plurals.trip_pages, trip.pages))
            if (trip.receivedBytes >= SMALLEST_BYTES) {
                add(Formatter.formatShortFileSize(context, trip.receivedBytes) to context.getString(R.string.trip_received))
            }
            val rough = trip.roughPatches.size.toLong()
            if (rough > 0) add(number(rough) to plural(R.plurals.trip_rough, rough))
        }

    /** How the estimate came about, or why there is none. */
    val explanation: String
        get() = when {
            saved != null -> context.getString(
                R.string.trip_how,
                number(saved.checks.toLong()),
                seconds(saved.perPageMs),
                number(saved.pages),
                minutes(saved.minutes),
            )
            trip.boostPages == 0L -> context.getString(R.string.trip_no_estimate_boost)
            else -> context.getString(R.string.trip_no_estimate)
        }

    /** The small print on the picture, which others see without the explanation. */
    val source: String?
        get() = saved?.let {
            context.resources.getQuantityString(R.plurals.trip_estimated, it.checks, number(it.checks.toLong()))
        }

    val flightName: String?
        get() = trip.flight?.let { listOfNotNull(it.airline, it.route) }?.takeIf { it.isNotEmpty() }?.joinToString(" · ")

    /** All that the picture shows, for people who can't see it. */
    fun spoken(withFlight: Boolean): String = listOfNotNull(
        if (withFlight) flightName else null,
        "$headline $headlineText",
        *facts.map { (value, label) -> "$value $label" }.toTypedArray(),
        source,
    ).joinToString(". ")

    private fun about(value: String): String = context.getString(R.string.trip_about, value)

    private fun number(value: Long): String = NumberFormat.getIntegerInstance(Locale.getDefault()).format(value)

    private fun plural(id: Int, count: Long): String =
        context.resources.getQuantityString(id, count.coerceAtMost(Int.MAX_VALUE.toLong()).toInt())

    private fun seconds(ms: Int): String = MeasureFormat.getInstance(Locale.getDefault(), MeasureFormat.FormatWidth.WIDE)
        .formatMeasures(Measure(Math.round(ms / 100.0) / 10.0, MeasureUnit.SECOND))

    private fun minutes(all: Long): String {
        val parts = listOf(
            Measure(all / MINUTES_IN_HOUR, MeasureUnit.HOUR),
            Measure(all % MINUTES_IN_HOUR, MeasureUnit.MINUTE),
        ).filter { it.number.toLong() > 0 }
        return MeasureFormat.getInstance(Locale.getDefault(), MeasureFormat.FormatWidth.SHORT)
            .formatMeasures(*parts.toTypedArray())
    }

    private companion object {
        const val MINUTES_IN_HOUR = 60L
        const val SMALLEST_BYTES = 1_000_000L
    }
}
