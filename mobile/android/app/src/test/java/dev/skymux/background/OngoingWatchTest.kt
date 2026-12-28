package dev.skymux.background

import dev.skymux.engine.EngineStatus
import dev.skymux.state.HomeState
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test

class OngoingWatchTest {
    private fun fault(status: String?, hasNetwork: Boolean = true) =
        knownFault(hasNetwork, EngineStatus.parse(status))

    @Test
    fun onlyKnownFaultsAreNamed() {
        assertNull("nothing is known yet", fault(null))
        assertNull("nobody has checked", fault("""{"mode":"direct","healthy_carriers":1}"""))
        assertNull(fault("""{"healthy_carriers":3}"""))
        assertEquals(HomeState.RECONNECTING, fault("""{"healthy_carriers":0}"""))
        assertEquals(
            HomeState.REFUSED,
            fault("""{"healthy_carriers":0,"last_failure":{"reason":"pass_rejected"}}"""),
        )
        assertEquals("the server is not to blame", HomeState.NO_INTERNET, fault("""{"healthy_carriers":0}""", hasNetwork = false))
    }
}
