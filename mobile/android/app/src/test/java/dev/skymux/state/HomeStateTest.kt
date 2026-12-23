package dev.skymux.state

import dev.skymux.engine.EngineStatus
import dev.skymux.engine.VpnState.State
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test

class HomeStateTest {
    private val tracker = HomeStateTracker()

    private fun direct(delayMs: Double = 80.0) = EngineStatus.parse("""{"mode":"direct","avg_rtt_ms":$delayMs}""")

    private fun boost(healthy: Int) =
        EngineStatus.parse("""{"relay_addr":"r","healthy_carriers":$healthy,"target_carriers":8}""")

    private fun at(
        seconds: Double,
        engine: EngineStatus?,
        boost: Boolean = true,
        service: State = State.CONNECTED,
        internet: Internet = Internet.WORKING,
        passEnded: Boolean = false,
        pages: Pages = Pages.LOADING,
    ) = tracker.next(
        (seconds * 1000).toLong() + 1,
        HomeInputs(service, internet, boost, engine, pages, passEnded = passEnded),
    )

    @Test
    fun offExplainsWhyWhenThereIsAReason() {
        val off = HomeInputs(State.DISCONNECTED, Internet.WORKING, boost = false, engine = null)
        assertEquals(HomeState.OFF, tracker.next(1, off))
        assertEquals(HomeState.PERMISSION, tracker.next(2, off.copy(permissionRefused = true)))
        assertEquals(HomeState.SIGN_IN, tracker.next(3, off.copy(waitingForSignIn = true)))
        assertEquals(HomeState.TAKEN_OVER, tracker.next(4, off.copy(takenOver = true)))
    }

    @Test
    fun onIsOnlySaidOncePagesLoad() {
        assertEquals(HomeState.CONNECTING, at(0.0, direct(), boost = false, pages = Pages.UNKNOWN))
        assertEquals(HomeState.ON, at(1.0, direct(), boost = false))
        assertEquals(HomeState.NO_INTERNET, at(2.0, direct(), boost = false, pages = Pages.NO_INTERNET))
        assertEquals(HomeState.STUCK, at(3.0, direct(), boost = false, pages = Pages.STUCK))
    }

    @Test
    fun boostThatNeverConnectsStopsSayingConnecting() {
        assertEquals(HomeState.CONNECTING, at(0.0, boost(0)))
        assertEquals(HomeState.CONNECTING, at(7.0, boost(0)))
        assertEquals(HomeState.CONNECTING, at(9.0, boost(0), pages = Pages.UNKNOWN))
        assertEquals(HomeState.WITHOUT_BOOST, at(10.0, boost(0)))
        assertEquals(HomeState.BOOST, at(21.0, boost(1)))
    }

    @Test
    fun shortDropsAreNotShown() {
        assertEquals(HomeState.BOOST, at(0.0, boost(8)))
        assertEquals(HomeState.BOOST, at(10.0, boost(0)))
        assertEquals(HomeState.BOOST, at(11.0, boost(0)))
        assertEquals(HomeState.RECONNECTING, at(12.0, boost(0), pages = Pages.UNKNOWN))
        assertEquals(HomeState.BOOST, at(13.0, boost(3)))
        assertEquals("a new drop gets its own two seconds", HomeState.BOOST, at(14.0, boost(0)))
    }

    @Test
    fun aServerThatGoesAwayIsNotCalledOffline() {
        assertEquals(HomeState.BOOST, at(0.0, boost(8)))
        assertEquals(HomeState.BOOST, at(1.0, boost(0), pages = Pages.UNKNOWN))
        assertEquals(HomeState.WITHOUT_BOOST, at(4.0, boost(0)))
        assertEquals(HomeState.WITHOUT_BOOST, at(400.0, boost(0)))
        assertEquals(HomeState.NO_INTERNET, at(401.0, boost(0), pages = Pages.NO_INTERNET))
        assertEquals(HomeState.STUCK, at(402.0, boost(0), pages = Pages.STUCK))
        assertEquals(HomeState.BOOST, at(403.0, boost(2)))
    }

    @Test
    fun anEndedPassIsNamedInsteadOfRetryingForever() {
        assertEquals(HomeState.PASS_ENDED, at(0.0, boost(0), passEnded = true))
        assertEquals("a connection that still works is left alone", HomeState.BOOST, at(1.0, boost(8), passEnded = true))
    }

    @Test
    fun aRefusedPhoneIsToldAtOnce() {
        val refused = EngineStatus.parse("""{"healthy_carriers":0,"last_failure":{"reason":"pass_rejected","at_unix_ms":1}}""")
        val unreachable = EngineStatus.parse("""{"healthy_carriers":0,"last_failure":{"reason":"relay_unreachable"}}""")
        assertEquals(HomeState.CONNECTING, at(0.0, unreachable))
        assertEquals(HomeState.REFUSED, at(1.0, refused))
        assertEquals("an ended pass is the more useful reason", HomeState.PASS_ENDED, at(2.0, refused, passEnded = true))
    }

    @Test
    fun losingWifiIsNotBlamedOnBoost() {
        assertEquals(HomeState.BOOST, at(0.0, boost(8)))
        assertEquals(HomeState.BOOST, at(1.0, boost(0), internet = Internet.NONE))
        assertEquals(HomeState.NO_INTERNET, at(3.0, boost(0), internet = Internet.NONE))
        assertEquals(HomeState.NO_INTERNET, at(300.0, boost(0), internet = Internet.NONE))
        assertEquals(HomeState.BOOST, at(301.0, boost(0)))
        assertEquals(HomeState.RECONNECTING, at(304.0, boost(0), pages = Pages.UNKNOWN))
    }

    @Test
    fun cabinSignInComesBeforeAnyOtherAdvice() {
        assertEquals(HomeState.SIGN_IN, at(0.0, boost(0), internet = Internet.NEEDS_SIGN_IN, passEnded = true))
    }

    @Test
    fun slowDoesNotFlickerAroundItsLimit() {
        assertEquals(HomeState.ON, at(0.0, direct(340.0), boost = false))
        assertEquals(HomeState.SLOW, at(1.0, direct(350.0), boost = false))
        assertEquals(HomeState.SLOW, at(2.0, direct(310.0), boost = false))
        assertEquals(HomeState.ON, at(3.0, direct(290.0), boost = false))
        assertEquals(HomeState.ON, at(4.0, direct(340.0), boost = false))
    }

    @Test
    fun switchingToBoostWaitsForTheNewEngine() {
        assertEquals(HomeState.CONNECTING, at(0.0, direct(), boost = true))
        assertEquals(HomeState.CONNECTING, at(0.0, null))
    }

    @Test
    fun unreadableStatusIsNoStatus() {
        assertNull(EngineStatus.parse(null))
        assertNull(EngineStatus.parse("not json"))
    }
}
