package dev.skymux.state

import android.net.Network
import android.os.Handler
import android.os.Looper
import dev.skymux.flight.FlightContext
import dev.skymux.flight.FlightDetector

/** What is known about the flight, looked up once for each network the phone joins. */
internal object CurrentFlight {
    private val main = Handler(Looper.getMainLooper())
    private var network: Network? = null

    @Volatile
    var flight: FlightContext? = null
        private set

    fun lookUp(on: Network, onFound: () -> Unit) {
        if (on == network) return
        network = on
        flight = null
        onFound()
        Background.execute {
            val found = FlightDetector.detect()
            main.post {
                if (on == network) {
                    flight = found
                    onFound()
                }
            }
        }
    }
}
