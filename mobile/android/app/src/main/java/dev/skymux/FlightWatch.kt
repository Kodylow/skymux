package dev.skymux

import android.app.PendingIntent
import android.app.job.JobInfo
import android.app.job.JobParameters
import android.app.job.JobScheduler
import android.app.job.JobService
import android.content.BroadcastReceiver
import android.content.ComponentName
import android.content.Context
import android.content.Intent
import android.net.ConnectivityManager
import android.net.Network
import android.net.NetworkCapabilities
import android.net.NetworkRequest
import android.os.Build
import android.os.Handler
import android.os.Looper
import android.os.SystemClock
import java.util.concurrent.TimeUnit
import kotlin.concurrent.thread

/**
 * Notices when the phone gets onto working Wi-Fi while SkyMux is not running.
 *
 * Android sends the Wi-Fi intent once per registration, and registering again on the same network
 * fires straight away. So after each check we wait for the phone to leave for mobile data (or for
 * [RECHECK_MS], since a phone in airplane mode never does) before listening again.
 */
internal object FlightWatch {
    private const val JOB_CHECK = 7401
    private const val JOB_RECHECK = 7402
    private const val KEY_ARMED = "armed"
    private const val KEY_CHECKED_NETWORK = "checked_network"
    private val RECHECK_MS = TimeUnit.MINUTES.toMillis(15)
    private val RECHECK_MIN_MS = TimeUnit.MINUTES.toMillis(2)

    /** Starts watching. Called after the first connect, so an unused install does nothing. */
    fun arm(context: Context) {
        if (FlightAssist.mode(context) == FlightAssist.Mode.OFF) return
        FlightAssist.prefs(context).edit().putBoolean(KEY_ARMED, true).apply()
        checkNow(context)
    }

    fun rearmAfterRestart(context: Context) {
        if (FlightAssist.prefs(context).getBoolean(KEY_ARMED, false)) arm(context)
    }

    fun disarm(context: Context) {
        FlightAssist.prefs(context).edit().remove(KEY_ARMED).apply()
        context.getSystemService(ConnectivityManager::class.java)
            .unregisterNetworkCallback(wifiReadyIntent(context))
        context.getSystemService(JobScheduler::class.java).run {
            cancel(JOB_CHECK)
            cancel(JOB_RECHECK)
        }
    }

    /** Asks Android to wake us once Wi-Fi has real internet, which is after any sign-in page. */
    fun listen(context: Context) {
        val request = NetworkRequest.Builder()
            .addTransportType(NetworkCapabilities.TRANSPORT_WIFI)
            .addCapability(NetworkCapabilities.NET_CAPABILITY_VALIDATED)
            .build()
        context.getSystemService(ConnectivityManager::class.java)
            .registerNetworkCallback(request, wifiReadyIntent(context))
    }

    private fun wifiReadyIntent(context: Context): PendingIntent = PendingIntent.getBroadcast(
        context,
        0,
        Intent(context, FlightReceiver::class.java).setAction(FlightReceiver.ACTION_WIFI_READY),
        PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
    )

    fun checkNow(context: Context) {
        val job = JobInfo.Builder(JOB_CHECK, ComponentName(context, FlightCheckService::class.java))
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
            job.setExpedited(true)
        } else {
            job.setOverrideDeadline(0L)
        }
        val scheduler = context.getSystemService(JobScheduler::class.java)
        if (scheduler.schedule(job.build()) == JobScheduler.RESULT_FAILURE) {
            // Out of expedited quota: an ordinary job still runs, only later.
            scheduler.schedule(
                JobInfo.Builder(JOB_CHECK, ComponentName(context, FlightCheckService::class.java))
                    .setOverrideDeadline(0L)
                    .build()
            )
        }
    }

    private fun checkLater(context: Context) {
        val onMobileData = NetworkRequest.Builder()
            .addTransportType(NetworkCapabilities.TRANSPORT_CELLULAR)
            .addCapability(NetworkCapabilities.NET_CAPABILITY_INTERNET)
            .build()
        context.getSystemService(JobScheduler::class.java).schedule(
            JobInfo.Builder(JOB_RECHECK, ComponentName(context, FlightCheckService::class.java))
                .setRequiredNetwork(onMobileData)
                .setMinimumLatency(RECHECK_MIN_MS)
                .setOverrideDeadline(RECHECK_MS)
                .build()
        )
    }

    /** Looks at the current Wi-Fi and acts on it. Blocks on the network for several seconds. */
    fun check(context: Context) {
        val waiting = FlightAssist.isWaitingForSignIn(context)
        if (FlightAssist.mode(context) == FlightAssist.Mode.OFF && !waiting) return

        val wifi = FlightAssist.workingWifi(context)
        if (wifi == null) {
            listen(context)
            return
        }
        if (waiting) FlightAssist.resumeAfterSignIn(context)
        if (FlightAssist.mode(context) == FlightAssist.Mode.OFF) return

        val id = FlightAssist.networkId(context, wifi)
        val prefs = FlightAssist.prefs(context)
        if (prefs.getString(KEY_CHECKED_NETWORK, null) != id) {
            val result = FlightDetector.detectInBackground(wifi)
            if (result.conclusive) prefs.edit().putString(KEY_CHECKED_NETWORK, id).apply()
            act(context, wifi, result.flight)
        }
        checkLater(context)
    }

    private fun act(context: Context, wifi: Network, flight: FlightContext) {
        val cabin = flight.cabinWifi
        if (cabin == CabinWifi.FLIGHT) FlightAssist.rememberFlight(context, wifi, flight)
        val action = FlightRules.onWifi(
            mode = FlightAssist.mode(context),
            wifi = cabin,
            isOn = FlightAssist.isOn(),
            snoozed = FlightAssist.isSnoozed(context, flight),
        )
        val connected = action == FlightRules.Action.CONNECT &&
            FlightAssist.start(context, automatic = true) == FlightAssist.StartResult.STARTED
        if (action == FlightRules.Action.NOTHING || connected) return
        if (cabin == CabinWifi.SATELLITE) FlightAssist.snoozeSatellite(context, dismissed = false)
        FlightNotifications.showOffer(context, flight.flightLabel(), cabin)
    }
}

