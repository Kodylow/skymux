package dev.skymux.engine

import org.junit.Assert.assertEquals
import org.junit.Test

class VpnRoutesTest {
    private fun isRouted(address: String): Boolean {
        val bits = address.split(".").fold(0L) { acc, part -> (acc shl 8) or part.toLong() }
        return VpnRoutes.INTERNET.any { it.contains(VpnRoutes.Route(bits, 32)) }
    }

    @Test
    fun internetGoesThroughTheVpnAndTheLocalNetworkDoesNot() {
        val internet = listOf(
            "1.1.1.1", "9.255.255.255", "11.0.0.0", "100.63.255.255", "100.128.0.0", "128.0.0.1",
            "172.15.255.255", "172.32.0.0", "192.167.255.255", "192.169.0.0", "223.255.255.255",
            "198.18.0.1",
        )
        val local = listOf(
            "10.0.0.1", "10.255.255.255", "100.64.0.1", "127.0.0.1", "169.254.1.1", "172.16.0.1",
            "172.31.255.255", "192.168.1.1", "224.0.0.251", "255.255.255.255",
        )
        assertEquals(internet, (internet + local).filter(::isRouted))
    }

    @Test
    fun enoughIsRoutedForAndroidToTreatTheVpnAsInternetAccess() {
        // Android asks for 85% of all IPv4 addresses before it says a VPN provides internet.
        val covered = VpnRoutes.INTERNET.sumOf { 1L shl (32 - it.prefixLength) }
        assertEquals(true, covered > (1L shl 32) * 85 / 100)
    }
}
