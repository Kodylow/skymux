package dev.skymux.background

import dev.skymux.screens.BoostActivity
import dev.skymux.screens.MainActivity
import dev.skymux.screens.SavedPageActivity
import dev.skymux.screens.SavedPagesActivity
import dev.skymux.screens.TripActivity
import org.junit.Assert.assertEquals
import org.junit.Test

class ComponentsTest {
    @Test
    fun namesMatchTheClasses() {
        assertEquals(MainActivity::class.java.name, Components.HOME)
        assertEquals(BoostActivity::class.java.name, Components.BOOST)
        assertEquals(TripActivity::class.java.name, Components.TRIP)
        assertEquals(QuickConnectActivity::class.java.name, Components.QUICK_CONNECT)
        assertEquals(SkyMuxVpnService::class.java.name, Components.VPN_SERVICE)
        assertEquals(FlightCheckService::class.java.name, Components.FLIGHT_CHECK)
        assertEquals(PackService::class.java.name, Components.PACK)
        assertEquals(SavedPagesActivity::class.java.name, Components.SAVED_PAGES)
        assertEquals(SavedPageActivity::class.java.name, Components.SAVED_PAGE)
        assertEquals(FlightReceiver::class.java.name, Components.FLIGHT_RECEIVER)
    }
}
