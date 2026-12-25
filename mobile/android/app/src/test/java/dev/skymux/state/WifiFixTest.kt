package dev.skymux.state

import org.json.JSONObject
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class WifiFixTest {
    private val answer =
        """{"findings":[{"cause":"slow_names","page_seconds":2.5,"title":"Looking up websites",
            "explanation":"Slow.","you":"Change it."}],"is_complete":true,"download_mbps":80.5,"upload_mbps":null,
            "wifi_ms":3.1,"internet_ms":20.4,"busy_ms":null,"tried":"fast_names","boost_may_help":false,
            "page_without":4.2,"page_with":1.1,"is_better":true}"""

    @Test
    fun `an answer keeps its causes and unmeasured values stay unknown`() {
        val result = FixResult.parse(JSONObject(answer))!!
        assertEquals(SlowCause("slow_names", "Looking up websites", "Slow.", "Change it."), result.causes.single())
        assertEquals(FixResult.Fix.FAST_NAMES, result.fix)
        assertEquals(1.1, result.pageWith!!, 0.0)
        assertNull(result.uploadMbps)
        assertTrue(result.isBetter)
    }

    @Test
    fun `nothing was tried without internet`() {
        val json = JSONObject(answer)
        listOf("tried", "page_without", "page_with").forEach { json.put(it, JSONObject.NULL) }
        val result = FixResult.parse(json.put("is_better", false))!!
        assertNull(result.fix)
        assertNull(result.pageWithout)
        assertFalse(result.isBetter)
    }

    @Test
    fun `errors are not results`() {
        assertNull(FixResult.parse(JSONObject("""{"error":"stopped"}""")))
        assertNull(FixResult.parse(JSONObject("{}")))
    }
}
