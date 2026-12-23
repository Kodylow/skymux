package dev.skymux.state

import dev.skymux.engine.EngineStatus
import java.util.concurrent.TimeUnit
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test

class TripMeterTest {
    private val meter = TripMeter()

    private fun minutes(count: Long) = TimeUnit.MINUTES.toMillis(count)

    private fun status(received: Long, replaced: Long) =
        EngineStatus.parse("""{"bytes_rx":$received,"blackhole_evictions":$replaced}""")

    @Test
    fun `adds up every engine of one trip`() {
        meter.start(now = 0)
        meter.add(status(received = 500, replaced = 3))
        // Switching Boost starts another engine, which is still the same trip.
        meter.start(now = minutes(60))
        meter.add(status(received = 200, replaced = 1))
        assertEquals(Trip(130, 700, 4), meter.finish(minutes(130)))
    }

    @Test
    fun `a new trip starts from zero`() {
        meter.start(now = 0)
        meter.add(status(received = 500, replaced = 3))
        meter.finish(minutes(30))
        assertNull(meter.finish(minutes(31)))

        meter.start(minutes(100))
        assertEquals(Trip(15, 0, 0), meter.finish(minutes(115)))
    }

    @Test
    fun `a few minutes are not a trip`() {
        meter.start(now = 0)
        assertNull(meter.finish(minutes(9)))
    }

    @Test
    fun `an engine without an answer changes nothing`() {
        meter.start(now = 0)
        meter.add(null)
        assertEquals(Trip(20, 0, 0), meter.finish(minutes(20)))
    }
}
