package dev.skymux.background

import android.app.PendingIntent
import android.app.job.JobInfo
import android.app.job.JobScheduler
import android.content.ComponentName
import android.content.Context
import android.net.ConnectivityManager
import android.net.NetworkCapabilities
import android.net.NetworkRequest
import android.os.Build
import dev.skymux.flight.CabinNetworks
import dev.skymux.flight.FlightMemory
import dev.skymux.flight.FlightMode
import dev.skymux.flight.FlightRules
import java.util.concurrent.TimeUnit

/**
 * Has Android wake SkyMux when the phone gets onto working Wi-Fi while SkyMux is not running.
 *
 * Android sends the Wi-Fi intent once per registration, and registering again on the same network
 * fires straight away. So after each check we wait for the phone to leave for mobile data (or for
 * [RECHECK_MS], since a phone in airplane mode never does) before listening again.
 */
internal object FlightAlarm {
    private const val JOB_CHECK = 7401
    private const val JOB_RECHECK = 7402
    private const val JOB_SIGN_IN = 7403
    const val JOB_REVIVE = 7404
    private const val KEY_ARMED = "armed"
    private val RECHECK_MS = TimeUnit.MINUTES.toMillis(15)
    private val RECHECK_MIN_MS = TimeUnit.MINUTES.toMillis(2)

    /** Starts watching. Called after the first connect, so an unused install does nothing. */
    fun arm(context: Context) {
        if (FlightMemory.mode(context) == FlightMode.OFF) return
        FlightMemory.prefs(context).edit().putBoolean(KEY_ARMED, true).apply()
        checkNow(context)
    }

    fun rearmAfterRestart(context: Context) {
        if (FlightMemory.prefs(context).getBoolean(KEY_ARMED, false)) arm(context)
    }

    fun disarm(context: Context) {
        FlightMemory.prefs(context).edit().remove(KEY_ARMED).apply()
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

    /**
     * Has Android look again whether the sign-in is done, now and then until it is. By itself Android does
     * that at once only after its own sign-in window. After a sign-in in a browser it takes ten minutes.
     */
    fun watchSignIn(context: Context) {
        val wifi = CabinNetworks.blockingSignIn(context) ?: return
        context.getSystemService(ConnectivityManager::class.java).reportNetworkConnectivity(wifi, true)
        val next = FlightRules.untilNextSignInLook(FlightMemory.msWaitingForSignIn(context))
        context.getSystemService(JobScheduler::class.java).schedule(
            JobInfo.Builder(JOB_SIGN_IN, ComponentName(context, Components.FLIGHT_CHECK))
                .setMinimumLatency(next)
                .setOverrideDeadline(next * 2)
                .build()
        )
    }

    private fun wifiReadyIntent(context: Context): PendingIntent = PendingIntent.getBroadcast(
        context,
        0,
        Components.intent(context, Components.FLIGHT_RECEIVER).setAction(Components.ACTION_WIFI_READY),
        PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
    )

    fun checkNow(context: Context) {
        val job = JobInfo.Builder(JOB_CHECK, ComponentName(context, Components.FLIGHT_CHECK))
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
            job.setExpedited(true)
        } else {
            job.setOverrideDeadline(0L)
        }
        val scheduler = context.getSystemService(JobScheduler::class.java)
        if (scheduler.schedule(job.build()) == JobScheduler.RESULT_FAILURE) {
            // Out of expedited quota: an ordinary job still runs, only later.
            scheduler.schedule(
                JobInfo.Builder(JOB_CHECK, ComponentName(context, Components.FLIGHT_CHECK))
                    .setOverrideDeadline(0L)
                    .build()
            )
        }
    }

    /**
     * Has Android start SkyMux again if it ends the app to free memory. A sticky service is not enough:
     * Android often unbinds the dead VPN first and then forgets to restart it. A network request leaves out
     * VPNs unless told otherwise, so this job can run only once SkyMux's own VPN is gone. The delay is
     * there because Android needs a moment to see a new VPN, and would run the job at once.
     */
    fun reviveWhenGone(context: Context, delayMs: Long = 5_000) {
        val job = JobInfo.Builder(JOB_REVIVE, ComponentName(context, Components.FLIGHT_CHECK))
            .setRequiredNetwork(
                NetworkRequest.Builder().addCapability(NetworkCapabilities.NET_CAPABILITY_INTERNET).build()
            )
            .setMinimumLatency(delayMs)
        context.getSystemService(JobScheduler::class.java).schedule(job.build())
    }

    fun isReviving(context: Context): Boolean =
        context.getSystemService(JobScheduler::class.java).getPendingJob(JOB_REVIVE) != null

    fun stopReviving(context: Context) {
        context.getSystemService(JobScheduler::class.java).cancel(JOB_REVIVE)
    }

    fun checkLater(context: Context) {
        val onMobileData = NetworkRequest.Builder()
            .addTransportType(NetworkCapabilities.TRANSPORT_CELLULAR)
            .addCapability(NetworkCapabilities.NET_CAPABILITY_INTERNET)
            .build()
        context.getSystemService(JobScheduler::class.java).schedule(
            JobInfo.Builder(JOB_RECHECK, ComponentName(context, Components.FLIGHT_CHECK))
                .setRequiredNetwork(onMobileData)
                .setMinimumLatency(RECHECK_MIN_MS)
                .setOverrideDeadline(RECHECK_MS)
                .build()
        )
    }
}
