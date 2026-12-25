package dev.skymux.background

import dev.skymux.background.FlightTest.State
import dev.skymux.state.HomeState
import dev.skymux.state.Pages
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test

class FlightTestTest {
    private fun judge(home: HomeState, pages: Pages = Pages.UNKNOWN, isLate: Boolean = false) =
        State.judge(home, pages, isLate)

    @Test
    fun itWorksOnlyOnceAPageHasArrived() {
        assertNull(judge(HomeState.BOOST))
        assertEquals(State.Works(withBoost = true), judge(HomeState.BOOST, Pages.LOADING))
        assertEquals(State.Works(withBoost = false), judge(HomeState.SLOW, Pages.LOADING))
        assertEquals(State.Failed(HomeState.STUCK), judge(HomeState.BOOST, Pages.STUCK, isLate = true))
        assertEquals(State.Failed(HomeState.NO_INTERNET), judge(HomeState.BOOST, Pages.NO_INTERNET, isLate = true))
    }

    @Test
    fun whatCanStillChangeGetsTime() {
        for (home in listOf(HomeState.CONNECTING, HomeState.NO_INTERNET, HomeState.STUCK, HomeState.WITHOUT_BOOST)) {
            assertNull(home.name, judge(home, Pages.LOADING))
        }
        assertEquals(State.Failed(null), judge(HomeState.CONNECTING, isLate = true))
        assertEquals(State.Failed(HomeState.WITHOUT_BOOST), judge(HomeState.WITHOUT_BOOST, Pages.LOADING, isLate = true))
    }

    @Test
    fun whatThePersonHasToFixIsSaidAtOnce() {
        for (home in listOf(HomeState.SIGN_IN, HomeState.PASS_ENDED, HomeState.REFUSED, HomeState.TAKEN_OVER)) {
            assertEquals(State.Failed(home), judge(home))
        }
    }

    @Test
    fun turningSkyMuxOffEndsTheTestWithoutAResult() = assertEquals(State.Idle, judge(HomeState.OFF))
}
