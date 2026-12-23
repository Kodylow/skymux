package dev.skymux.state

import org.json.JSONObject
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class WifiRecordingTest {
    @Test
    fun `unmeasured values stay unknown instead of becoming zero`() {
        val answer = JSONObject(
            """{"record":{"recorded_at":1766468552,"context":{"airline":null,"provider":"Viasat GEO","skymux_on":false},
                "summary":{"delay_ms":612.4,"loss_percent":null,"download_mbps":5.8,"upload_mbps":null,
                "udp_works":false,"ports_blocked":[22,853]}}}""",
        )
        val expected = WifiRecording(1766468552000, "Viasat GEO", 612.4, null, 5.8, null, false, listOf(22, 853))
        assertEquals(WifiRecorder.State.Finished(expected), readRecorderAnswer(answer))
        assertNull(expected.gainFromSeveral)
    }

    @Test
    fun `the gain from several connections needs both speeds`() {
        val slow = WifiRecording(0, null, 612.4, null, 6.0, null, true, emptyList(), oneDownloadMbps = 2.0)
        assertEquals(3.0, slow.gainFromSeveral!!, 0.001)
        assertNull(slow.copy(oneDownloadMbps = 0.0).gainFromSeveral)
        assertNull(slow.copy(downloadMbps = null).gainFromSeveral)
    }

    @Test
    fun `each failure says what to do, and stopping is not a failure`() {
        val states = listOf("stopped", "sign_in", "offline", "storage", "busy")
            .map { readRecorderAnswer(JSONObject().put("error", it)) }
        assertEquals(WifiRecorder.State.Ready, states.first())
        assertEquals(4, states.drop(1).toSet().size)
        assertTrue(readRecorderAnswer(JSONObject("""{"record":{}}""")) is WifiRecorder.State.Failed)
    }
}
