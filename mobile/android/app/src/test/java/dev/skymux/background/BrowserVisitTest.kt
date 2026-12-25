package dev.skymux.background

import java.net.HttpURLConnection
import java.net.Socket
import java.net.URL
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class BrowserVisitTest {
    private val page = "<p>Test</p>".toByteArray()

    private fun open(url: String, body: String? = null): HttpURLConnection =
        (URL(url).openConnection(java.net.Proxy.NO_PROXY) as HttpURLConnection).apply {
            setRequestProperty("User-Agent", "Mozilla/5.0 (Linux; Android 10; K) Chrome/143.0.0.0 Mobile")
            if (body != null) {
                doOutput = true
                outputStream.use { it.write(body.toByteArray()) }
            }
        }

    @Test
    fun servesThePageAndTakesTheAnswer() = BrowserVisit(page).use { visit ->
        // Browsers open connections that they don't use yet.
        Socket("127.0.0.1", URL(visit.url).port).use {
            assertEquals("<p>Test</p>", open(visit.url).inputStream.reader().readText())
            assertTrue(visit.wasOpened)
            assertNull(visit.result)
            val answer = """{"proxy_ms":210,"packets_ms":null,"call_ms":35}"""
            assertEquals(204, open(visit.url, answer).responseCode)
        }
        val until = System.nanoTime() + 5_000_000_000
        while (visit.result == null && System.nanoTime() < until) Thread.sleep(5)
        assertEquals(BrowserVisit.Result(proxyMs = 210, packetsMs = null, callMs = 35, chrome = 143), visit.result)
    }

    @Test
    fun ignoresOtherAppsThatFindThePort() = BrowserVisit(page).use { visit ->
        val elsewhere = visit.url.substringBeforeLast('/') + "/"
        assertEquals(404, open(elsewhere).responseCode)
        assertEquals(404, open(elsewhere, """{"proxy_ms":1,"packets_ms":1,"call_ms":1}""").responseCode)
        assertFalse(visit.wasOpened)
        assertNull(visit.result)
    }

    @Test
    fun refusesAnswersThatAreNotNumbers() {
        assertNull(BrowserVisit.parse("""{"proxy_ms":"example.com"}""", null))
        assertNull(BrowserVisit.parse("hello", null))
    }
}
