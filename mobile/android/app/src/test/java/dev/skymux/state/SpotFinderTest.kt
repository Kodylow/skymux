package dev.skymux.state

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import kotlin.math.abs
import kotlin.math.cos

class SpotFinderTest {
    @Test
    fun bodyShieldSpinPinpointsRouterBearing() {
        val physics = SpotPhysics()
        val trueBearingDeg = 120.0
        for (deg in 0 until 360 step 10) {
            // Human torso shields signal by ~8 dB when facing away from router.
            val rssi = (-60.0 + 4.5 * cos(Math.toRadians(deg - trueBearingDeg))).toInt()
            physics.update(snapshot(signalDbm = rssi), headingDeg = deg.toFloat(), routerDelayMs = 4.0)
        }
        val (bearing, coverage, spread) = physics.estimateRouterBearing()
        assertNotNull(bearing)
        assertTrue("coverage=$coverage", coverage >= 0.9f)
        assertTrue("spread=$spread", spread >= 6.0)
        val err = abs(normalizeSignedDeg(bearing!! - trueBearingDeg.toFloat()))
        assertTrue("bearing=$bearing err=$err", err <= 15f)
    }

    @Test
    fun walkMemoryPointsBackToBestSpot() {
        val physics = SpotPhysics()
        // Strong spot at origin
        physics.update(snapshot(signalDbm = -54), headingDeg = 0f, routerDelayMs = 3.0)
        // Walk 5 steps north (0 deg) into a weak corner
        repeat(5) { physics.onStep(0f) }
        val state = physics.update(snapshot(signalDbm = -76), headingDeg = 0f, routerDelayMs = 18.0)
        assertNotNull(state.bestSpotBearingDeg)
        assertEquals(5, state.bestSpotSteps)
        // Best spot is south (180 deg)
        val err = abs(normalizeSignedDeg(state.bestSpotBearingDeg!! - 180f))
        assertTrue("bestSpotBearing=${state.bestSpotBearingDeg}", err <= 10f)
    }

    @Test
    fun neighborAnalyzerFindsStickyApBetterBandAndCleanChannel() {
        val neighbors = listOf(
            NeighborAp("HomeNet", "18:90:88:11:22:33", 2437, -75), // current
            NeighborAp("HomeNet", "18:90:88:44:55:66", 2437, -58), // sticky AP (+17 dBm)
            NeighborAp("HomeNet", "18:90:88:77:88:99", 5180, -64), // 5 GHz twin
            NeighborAp("Other1", "aa:bb:cc:01:02:03", 2437, -65),
            NeighborAp("Other2", "aa:bb:cc:01:02:04", 2437, -70),
            NeighborAp("Other3", "aa:bb:cc:01:02:05", 2442, -72), // overlaps ch 6
            NeighborAp("Other4", "aa:bb:cc:01:02:06", 2412, -68), // ch 1
        )
        val analysis = WifiScanner.analyzeNeighbors(
            currentSsid = "HomeNet",
            currentBssid = "18:90:88:11:22:33",
            currentFreqMhz = 2437,
            currentSignalDbm = -75,
            neighbors = neighbors,
        )
        assertEquals(4, analysis.sameChannelAps)
        assertEquals(11, analysis.recommendedChannel)
        assertEquals(5180, analysis.betterBandMhz)
        assertEquals(-58, analysis.strongerSameSsidDbm)
    }

    @Test
    fun extractOuiSkipsPlaceholderMac() {
        assertEquals("18:90:88", WifiScanner.extractOui("18:90:88:aa:bb:cc"))
        assertNull(WifiScanner.extractOui("02:00:00:00:00:00"))
        assertNull(WifiScanner.extractOui(null))
    }

    private fun snapshot(signalDbm: Int) = WifiSnapshot(
        signalDbm = signalDbm,
        frequencyMhz = 5180,
        channel = 36,
        channelWidthMhz = 80,
        txMbps = 300,
        rxMbps = 400,
        linkMbps = 400,
        wifiStandard = 6,
        bssidOui = "18:90:88",
        sameChannelAps = null,
        recommendedChannel = null,
        betterBandMhz = null,
        strongerSameSsidDbm = null,
        bluetoothActive = false,
        powerSave = false,
        rttDistanceMeters = null,
        hasScanPermission = false,
    )
}
