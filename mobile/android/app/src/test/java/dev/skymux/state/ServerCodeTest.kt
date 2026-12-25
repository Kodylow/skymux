package dev.skymux.state

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class ServerCodeTest {
    @Test
    fun addressAcceptsEveryFormPeoplePaste() {
        mapOf(
            "relay.example.com" to "wss://relay.example.com/mux",
            "  Relay.Example.com/ " to "wss://relay.example.com/mux",
            "relay.example.com:8443" to "wss://relay.example.com:8443/mux",
            "https://relay.example.com" to "wss://relay.example.com/mux",
            "wss://relay.example.com/tunnel" to "wss://relay.example.com/tunnel",
        ).forEach { (typed, relay) -> assertEquals(typed, relay, ServerAddress.parse(typed)?.relay) }
    }

    @Test
    fun addressRejectsWhatCannotBeAServer() {
        listOf("", "two words", "http://plain.example.com", "javascript:alert(1)", "https://good.com@evil.com", "a.com?x=1")
            .forEach { assertNull(it, ServerAddress.parse(it)) }
    }

    @Test
    fun codeFieldTellsItsThreeKindsApart() {
        assertEquals(ServerCode.Digits("482917"), ServerCode.parse(" 482-917 "))
        assertEquals(ServerCode.WrongLength, ServerCode.parse("48291"))
        assertEquals(ServerCode.Token("secret-token"), ServerCode.parse("secret-token\n"))
        assertTrue(ServerCode.parse("""{"relay":"wss://r/mux"}""") is ServerCode.Bundle)
        assertEquals(ServerCode.BrokenBundle, ServerCode.parse("""{"relay":"""))
        assertEquals(ServerCode.Empty, ServerCode.parse("  "))
    }

    @Test
    fun passCodeForgivesCaseAndSpacing() {
        val code = "SKYMUX-0A1B-2C3D-4E5F-6071-8293-A4B5-C6D7-E8F9"
        assertEquals(code, PassCode.parse(" ${code.lowercase()}\n"))
        assertEquals(code, PassCode.parse(code.replace("4E5F-", "4E5F- ")))
        assertNull(PassCode.parse(code.dropLast(5)))
        assertEquals(code, PassCode.parse(code.replace('-', ' ').replace("0A1B", "OA1B")))
        assertNull(PassCode.parse(code.replace("0A1B", "KA1B")))
        assertNull(PassCode.parse("482917"))
    }

    @Test
    fun linksOnlyCarryFormValues() {
        fun parse(host: String, vararg values: Pair<String, String>) = SetupLink.parse("skymux", host, values.toMap()::get)
        assertEquals(SetupLink.Server("evil.example", "123456"), parse("pair", "relay" to "evil.example", "code" to "123456"))
        assertEquals(SetupLink.Pass("SKYMUX-1"), parse("activate", "code" to "SKYMUX-1"))
        assertNull(parse("other"))
        assertNull(SetupLink.parse("https", "pair") { null })
    }
}
