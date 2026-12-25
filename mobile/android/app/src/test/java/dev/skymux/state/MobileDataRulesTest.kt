package dev.skymux.state

import dev.skymux.engine.EngineStatus
import dev.skymux.flight.FlightCheck
import dev.skymux.flight.FlightContext
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class MobileDataRulesTest {
    private val ready = MobileDataRules.Phone(
        turnedOn = true,
        isUsedUp = false,
        flightMode = false,
        dataSaver = false,
        onWifi = true,
        msSinceWifi = null,
    )

    private fun used(bytes: Long) = EngineStatus.parse("""{"extra_network":{"on":true,"used_bytes":$bytes}}""")

    @Test
    fun `mobile data needs a yes, room under the limit, and no flight mode`() {
        assertTrue(MobileDataRules.mayUse(ready))
        assertFalse(MobileDataRules.mayUse(ready.copy(turnedOn = false)))
        assertFalse(MobileDataRules.mayUse(ready.copy(isUsedUp = true)))
        assertFalse(MobileDataRules.mayUse(ready.copy(flightMode = true)))
        assertFalse(MobileDataRules.mayUse(ready.copy(dataSaver = true)))
    }

    @Test
    fun `the engine says when it adds mobile data`() {
        assertTrue(used(0)!!.addsMobileData)
        assertFalse(EngineStatus.parse("""{"extra_network":{"on":false}}""")!!.addsMobileData)
        assertFalse(EngineStatus.parse("{}")!!.addsMobileData)
    }

    @Test
    fun `it stays for a moment after Wi-Fi is lost, but not in flight mode`() {
        val lost = ready.copy(onWifi = false, msSinceWifi = 1_000)
        assertTrue(MobileDataRules.mayUse(lost))
        assertFalse(MobileDataRules.mayUse(lost.copy(flightMode = true)))
        assertFalse(MobileDataRules.mayUse(lost.copy(msSinceWifi = MobileDataRules.AFTER_WIFI_MS)))
        // Without Wi-Fi, the phone uses mobile data anyway.
        assertFalse(MobileDataRules.mayUse(ready.copy(onWifi = false)))
    }

    @Test
    fun `cabin, satellite and unclear Wi-Fi keep mobile data off`() {
        fun onGround(flight: FlightContext, conclusive: Boolean = true) =
            MobileDataRules.isOnGround(FlightCheck(flight, conclusive))
        assertTrue(onGround(FlightContext()))
        assertFalse(onGround(FlightContext(), conclusive = false))
        assertFalse(onGround(FlightContext(airline = "Delta")))
        assertFalse(onGround(FlightContext(provider = "Viasat GEO", isGeoSatellite = true)))
    }

    @Test
    fun `every byte counts once, across engines`() {
        val meter = MobileDataMeter()
        meter.start()
        assertEquals(500, meter.read(used(500)))
        assertEquals(0, meter.read(used(500)))
        assertEquals(200, meter.finish(used(700)))
        // The old engine may still answer until it has stopped.
        assertEquals(0, meter.read(used(700)))
        meter.start()
        assertEquals(30, meter.read(used(30)))
        assertEquals(0, meter.read(null))
    }
}
