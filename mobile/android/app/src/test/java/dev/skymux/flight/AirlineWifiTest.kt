package dev.skymux.flight

import java.time.YearMonth
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class AirlineWifiTest {
    private fun airline(text: String) = FlightSearch.of(text)?.airline?.name

    @Test
    fun aFlightNumberFindsItsAirline() {
        for (text in listOf("DL 123", "dl123", "DAL123", " DL0123 ", "DL 123A")) assertEquals(text, "Delta", airline(text))
        assertEquals("JetBlue", airline("B6 1"))
        assertEquals("easyJet", airline("U21234"))
    }

    @Test
    fun aNameFindsItsAirline() {
        for (text in listOf("Delta", "delt", "DL", "Delta Air Lines", "Delta 123")) assertEquals(text, "Delta", airline(text))
        assertEquals("Singapore Airlines", airline("singapore"))
        assertEquals("Air France", airline("Aír France"))
    }

    @Test
    fun aNameThatFitsSeveralAirlinesWaitsForMore() {
        assertNull(FlightSearch.of("Air"))
        assertNull(FlightSearch.of("Virgin"))
        assertNull(FlightSearch.of(""))
        assertNull(FlightSearch.of("De"))
    }

    @Test
    fun anUnknownAirlineIsSaidToBeUnknown() {
        assertEquals(FlightSearch(airline = null, hasNumber = true), FlightSearch.of("ZZ 100"))
        assertEquals(FlightSearch(airline = null, hasNumber = false), FlightSearch.of("Example Air"))
    }

    @Test
    fun onlyAFlightNumberCanBelongToAPartner() {
        assertTrue(FlightSearch.of("AF 22")!!.hasNumber)
        assertTrue(FlightSearch.of("Air France 22")!!.hasNumber)
        assertFalse(FlightSearch.of("Air France")!!.hasNumber)
    }

    @Test
    fun everyAirlineCanBeFoundAndSaysWhereItsFactsComeFrom() {
        for (airline in AIRLINES) {
            assertEquals(airline.name, FlightSearch.of(airline.name)?.airline?.name)
            for (code in airline.codes) assertEquals(code, airline, FlightSearch.of("$code 12")?.airline)
            assertTrue(airline.source, airline.source.startsWith("https://"))
            val namesProgram = airline.price == WifiPrice.MEMBERS || airline.price == WifiPrice.MEMBERS_ON_FAST
            assertEquals(airline.name, namesProgram, airline.program != null)
            assertEquals(airline.name, airline.kind == WifiKind.NONE, airline.price == null)
        }
    }

    @Test
    fun factsGoOutOfDateAfterHalfAYear() {
        val airline = AIRLINES.first().copy(checked = YearMonth.of(2026, 12))
        assertFalse(airline.isOld(YearMonth.of(2027, 6)))
        assertTrue(airline.isOld(YearMonth.of(2027, 7)))
    }
}
