package dev.skymux.background

import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.content.IntentFilter
import android.net.ConnectivityManager
import android.net.Network
import android.net.NetworkCapabilities
import android.net.NetworkRequest
import android.os.Handler
import android.os.HandlerThread
import android.os.SystemClock
import android.provider.Settings
import android.util.Log
import dev.skymux.engine.EngineStatus
import dev.skymux.engine.SkyMuxBridge
import dev.skymux.flight.FlightDetector
import dev.skymux.flight.FlightMemory
import dev.skymux.state.AppLogBuffer
import dev.skymux.state.MobileDataMeter
import dev.skymux.state.MobileDataPlan
import dev.skymux.state.MobileDataRules
import java.time.YearMonth
import java.util.concurrent.TimeUnit
import kotlin.concurrent.thread
import org.json.JSONObject

/**
 * Lets the engine use mobile data beside Wi-Fi while SkyMux is on, if the person turned that on. It
 * asks Android for mobile data only on Wi-Fi that was checked for a plane, and never in flight mode.
 * The engine decides when it is worth using, and stops at the allowance it is given.
 *
 * Android's answers and the timers run on one thread of its own, because calls into the engine can
 * block. The service calls [engineStarted] and [engineStopping] from other threads.
 */
internal class MobileData(context: Context) {
    private val app = context.applicationContext
    private val connectivity = app.getSystemService(ConnectivityManager::class.java)
    private val plan = MobileDataPlan(app)
    private val meter = MobileDataMeter()
    private val looper = HandlerThread("mobile-data").apply { start() }
    private val handler = Handler(looper.looper)

    /** What the engine was last given. */
    private data class Given(val network: Network, val month: YearMonth)

    private var engineRuns = false
    private var wifi: Network? = null
    private var wifiLostAt: Long? = null

    /** The Wi-Fi network that was checked and doesn't look like a plane's. */
    private var groundWifi: Network? = null
    private var isChecking = false
    private var nextCheckAt = 0L
    private var request: ConnectivityManager.NetworkCallback? = null
    private var mobile: Network? = null
    private var given: Given? = null

    /** The person changed the limit, so the engine needs a new allowance. */
    private var isLimitNew = false

    /** Wi-Fi networks that reach the internet, the newest last. Only the handler's thread uses it. */
    private val workingWifi = LinkedHashSet<Network>()

    /**
     * Asks for Wi-Fi by name. The app's default network is no help, because while SkyMux is on
     * Android names the VPN there, which reports Wi-Fi too but can't be checked for a plane.
     */
    private val wifiNetworks = object : ConnectivityManager.NetworkCallback() {
        override fun onCapabilitiesChanged(network: Network, caps: NetworkCapabilities) {
            if (caps.hasCapability(NetworkCapabilities.NET_CAPABILITY_VALIDATED)) {
                workingWifi.add(network)
            } else {
                workingWifi.remove(network)
            }
            wifiIs(workingWifi.lastOrNull())
        }

        override fun onLost(network: Network) {
            workingWifi.remove(network)
            wifiIs(workingWifi.lastOrNull())
        }
    }

    private val flightModeReceiver = object : BroadcastReceiver() {
        override fun onReceive(context: Context, intent: Intent) = update()
    }

    private val tick = Runnable { update() }

    fun attach() {
        try {
            // Unless told otherwise, a request leaves out VPNs.
            val wanted = NetworkRequest.Builder()
                .addTransportType(NetworkCapabilities.TRANSPORT_WIFI)
                .addCapability(NetworkCapabilities.NET_CAPABILITY_INTERNET)
                .build()
            connectivity.registerNetworkCallback(wanted, wifiNetworks, handler)
        } catch (e: RuntimeException) {
            Log.w(TAG, "Can't see the phone's Wi-Fi, so mobile data stays unused", e)
        }
        val changes = IntentFilter(Intent.ACTION_AIRPLANE_MODE_CHANGED)
        changes.addAction(ConnectivityManager.ACTION_RESTRICT_BACKGROUND_CHANGED)
        app.registerReceiver(flightModeReceiver, changes, null, handler)
        plan.onChoice {
            handler.post {
                synchronized(this) { isLimitNew = true }
                update()
            }
        }
    }

    fun detach() {
        plan.ignoreChoices()
        app.unregisterReceiver(flightModeReceiver)
        try {
            connectivity.unregisterNetworkCallback(wifiNetworks)
        } catch (_: IllegalArgumentException) {
            // Registration failed in attach.
        }
        handler.removeCallbacksAndMessages(null)
        handler.post { releaseMobile() }
        looper.quitSafely()
    }

    /** The engine runs with a relay, and counts from zero. */
    @Synchronized
    fun engineStarted() {
        meter.start()
        given = null
        engineRuns = true
        handler.post { update() }
    }

    /** Call it before the engine stops, or its last count is lost. */
    @Synchronized
    fun engineStopping() {
        if (!engineRuns) return
        engineRuns = false
        given = null
        plan.add(meter.finish(status()))
        handler.post { update() }
    }

    @Synchronized
    private fun wifiIs(network: Network?) {
        if (network == wifi) return
        wifiLostAt = if (network == null && given != null) SystemClock.elapsedRealtime() else null
        wifi = network
        Log.i(TAG, "Working Wi-Fi: network $network")
        nextCheckAt = 0
        update()
    }

