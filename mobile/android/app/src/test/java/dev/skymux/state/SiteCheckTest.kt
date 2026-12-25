package dev.skymux.state

import org.junit.Assert.assertEquals
import org.junit.Test

class SiteCheckTest {
    private val loads = mutableListOf<Pair<String, Boolean>>()

    private fun check(withSkyMux: Long?, without: Long?) = SiteCheck { site, throughSkyMux ->
        loads += site to throughSkyMux
        if (throughSkyMux) withSkyMux else without
    }

    @Test
    fun `says how much sooner the site answered with SkyMux`() {
        val faster = check(withSkyMux = 1300, without = 1900)
        assertEquals(listOf(600, 600), List(2) { faster.soonerMs() })
        val slower = check(withSkyMux = 200, without = 100)
        assertEquals(listOf(-100, -100), List(2) { slower.soonerMs() })
    }

    @Test
    fun `both sides take turns after a first load that does not count`() {
        val check = check(withSkyMux = 1, without = 1)
        repeat(2) { check.soonerMs() }
        assertEquals(listOf(true, true, false, true, false, true), loads.map { it.second })
        assertEquals(1, loads.take(3).map { it.first }.toSet().size)
        assertEquals(2, loads.map { it.first }.toSet().size)
    }

    @Test
    fun `a failure is no gain`() {
        assertEquals(0, check(withSkyMux = null, without = 100).soonerMs())
        assertEquals(0, check(withSkyMux = 100, without = null).soonerMs())
    }
}
