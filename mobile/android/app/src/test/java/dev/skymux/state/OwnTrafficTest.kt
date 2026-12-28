package dev.skymux.state

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class OwnTrafficTest {
    private val traffic = OwnTraffic()

    private fun at(seconds: Int, received: Long, isOwn: Boolean = true): Long? {
        traffic.update(seconds * 1_000L, received, isOwn)
        return traffic.ageMs(seconds * 1_000L)
    }

    @Test
    fun anAnswerCountsFromWhenItArrived() {
        traffic.restart()
        assertNull(at(1, 0))
        assertNull("a refusal is not an answer", at(2, 400))
        assertEquals(0L, at(3, 5_000))
        assertEquals(20_000L, at(23, 5_000))
        assertTrue(traffic.isFresh(23_000))
        assertFalse(traffic.isFresh(33_000))
    }

    @Test
    fun nobodyClaimsToKnowWhenEarlierBytesArrived() {
        assertNull(at(1, 9_000_000))
        assertEquals(0L, at(2, 9_005_000))
    }

    @Test
    fun aCheckBySkyMuxIsNotThePersonsTraffic() {
        traffic.restart()
        assertNull(at(1, 6_000, isOwn = false))
        assertNull(at(2, 6_000))
        assertEquals(0L, at(3, 12_000))
    }

    @Test
    fun anotherNetworkOrEngineStartsOver() {
        traffic.restart()
        at(1, 50_000)
        traffic.forget()
        assertNull(at(2, 50_000))
        assertEquals("the engine began again", 0L, at(3, 2_000))
    }
}