class FlightCheckService : JobService() {
    override fun onStartJob(params: JobParameters): Boolean {
        thread(name = "flight-check") {
            try {
                FlightWatch.check(applicationContext)
            } catch (e: Exception) {
                AppLogBuffer.log("FLIGHT", "check failed: ${e.javaClass.simpleName}: ${e.message}")
            } finally {
                jobFinished(params, false)
            }
        }
        return true
    }

    override fun onStopJob(params: JobParameters): Boolean = true
}

class FlightReceiver : BroadcastReceiver() {
    override fun onReceive(context: Context, intent: Intent) {
        when (intent.action) {
            ACTION_WIFI_READY -> FlightWatch.checkNow(context)
            Intent.ACTION_BOOT_COMPLETED, Intent.ACTION_MY_PACKAGE_REPLACED ->
                FlightWatch.rearmAfterRestart(context)
            ACTION_FLIGHT_DISMISSED -> FlightAssist.snoozeFlight(context)
            ACTION_SATELLITE_DISMISSED -> FlightAssist.snoozeSatellite(context, dismissed = true)
            ACTION_CANCEL_WAITING -> FlightAssist.stopWaiting(context)
            ACTION_ASK_FIRST -> {
                FlightAssist.setMode(context, FlightAssist.Mode.ASK)
                if (FlightAssist.isOn()) FlightNotifications.refreshOngoing(context)
            }
        }
    }

    companion object {
        const val ACTION_WIFI_READY = "dev.skymux.WIFI_READY"
        const val ACTION_FLIGHT_DISMISSED = "dev.skymux.FLIGHT_DISMISSED"
        const val ACTION_SATELLITE_DISMISSED = "dev.skymux.SATELLITE_DISMISSED"
        const val ACTION_CANCEL_WAITING = "dev.skymux.CANCEL_WAITING"
        const val ACTION_ASK_FIRST = "dev.skymux.ASK_FIRST"
    }
}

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
        FlightWatch.arm(app)
        if (callback != null) return

        val request = NetworkRequest.Builder().addTransportType(NetworkCapabilities.TRANSPORT_WIFI).build()
        val cb = object : ConnectivityManager.NetworkCallback() {
            override fun onCapabilitiesChanged(network: Network, caps: NetworkCapabilities) {
                if (caps.hasCapability(NetworkCapabilities.NET_CAPABILITY_CAPTIVE_PORTAL)) pauseForSignIn(app)
            }

            override fun onLost(network: Network) {
                if (cabinLostAt == null && FlightAssist.isFlightNetwork(app, network)) {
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
        if (endedByUs || FlightAssist.blockingSignIn(context) == null) return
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
        val network = FlightAssist.workingWifi(context)
        val id = network?.let { FlightAssist.networkId(context, it) }
        val wifi = when {
            network == null -> FlightRules.Wifi.NONE
            FlightAssist.isFlightNetwork(context, network) -> FlightRules.Wifi.CABIN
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
        if (FlightRules.hasLanded(SystemClock.elapsedRealtime() - lostAt, wifi, FlightAssist.hasMobileInternet(cm))) {
            endedByUs = true
            AppLogBuffer.log("FLIGHT", "Left the cabin Wi-Fi; turning off")
            FlightAssist.stop(context)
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
                    ruledOutNetwork = FlightAssist.networkId(context, network)
                }
            }
        }
    }
}
