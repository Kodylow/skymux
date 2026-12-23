package dev.skymux.state

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Test

class AppLogBufferTest {
    @Test
    fun redactsEveryCredentialAndIdentifierTheAppHandles() {
        val secrets = listOf(
            "Bearer abcdefgh12345678",
            "skd1.0011223344556677.${"ab".repeat(32)}",
            "SKYMUX-0A1B-2C3D-4E5F-6071-8293-A4B5-C6D7-E8F9",
            "wss://relay.example.com/mux",
            "Unable to resolve host \"relay.example.com\": No address",
            "peer 2606:4700:4700::1111 reset",
            "peer 2001:0db8:85a3:0001:0002:8a2e:0370:7334 reset",
            "peer 203.0.113.7 reset",
            "someone@example.com",
            "-----BEGIN PRIVATE KEY-----\nMC4CAQ\n-----END PRIVATE KEY-----",
        )
        val leaked = listOf(
            "abcdefgh", "00112233", "0A1B", "E8F9", "relay.example.com",
            "4700", "85a3", "203.0", "someone", "MC4CAQ",
        )
        val redacted = AppLogBuffer.redactSensitive(secrets.joinToString(" | "))
        leaked.forEach { assertFalse("leaked $it in: $redacted", redacted.contains(it)) }
    }

    @Test
    fun keepsWhatMakesAReportUseful() {
        val line = "04:17:59.123 [VPN] 127.0.0.1:8080 and ::1 refused, carrier 3 evicted, code -99"
        assertEquals(line, AppLogBuffer.redactSensitive(line))
    }
}