    @Synchronized
    private fun update() {
        handler.removeCallbacks(tick)
        if (!engineRuns) return releaseMobile()
        plan.add(meter.read(if (given == null) null else status()))
        val wifi = wifi
        if (!MobileDataRules.mayUse(phone()) || wifi != null && FlightMemory.isFlightNetwork(app, wifi)) {
            stopUsing()
            releaseMobile()
            return
        }
        handler.postDelayed(tick, if (wifi == null) MobileDataRules.AFTER_WIFI_MS else TICK_MS)
        if (wifi != null && wifi != groundWifi) {
            // Moving from one Wi-Fi to another starts over too.
            stopUsing()
            releaseMobile()
            checkForPlane(wifi)
            return
        }
        if (request == null) requestMobile()
        val network = mobile ?: return stopUsing()
        val next = Given(network, plan.month)
        if (next != given || isLimitNew) use(next)
    }

    private fun phone() = MobileDataRules.Phone(
        turnedOn = plan.isOn,
        isUsedUp = plan.isUsedUp,
        flightMode = Settings.Global.getInt(app.contentResolver, Settings.Global.AIRPLANE_MODE_ON, 0) != 0,
        dataSaver = connectivity.restrictBackgroundStatus == ConnectivityManager.RESTRICT_BACKGROUND_STATUS_ENABLED,
        onWifi = wifi != null,
        msSinceWifi = wifiLostAt?.let { SystemClock.elapsedRealtime() - it },
    )

    /** Asks the network who it is, which takes seconds. After an unclear answer it asks again later. */
    private fun checkForPlane(network: Network) {
        val now = SystemClock.elapsedRealtime()
        if (isChecking || now < nextCheckAt) return
        isChecking = true
        nextCheckAt = now + CHECK_AGAIN_MS
        thread(name = "mobile-data-check") {
            val check = FlightDetector.detectInBackground(network)
            val isOnGround = MobileDataRules.isOnGround(check)
            handler.post {
                synchronized(this) {
                    isChecking = false
                    if (isOnGround) groundWifi = network
                }
                say(
                    when {
                        isOnGround -> "This Wi-Fi is not a plane's"
                        check.conclusive ->
                            "This Wi-Fi looks like a plane's: ${check.flight.airline ?: check.flight.provider}"
                        else -> "Could not tell whether this Wi-Fi is a plane's"
                    },
                )
                if (isOnGround) update()
            }
        }
    }

    private fun requestMobile() {
        val wanted = NetworkRequest.Builder()
            .addTransportType(NetworkCapabilities.TRANSPORT_CELLULAR)
            .addCapability(NetworkCapabilities.NET_CAPABILITY_INTERNET)
            .build()
        val callback = object : ConnectivityManager.NetworkCallback() {
            override fun onCapabilitiesChanged(network: Network, caps: NetworkCapabilities) {
                val usable = caps.hasCapability(NetworkCapabilities.NET_CAPABILITY_VALIDATED) &&
                    // Data abroad can cost many times as much.
                    caps.hasCapability(NetworkCapabilities.NET_CAPABILITY_NOT_ROAMING)
                mobileIs(this, network.takeIf { usable })
            }

            override fun onLost(network: Network) = mobileIs(this, null)
        }
        try {
            connectivity.requestNetwork(wanted, callback, handler)
            request = callback
        } catch (e: RuntimeException) {
            // Android limits how many requests an app may have, and the permission can be missing.
            Log.w(TAG, "Could not ask for mobile data", e)
        }
    }

    @Synchronized
    private fun mobileIs(from: ConnectivityManager.NetworkCallback, network: Network?) {
        if (from != request || network == mobile) return
        mobile = network
        say(if (network == null) "Mobile data is gone or roaming" else "Mobile data is ready")
        update()
    }

    @Synchronized
    private fun releaseMobile() {
        request?.let(connectivity::unregisterNetworkCallback)
        request = null
        mobile = null
    }

    private fun use(next: Given) {
        val options = JSONObject()
            .put("android_network", next.network.networkHandle)
            .put("allowance_bytes", plan.leftBytes)
        if (SkyMuxBridge.useExtraNetwork(options.toString()) == 0) {
            given = next
            isLimitNew = false
            say("Mobile data may be used beside Wi-Fi")
        } else {
            Log.w(TAG, "The engine refused mobile data: ${SkyMuxBridge.lastError()}")
        }
    }

    private fun stopUsing() {
        if (given == null) return
        given = null
        SkyMuxBridge.useExtraNetwork(null)
        // What was on its way until now counts too.
        plan.add(meter.read(status()))
        say("Mobile data is no longer used beside Wi-Fi")
    }

    /** For problem reports, which must show why mobile data was or wasn't used. */
    private fun say(what: String) {
        Log.i(TAG, what)
        AppLogBuffer.log("MOBILE", what)
    }

    private fun status(): EngineStatus? = EngineStatus.parse(SkyMuxBridge.statusJson())

    private companion object {
        const val TAG = "MobileData"
        val TICK_MS: Long = TimeUnit.SECONDS.toMillis(15)
        val CHECK_AGAIN_MS: Long = TimeUnit.MINUTES.toMillis(1)
    }
}
