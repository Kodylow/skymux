package dev.skymux

import dev.skymux.FlightRules.Action
import dev.skymux.FlightRules.Wifi
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test
import java.util.concurrent.TimeUnit

class FlightRulesTest {
    private fun onWifi(
        mode: FlightAssist.Mode,
        wifi: CabinWifi = CabinWifi.FLIGHT,
        isOn: Boolean = false,
        snoozed: Boolean = false,
    ) = FlightRules.onWifi(mode, wifi, isOn, snoozed)

    @Test
    fun connectsWithoutAskingOnlyWhenTheUserChoseIt() {
        assertEquals(Action.OFFER, onWifi(FlightAssist.Mode.ASK))
        assertEquals(Action.CONNECT, onWifi(FlightAssist.Mode.AUTO))
        assertEquals(Action.NOTHING, onWifi(FlightAssist.Mode.OFF))
    }

    @Test
    fun automaticModeStillAsksWhenItMightBeHomeSatelliteWifi() {
        assertEquals(Action.OFFER, onWifi(FlightAssist.Mode.AUTO, wifi = CabinWifi.SATELLITE))
    }

    @Test
    fun staysQuietOnOrdinaryWifiWhenAlreadyOnOrAfterANo() {
        for (mode in FlightAssist.Mode.entries) {
            assertEquals(Action.NOTHING, onWifi(mode, wifi = CabinWifi.NONE))
            assertEquals(Action.NOTHING, onWifi(mode, isOn = true))
            assertEquals(Action.NOTHING, onWifi(mode, snoozed = true))
        }
    }

    @Test
    fun aNoAppliesToThisFlightNotTheConnection() {
        assertTrue(FlightRules.sameFlight("Delta DL123", "Delta DL123"))
        assertTrue(FlightRules.sameFlight("Delta DL123", null))
        assertFalse(FlightRules.sameFlight("Delta DL123", "Delta DL456"))
    }

    @Test
    fun droppedCabinWifiIsNotLanding() {
        assertFalse(landed(minutes = 20, Wifi.NONE, mobile = false))
        assertFalse(landed(minutes = 600, Wifi.CABIN, mobile = true))
        assertFalse(landed(minutes = 1, Wifi.OTHER, mobile = true))
    }

    @Test
    fun mobileDataOrAnotherNetworkMeansLanded() {
        assertTrue(landed(minutes = 2, Wifi.NONE, mobile = true))
        assertTrue(landed(minutes = 2, Wifi.OTHER, mobile = false))
        assertTrue(landed(minutes = 30, Wifi.NONE, mobile = false))
    }

    private fun landed(minutes: Long, wifi: Wifi, mobile: Boolean) =
        FlightRules.hasLanded(TimeUnit.MINUTES.toMillis(minutes), wifi, mobile)
}
