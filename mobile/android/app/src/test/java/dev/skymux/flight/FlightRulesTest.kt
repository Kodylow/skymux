package dev.skymux.flight

import dev.skymux.flight.FlightRules.Action
import dev.skymux.flight.FlightRules.Wifi
import java.util.concurrent.TimeUnit
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class FlightRulesTest {
    private fun onWifi(
        mode: FlightMode,
        wifi: CabinWifi = CabinWifi.FLIGHT,
        isOn: Boolean = false,
        snoozed: Boolean = false,
    ) = FlightRules.onWifi(mode, wifi, isOn, snoozed)

    @Test
    fun connectsWithoutAskingOnlyWhenTheUserChoseIt() {
        assertEquals(Action.OFFER, onWifi(FlightMode.ASK))
        assertEquals(Action.CONNECT, onWifi(FlightMode.AUTO))
        assertEquals(Action.NOTHING, onWifi(FlightMode.OFF))
    }

    @Test
    fun looksForTheSignInLessOftenTheLongerItTakes() {
        val next = { minutes: Long -> FlightRules.untilNextSignInLook(TimeUnit.MINUTES.toMillis(minutes)) / 1000 }
        assertEquals(listOf(10L, 15L, 75L, 120L), listOf(0L, 1L, 5L, 50L).map(next))
    }

    @Test
    fun automaticModeStillAsksWhenItMightBeHomeSatelliteWifi() {
        assertEquals(Action.OFFER, onWifi(FlightMode.AUTO, wifi = CabinWifi.SATELLITE))
    }

    @Test
    fun staysQuietOnOrdinaryWifiWhenAlreadyOnOrAfterANo() {
        for (mode in FlightMode.entries) {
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
