package dev.skymux.flight

import java.net.URI
import org.json.JSONObject
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class FlightDetectorTest {
    @Test
    fun portalWithFlightDataIsAFlight() {
        val flight = FlightDetector.parseSouthwest(
            JSONObject("""{"flightNumber":"1234","orig":"OAK","dest":"DEN","altVal":"35,000"}""")
        )!!
        assertEquals("Southwest WN 1234", flight.flightLabel())
        assertEquals("OAK→DEN", flight.route)
        assertEquals(35_000, flight.altitudeFt)
        assertEquals(CabinWifi.FLIGHT, flight.cabinWifi)
    }

    @Test
    fun portalAnsweringFromTheGroundIsNotAFlight() {
        val grounded = listOf(
            "{}",
            """{"error":"not on board"}""",
            """{"flightNumber":null,"origin":null,"destination":"","altitude":0}""",
        )
        for (body in grounded) {
            val json = JSONObject(body)
            assertNull(body, FlightDetector.parseSouthwest(json))
            assertNull(body, FlightDetector.parseSimple("Delta", json))
            assertNull(body, FlightDetector.parseUnited(json))
            assertNull(body, FlightDetector.parseIntelsatGogo(json))
        }
        assertNull(FlightDetector.parseIntelsatGogo(JSONObject("""{"Response":{"flightInfo":{"airlineCode":"AS"}}}""")))
    }

    @Test
    fun aircraftOnTheGroundWithAFlightNumberStillCounts() {
        assertNotNull(FlightDetector.parseSimple("Delta", JSONObject("""{"flightNumber":"DL123","altitude":0}""")))
    }

    @Test
    fun unrelatedNetworksAreNotSatelliteProviders() {
        val unrelated = listOf(
            "AS36924 GVA Cote d'Ivoire SAS",
            "AS26415 VeriSign Global Registry Services",
            "AS395954 Leaseweb USA, Inc.",
            "AS71550 Example Networks",
            "AS10745 George Mason University",
            "AS2637 Georgia Institute of Technology",
        )
        for (org in unrelated) {
            assertNull(org, FlightDetector.classifyProvider(org))
            val context = FlightDetector.combine(null, Pair(FlightDetector.classifyProvider(org), org))
            assertFalse(org, context.isGeoSatellite)
            assertEquals(org, CabinWifi.NONE, context.cabinWifi)
        }
    }

    @Test
    fun onlyAviationNetworksProveAFlight() {
        fun wifi(org: String) = FlightDetector.combine(null, Pair(FlightDetector.classifyProvider(org), org)).cabinWifi
        assertEquals(CabinWifi.FLIGHT, wifi("AS64294 Panasonic Avionics Corporation"))
        assertEquals(CabinWifi.FLIGHT, wifi("AS11167 Gogo Business Aviation LLC"))
        assertEquals(CabinWifi.SATELLITE, wifi("AS7155 Viasat Communications Inc."))
        assertEquals(CabinWifi.NONE, wifi("AS14593 Space Exploration Technologies Corporation"))
    }

    @Test
    fun knownAirlineAloneIsNotCalledGeoSatellite() {
        val flight = FlightDetector.parseSimple("United", JSONObject("""{"flightNumber":"UA1"}"""))
        assertFalse(FlightDetector.combine(flight, null).isGeoSatellite)
        assertTrue(FlightDetector.combine(flight, Pair("Viasat GEO", "AS7155 Viasat")).isGeoSatellite)
    }

    @Test
    fun everyProbedPortalBypassesTheTunnel() {
        for (portal in FlightDetector.PORTALS) {
            val host = URI(portal.url).host
            assertTrue(
                "$host must bypass the tunnel",
                FlightDetector.PORTAL_BYPASS_HOSTS.any { it == host || (it.startsWith("*.") && host.endsWith(it.drop(1))) },
            )
        }
    }

    @Test
    fun oversizedPortalReplyIsRejected() {
        assertNull(FlightDetector.readBounded(ByteArray(65_537).inputStream()))
        assertEquals("ok", FlightDetector.readBounded("ok".byteInputStream()))
    }
}
