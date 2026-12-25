package dev.skymux.state

import java.util.concurrent.TimeUnit
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class TripTest {
    private val meter = TripMeter(Trip(startedAt = 0, endedAt = 0, onMs = 0))

    private fun minutes(count: Long) = TimeUnit.MINUTES.toMillis(count)

    private fun counts(received: Long = 0, stuck: Long = 0, pages: Long = 0, boosted: Boolean = true) =
        EngineCounts(boosted, received, stuck, pages)

    @Test
    fun `adds up every engine of one trip`() {
        meter.engineStarts(0)
        meter.update(minutes(1), counts(received = 300, pages = 2), screenOn = true)
        meter.update(minutes(7), counts(received = 500, pages = 5), screenOn = true)
        // Switching Boost starts another engine, which counts from zero.
        meter.engineStarts(minutes(7))
        meter.update(minutes(12), counts(received = 200, pages = 4, boosted = false), screenOn = true)
        val trip = meter.trip()
        assertEquals(listOf(300L, 200L, 200L), trip.received)
        assertEquals(9, trip.pages)
        assertEquals(5, trip.boostPages)
        assertEquals(minutes(12), trip.onMs)
    }

    @Test
    fun `pages with the screen off count as opened but not as waited for`() {
        meter.update(minutes(1), counts(pages = 3), screenOn = true)
        meter.update(minutes(2), counts(pages = 8), screenOn = false)
        assertEquals(8, meter.trip().pages)
        assertEquals(3, meter.trip().boostPages)
    }

    @Test
    fun `a pause is not time with SkyMux on`() {
        meter.update(minutes(20), counts(), screenOn = true)
        meter.engineStarts(minutes(50))
        meter.update(minutes(60), counts(), screenOn = true)
        assertEquals(minutes(30), meter.trip().onMs)
        assertEquals(minutes(60), meter.trip().endedAt)
    }

    @Test
    fun `troubles close to each other are one rough patch`() {
        meter.update(minutes(10), counts(stuck = 4), screenOn = true)
        meter.update(minutes(11), counts(stuck = 6), screenOn = true)
        meter.roughPatch(minutes(12))
        meter.update(minutes(30), counts(stuck = 6), screenOn = true)
        meter.roughPatch(minutes(40))
        assertEquals(listOf(minutes(10), minutes(40)), meter.trip().roughPatches)
    }

    @Test
    fun `a flight begins when its Wi-Fi is found and keeps what is known about it`() {
        meter.update(minutes(5), counts(received = 10), screenOn = true)
        meter.onFlight(minutes(5), FlightName("Delta", null))
        meter.onFlight(minutes(6), FlightName(null, "SEA→JFK"))
        assertEquals(FlightName("Delta", "SEA→JFK"), meter.trip().flight)
        assertEquals(listOf(0L, 10L), meter.trip().received)
    }

    @Test
    fun `hours at home before a flight are not part of it`() {
        meter.update(minutes(300), counts(received = 10, pages = 9), screenOn = true)
        meter.checked(500)
        meter.onFlight(minutes(300), FlightName("Delta", null))
        meter.update(minutes(320), counts(received = 25, pages = 10), screenOn = true)
        val trip = meter.trip()
        assertEquals(minutes(300), trip.startedAt)
        assertEquals(minutes(20), trip.onMs)
        assertEquals(15, trip.receivedBytes)
        assertEquals(1, trip.pages)
        assertTrue(trip.checks.isEmpty())
    }

    @Test
    fun `survives being saved`() {
        val trip = Trip(5, 900, 800, FlightName("Delta", null), listOf(1, 2), 3, 2, listOf(-4, 5), listOf(6))
        assertEquals(trip, Trip.parse(trip.toJson()))
        assertNull(Trip.parse(trip.copy(flight = null).toJson())?.flight)
        assertNull(Trip.parse(null))
        assertNull(Trip.parse("{}"))
        assertFalse(trip.isWorthShowing)
    }

    private fun saved(pages: Long, vararg checks: Int) =
        TimeSaved.of(Trip(0, 1, 1, boostPages = pages, checks = checks.toList()))

    @Test
    fun `time saved is the middle check for each page`() {
        assertEquals(TimeSaved(perPageMs = 600, pages = 200, checks = 5), saved(200, 900, 600, 500, 700, 100))
        assertEquals(2L, saved(200, 900, 600, 500, 700, 100)?.minutes)
        // Between two in the middle, the smaller gain.
        assertEquals(500, saved(200, 400, 500, 700, 9000)?.perPageMs)
    }

    @Test
    fun `no time is claimed without good evidence`() {
        assertNull("three checks", saved(200, 900, 900, 900))
        assertNull("half of them without a gain", saved(200, 900, 900, 0, -50))
        assertNull("under a minute", saved(50, 900, 900, 900, 900))
        assertNull("no pages", saved(0, 900, 900, 900, 900))
    }

    @Test
    fun `small gains count on a flight only`() {
        val trip = Trip(0, 1, 1, boostPages = 1000, checks = List(8) { 140 })
        assertNull(TimeSaved.of(trip))
        assertEquals(2L, TimeSaved.of(trip.copy(flight = FlightName(null, null)))?.minutes)
    }
}
