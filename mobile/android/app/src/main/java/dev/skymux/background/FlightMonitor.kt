package dev.skymux.background

import android.content.Context
import android.net.ConnectivityManager
import android.net.Network
import android.net.NetworkCapabilities
import android.net.NetworkRequest
import android.os.Handler
import android.os.Looper
import android.os.SystemClock
import dev.skymux.flight.CabinNetworks
import dev.skymux.flight.CabinWifi
import dev.skymux.flight.FlightDetector
import dev.skymux.flight.FlightMemory
import dev.skymux.flight.FlightRules
import dev.skymux.state.AppLogBuffer
import dev.skymux.state.TripStore
import kotlin.concurrent.thread

/**
 * Runs alongside the VPN: steps aside when a sign-in page appears and turns SkyMux off after
 * landing. All state is confined to the main thread.
 */
internal object FlightMonitor {
    private const val TICK_MS = 30_000L

    private val handler = Handler(Looper.getMainLooper())
    private var callback: ConnectivityManager.NetworkCallback? = null
    private var endedByUs = false
    private var cabinLostAt: Long? = null
    private var ruledOutNetwork: String? = null
    private var checking = false

    fun attach(context: Context) {
        val app = context.applicationContext
        endedByUs = false
        // Someone who has used SkyMux once should not have to remember it on the next flight.
        FlightAlarm.arm(app)
        if (callback != null) return

        val request = NetworkRequest.Builder().addTransportType(NetworkCapabilities.TRANSPORT_WIFI).build()
        val cb = object : ConnectivityManager.NetworkCallback() {
            override fun onCapabilitiesChanged(network: Network, caps: NetworkCapabilities) {
                if (caps.hasCapability(NetworkCapabilities.NET_CAPABILITY_CAPTIVE_PORTAL)) pauseForSignIn(app)
            }

            override fun onLost(network: Network) {
                if (cabinLostAt == null && FlightMemory.isFlightNetwork(app, network)) {
                    cabinLostAt = SystemClock.elapsedRealtime()
                    scheduleTick(app)
                }
            }
        }
        context.getSystemService(ConnectivityManager::class.java).registerNetworkCallback(request, cb, handler)
        callback = cb
    }

    fun detach(context: Context) {
        callback?.let { context.getSystemService(ConnectivityManager::class.java).unregisterNetworkCallback(it) }
        callback = null
        handler.removeCallbacksAndMessages(null)
        cabinLostAt = null
        ruledOutNetwork = null
        checking = false
        if (!endedByUs) FlightAssist.onSessionEnded(context.applicationContext)
    }

    private fun pauseForSignIn(context: Context) {
        if (endedByUs || CabinNetworks.blockingSignIn(context) == null) return
        endedByUs = true
        AppLogBuffer.log("FLIGHT", "Wi-Fi needs a sign-in; stepping aside")
        FlightAssist.stop(context)
        FlightAssist.waitForSignIn(context)
    }

    private fun scheduleTick(context: Context) {
        handler.postDelayed({ tick(context) }, TICK_MS)
    }

    private fun tick(context: Context) {
        val lostAt = cabinLostAt ?: return
        val network = CabinNetworks.workingWifi(context)
        val id = network?.let { CabinNetworks.networkId(context, it) }
        val wifi = when {
            network == null -> FlightRules.Wifi.NONE
            FlightMemory.isFlightNetwork(context, network) -> FlightRules.Wifi.CABIN
            id == ruledOutNetwork -> FlightRules.Wifi.OTHER
            else -> {
                identify(context, network)
                FlightRules.Wifi.NONE
            }
        }
        if (wifi == FlightRules.Wifi.CABIN) {
            cabinLostAt = null
            return
        }
        val cm = context.getSystemService(ConnectivityManager::class.java)
        if (FlightRules.hasLanded(SystemClock.elapsedRealtime() - lostAt, wifi, CabinNetworks.hasMobileInternet(cm))) {
            endedByUs = true
            AppLogBuffer.log("FLIGHT", "Left the cabin Wi-Fi; turning off")
            FlightAssist.stop(context)
            TripStore(context).landed()
            FlightNotifications.showLanded(context)
            return
        }
        scheduleTick(context)
    }

    /** The cabin network often comes back under a new identity, so ask it who it is. */
    private fun identify(context: Context, network: Network) {
        if (checking) return
        checking = true
        thread(name = "flight-identify") {
            val result = try {
                FlightDetector.detectInBackground(network)
            } catch (_: Exception) {
                null
            }
            handler.post {
                checking = false
                if (result?.flight?.cabinWifi == CabinWifi.FLIGHT) {
                    FlightAssist.rememberFlight(context, network, result.flight)
                } else if (result?.conclusive == true) {
                    ruledOutNetwork = CabinNetworks.networkId(context, network)
                }
            }
        }
    }
}
