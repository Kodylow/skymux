package dev.skymux.background

import dev.skymux.screens.BoostActivity
import dev.skymux.screens.MainActivity
import org.junit.Assert.assertEquals
import org.junit.Test

class ComponentsTest {
    @Test
    fun namesMatchTheClasses() {
        assertEquals(MainActivity::class.java.name, Components.HOME)
        assertEquals(BoostActivity::class.java.name, Components.BOOST)
        assertEquals(QuickConnectActivity::class.java.name, Components.QUICK_CONNECT)
        assertEquals(SkyMuxVpnService::class.java.name, Components.VPN_SERVICE)
        assertEquals(FlightCheckService::class.java.name, Components.FLIGHT_CHECK)
        assertEquals(PackService::class.java.name, Components.PACK)
        assertEquals(FlightReceiver::class.java.name, Components.FLIGHT_RECEIVER)
    }
}
