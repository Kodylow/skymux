package dev.skymux.background

import android.app.job.JobParameters
import android.app.job.JobService
import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.net.Network
import dev.skymux.engine.VpnState
import dev.skymux.flight.CabinNetworks
import dev.skymux.flight.CabinWifi
import dev.skymux.flight.FlightContext
import dev.skymux.flight.FlightDetector
import dev.skymux.flight.FlightMemory
import dev.skymux.flight.FlightMode
import dev.skymux.flight.FlightRules
import dev.skymux.state.AppLogBuffer
import dev.skymux.state.AppPrefs
import kotlin.concurrent.thread

/** Looks at the Wi-Fi the phone has joined, and offers SkyMux or turns it on. */
internal object FlightWatch {
    private const val KEY_CHECKED_NETWORK = "checked_network"

    /** Looks at the current Wi-Fi and acts on it. Blocks on the network for several seconds. */
    fun check(context: Context) {
        val waiting = FlightMemory.isWaitingForSignIn(context)
        if (FlightMemory.mode(context) == FlightMode.OFF && !waiting) return

        val wifi = CabinNetworks.workingWifi(context)
        if (wifi == null) {
            FlightAlarm.listen(context)
            if (waiting) FlightAlarm.watchSignIn(context)
            return
        }
        if (waiting) FlightAssist.resumeAfterSignIn(context)
        if (FlightMemory.mode(context) == FlightMode.OFF) return

        val id = CabinNetworks.networkId(context, wifi)
        val prefs = FlightMemory.prefs(context)
        if (prefs.getString(KEY_CHECKED_NETWORK, null) != id) {
            val result = FlightDetector.detectInBackground(wifi)
            if (result.conclusive) prefs.edit().putString(KEY_CHECKED_NETWORK, id).apply()
            act(context, wifi, result.flight)
        }
        FlightAlarm.checkLater(context)
    }

    private fun act(context: Context, wifi: Network, flight: FlightContext) {
        val cabin = flight.cabinWifi
        if (cabin == CabinWifi.FLIGHT) FlightAssist.rememberFlight(context, wifi, flight)
        val action = FlightRules.onWifi(
            mode = FlightMemory.mode(context),
            wifi = cabin,
            isOn = VpnState.isOn,
            snoozed = FlightMemory.isSnoozed(context, flight),
        )
        val connected = action == FlightRules.Action.CONNECT &&
            FlightAssist.start(context, automatic = true) == FlightAssist.StartResult.STARTED
        if (action == FlightRules.Action.NOTHING || connected) return
        if (cabin == CabinWifi.SATELLITE) FlightMemory.snoozeSatellite(context, dismissed = false)
        FlightNotifications.showOffer(context, flight.flightLabel(), cabin)
    }
}

class FlightCheckService : JobService() {
    override fun onStartJob(params: JobParameters): Boolean {
        thread(name = "flight-check") {
            try {
                if (params.jobId == FlightAlarm.JOB_REVIVE) {
                    FlightAssist.revive(applicationContext)
                } else {
                    FlightWatch.check(applicationContext)
                }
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
            Components.ACTION_WIFI_READY -> FlightAlarm.checkNow(context)
            Intent.ACTION_BOOT_COMPLETED -> {
                AppPrefs(context).endedOn = false // After a restart, SkyMux waits for the switch.
                FlightAlarm.rearmAfterRestart(context)
            }
            Intent.ACTION_MY_PACKAGE_REPLACED -> {
                FlightAlarm.rearmAfterRestart(context)
                // An update ends the app, and Android doesn't start it again.
                FlightAssist.revive(context, afterUpdate = true)
            }
            Components.ACTION_FLIGHT_DISMISSED -> FlightMemory.snoozeFlight(context)
            Components.ACTION_SATELLITE_DISMISSED -> FlightMemory.snoozeSatellite(context, dismissed = true)
            Components.ACTION_CANCEL_WAITING -> FlightAssist.stopWaiting(context)
            Components.ACTION_ASK_FIRST -> {
                FlightAssist.setMode(context, FlightMode.ASK)
                if (VpnState.isOn) FlightNotifications.refreshOngoing(context)
            }
        }
    }
}
