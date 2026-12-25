package dev.skymux.state

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class PhoneReportTest {
    private val phone = PhoneDescription("0.9.0", "16 (36)", "Google Pixel 9 arm64-v8a", PhoneFacts().add("boost", true))

    @Test
    fun saysWhatWorkedInOneLineEach() {
        val report = PhoneReport(
            phone,
            listOf(
                PhoneResult(PhoneCheck.TURNS_ON, PhoneOutcome.WORKED, PhoneFacts().add("on_ms", 412L)),
                PhoneResult(PhoneCheck.CALLS, PhoneOutcome.NOT_TESTED, PhoneFacts().add("answer_ms", null as Long?)),
                PhoneResult(PhoneCheck.WAKES, PhoneOutcome.FAILED, PhoneFacts().add("asleep_ms", 9_000L)),
            ),
            seconds = 121,
        )
        assertEquals(
            """
            SkyMux phone test
            SkyMux 0.9.0, Android 16 (36), Google Pixel 9 arm64-v8a
            boost=yes
            1 worked, 1 failed, 1 not tested, 121 s
            ok turns_on on_ms=412
            not_tested calls
            FAILED wakes asleep_ms=9000
            """.trimIndent(),
            report.text(),
        )
    }

    @Test
    fun saysWhereItStopped() {
        val text = PhoneReport(phone, emptyList(), seconds = 9, stoppedAt = "WIFI_OFF").text()
        assertTrue(text, "STOPPED during wifi_off" in text)
    }

    @Test
    fun leavesOutWordsThatCouldBeAddresses() {
        val facts = PhoneFacts()
            .word("because", "needs_app")
            .word("because", "relay.example.com refused")
            .word("because", "10.0.0.1")
        assertEquals("because=needs_app", facts.toString())
        assertFalse("." in facts.toString())
    }
}
