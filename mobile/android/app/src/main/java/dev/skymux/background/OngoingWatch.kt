package dev.skymux.background

import android.content.Context
import android.net.ConnectivityManager
import android.net.Network
import android.net.NetworkCapabilities
import android.net.NetworkRequest
import android.os.Handler
import android.os.Looper
import android.os.PowerManager
import dev.skymux.engine.EngineStatus
import dev.skymux.state.Engine
import dev.skymux.state.HomeState

/**
 * Keeps the notification and the tile honest while the app is closed: they name a fault while there is one,
 * and claim nothing otherwise. Asks only the phone and the engine, so it moves no data. Main thread only.
 */
internal object OngoingWatch {
    /** Looks only happen while the screen is on, and don't wake a phone that sleeps. */
    private const val LOOK_MS = 5_000L

    private val handler = Handler(Looper.getMainLooper())
    private var context: Context? = null
    private var onChange: () -> Unit = {}
    private var suspect: HomeState? = null
    private val networks = mutableSetOf<Network>()

    /** What is wrong, for as long as it is. */
    var trouble: HomeState? = null
        private set

    private val underneath = object : ConnectivityManager.NetworkCallback() {
        override fun onAvailable(network: Network) {
            networks += network
        }

        override fun onLost(network: Network) {
            networks -= network
        }
    }

    /** Calls [onChange] whenever [trouble] begins or ends. */
    fun attach(service: Context, onChange: () -> Unit) {
        if (context != null) return
        val app = service.applicationContext
        context = app
        this.onChange = onChange
        // Leaves out VPNs, and so SkyMux itself.
        val request = NetworkRequest.Builder().addCapability(NetworkCapabilities.NET_CAPABILITY_INTERNET).build()
        app.getSystemService(ConnectivityManager::class.java).registerNetworkCallback(request, underneath, handler)
        handler.postDelayed(::look, LOOK_MS)
    }

    fun detach() {
        val app = context ?: return
        app.getSystemService(ConnectivityManager::class.java).unregisterNetworkCallback(underneath)
        handler.removeCallbacksAndMessages(null)
        networks.clear()
        context = null
        suspect = null
        trouble = null
    }

    private fun look() {
        val app = context ?: return
        handler.postDelayed(::look, LOOK_MS)
        if (app.getSystemService(PowerManager::class.java).isInteractive) Engine.read { if (context != null) judge(it) }
    }

    private fun judge(engine: EngineStatus?) {
        val found = knownFault(hasNetwork = networks.isNotEmpty(), engine)
        // One look is not enough: short drops on a plane need nobody's attention.
        val next = if (found == null || found == suspect) found else trouble
        suspect = found
        if (next == trouble) return
        trouble = next
        onChange()
    }
}

/** The fault that the phone or the engine is sure of, or null when there is none or nobody has checked. */
internal fun knownFault(hasNetwork: Boolean, engine: EngineStatus?): HomeState? = when {
    !hasNetwork -> HomeState.NO_INTERNET
    engine == null || engine.direct || engine.healthy > 0 -> null
    engine.refused -> HomeState.REFUSED
    else -> HomeState.RECONNECTING
}
