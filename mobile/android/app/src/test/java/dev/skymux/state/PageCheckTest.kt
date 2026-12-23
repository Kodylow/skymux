package dev.skymux.state

import java.util.concurrent.Executor
import org.junit.Assert.assertEquals
import org.junit.Test

class PageCheckTest {
    private var skyMuxLoads = true
    private var wifiLoads = true
    private var checks = 0
    private val waiting = mutableListOf<Runnable>()
    private val check = PageCheck(
        loads = { throughSkyMux ->
            if (throughSkyMux) checks++
            if (throughSkyMux) skyMuxLoads else wifiLoads
        },
        background = { waiting += it },
        main = Executor(Runnable::run),
    )

    /** Asks at [seconds], lets any check finish, and returns what is known afterwards. */
    private fun at(seconds: Int, network: String = "cabin"): Pages {
        check.update(seconds * 1000L, network)
        waiting.toList().also { waiting.clear() }.forEach(Runnable::run)
        return check.update(seconds * 1000L, network)
    }

    @Test
    fun nothingIsClaimedBeforeAPageHasLoaded() {
        assertEquals(Pages.UNKNOWN, check.update(0, "cabin"))
        assertEquals(Pages.LOADING, at(1))
    }

    @Test
    fun aDeadConnectionIsToldApartFromSkyMuxBeingInTheWay() {
        skyMuxLoads = false
        assertEquals(Pages.STUCK, at(0))
        wifiLoads = false
        assertEquals(Pages.NO_INTERNET, at(5))
        skyMuxLoads = true
        assertEquals(Pages.LOADING, at(10))
    }

    @Test
    fun oneFailedPageDoesNotUndoASuccess() {
        at(0)
        skyMuxLoads = false
        wifiLoads = false
        assertEquals(Pages.LOADING, at(30))
        assertEquals(Pages.NO_INTERNET, at(35))
    }

    @Test
    fun aWorkingConnectionIsCheckedRarely() {
        for (second in 0..60) at(second)
        assertEquals(3, checks)
    }

    @Test
    fun aNewNetworkStartsAgainAndIgnoresTheOldAnswer() {
        assertEquals(Pages.LOADING, at(0))
        check.update(30_000, "cabin")
        assertEquals(Pages.UNKNOWN, check.update(31_000, "airport"))
        skyMuxLoads = false
        wifiLoads = false
        val (old, new) = waiting.toList()
        new.run()
        skyMuxLoads = true
        old.run()
        assertEquals(Pages.NO_INTERNET, check.update(31_500, "airport"))
    }
}
