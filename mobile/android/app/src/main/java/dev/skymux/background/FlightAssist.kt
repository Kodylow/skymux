package dev.skymux.background

import android.Manifest
import android.app.Activity
import android.app.ActivityManager
import android.app.ApplicationExitInfo
import android.content.Context
import android.content.pm.PackageManager
import android.net.Network
import android.net.VpnService
import android.os.Build
import android.util.Log
import dev.skymux.engine.VpnState
import dev.skymux.flight.CabinNetworks
import dev.skymux.flight.CabinWifi
import dev.skymux.flight.FlightContext
import dev.skymux.flight.FlightMemory
import dev.skymux.flight.FlightMode
import dev.skymux.state.AppLogBuffer
import dev.skymux.state.AppPrefs
import dev.skymux.state.CredentialStore
import kotlin.math.abs

/**
 * Lets passengers use SkyMux without opening the app: it recognises cabin Wi-Fi, offers to connect
 * (or connects, if the user chose that), steps aside for the airline's sign-in page, and turns off
 * after landing.
 */
object FlightAssist {
    enum class StartResult { STARTED, WAITING_FOR_SIGN_IN, NEEDS_VPN_PERMISSION, NEEDS_APP }

    private const val TAG = "FlightAssist"
    private const val REQUEST_NOTIFICATIONS = 7301
    private const val LOOK_AGAIN_MS = 15 * 60_000L
    private const val REVIVE_AGAIN_MS = 60_000L
    private const val UPDATE_MS = 30_000L

    /** True while a start that this class made has not been reported as failed. */
    @Volatile
    private var startedHere = false

    fun setMode(context: Context, mode: FlightMode) {
        FlightMemory.saveMode(context, mode)
        if (mode == FlightMode.OFF) {
            FlightNotifications.cancelOffer(context)
            FlightAlarm.disarm(context)
            if (FlightMemory.isWaitAutomatic(context)) stopWaiting(context)
        } else {
            FlightAlarm.arm(context)
        }
    }

    /** Android 13 and later hide every notification until the user allows them. Asks once. */
    fun askForNotifications(activity: Activity): Boolean {
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.TIRAMISU) return false
        val permission = Manifest.permission.POST_NOTIFICATIONS
        if (activity.checkSelfPermission(permission) == PackageManager.PERMISSION_GRANTED) return false
        if (!FlightMemory.isFirstNotificationRequest(activity)) return false
        activity.requestPermissions(arrayOf(permission), REQUEST_NOTIFICATIONS)
        return true
    }

    /** Turns SkyMux on, or arranges for it to turn on once the airline's sign-in page is done. */
    internal fun start(context: Context, automatic: Boolean = false): StartResult {
        if (VpnService.prepare(context) != null) return StartResult.NEEDS_VPN_PERMISSION
        if (!hasUsableSettings(context)) return StartResult.NEEDS_APP
        FlightNotifications.cancelOffer(context)
        if (CabinNetworks.blockingSignIn(context) != null) {
            waitForSignIn(context, automatic)
            return StartResult.WAITING_FOR_SIGN_IN
        }
        stopWaiting(context)
        FlightMemory.saveAutomatic(context, automatic)
        startedHere = true
        VpnState.current = VpnState.State.CONNECTING
        VpnState.lastError = null
        return try {
            context.startForegroundService(Components.vpn(context, Components.ACTION_START))
            StartResult.STARTED
        } catch (e: IllegalStateException) {
            // Android 12+ may refuse a start from the background.
            Log.w(TAG, "Android refused to start the VPN service", e)
            VpnState.current = VpnState.State.DISCONNECTED
            startedHere = false
            StartResult.NEEDS_APP
        }
    }

    /** Turns SkyMux on again if the app ended while it was on. If it keeps ending, it stays off. */
    internal fun revive(context: Context, afterUpdate: Boolean = false) {
        if (VpnState.isOn) {
            FlightAlarm.reviveWhenGone(context, LOOK_AGAIN_MS)
            return
        }
        val prefs = AppPrefs(context)
        val onSince = prefs.onSince
        if (onSince == 0L) return
        // It counts once. Otherwise a start that fails or waits here would happen at a much later update.
        prefs.onSince = 0
        val now = System.currentTimeMillis()
        val isTooSoon = !afterUpdate && now - prefs.revivedAt in 0 until REVIVE_AGAIN_MS
        val isStopped = wasStoppedInAndroid(context, onSince)
        AppLogBuffer.log("VPN", "the app ended while SkyMux was on, stopped by the person: $isStopped, too soon: $isTooSoon")
        if (isTooSoon || isStopped) return
        prefs.revivedAt = now
        start(context, FlightMemory.wasAutomatic(context))
    }

    /** Whether the person ended the app in Android's own screens, which doesn't tell the app or cancel its jobs. */
    private fun wasStoppedInAndroid(context: Context, since: Long): Boolean {
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.R) return false
        // Android 13 gives an update the same reason.
        val updatedAt = context.packageManager.getPackageInfo(context.packageName, 0).lastUpdateTime
        return context.getSystemService(ActivityManager::class.java)
            .getHistoricalProcessExitReasons(null, 0, 0)
            .any {
                it.reason == ApplicationExitInfo.REASON_USER_REQUESTED && it.processName == context.packageName &&
                    it.timestamp >= since && abs(it.timestamp - updatedAt) > UPDATE_MS
            }
    }

    /** Called when the person opens the app. If SkyMux is off and nothing will turn it on, it is meant to be off. */
    internal fun forgetEnded(context: Context) {
        if (!VpnState.isOn && !FlightAlarm.isReviving(context)) AppPrefs(context).onSince = 0
    }

    internal fun stop(context: Context) {
        stopWaiting(context)
        if (VpnState.isOn) context.startService(Components.vpn(context, Components.ACTION_STOP))
    }

    private fun hasUsableSettings(context: Context): Boolean {
        val store = CredentialStore(context)
        if (store.getMode() == CredentialStore.MODE_DIRECT || !store.hasRelay()) return true
        return try {
            CredentialStore.validateForVpnStart(store.loadConfig() ?: return false)
            true
        } catch (e: Exception) {
            Log.w(TAG, "Saved relay settings are not usable", e)
            false
        }
    }

    // --- Airline sign-in page ---

    internal fun waitForSignIn(context: Context, automatic: Boolean = FlightMemory.wasAutomatic(context)) {
        FlightMemory.startWaiting(context, automatic)
        FlightNotifications.showSignIn(context)
        FlightAlarm.listen(context)
        FlightAlarm.watchSignIn(context)
    }

    internal fun stopWaiting(context: Context) {
        FlightMemory.stopWaiting(context)
        FlightNotifications.cancelSignIn(context)
    }

    internal fun resumeAfterSignIn(context: Context) {
        val automatic = FlightMemory.isWaitAutomatic(context)
        stopWaiting(context)
        if (start(context, automatic) != StartResult.STARTED) {
            FlightNotifications.showOffer(context, FlightMemory.flightLabel(context), CabinWifi.FLIGHT)
        }
    }

    // --- What we know about the current flight ---

    internal fun rememberFlight(context: Context, network: Network, flight: FlightContext) {
        FlightMemory.rememberFlight(context, network, flight)
        if (VpnState.isOn) FlightNotifications.refreshOngoing(context)
    }

    /** Called when the VPN service ends for a reason other than our own pause or landing. */
    internal fun onSessionEnded(context: Context) {
        val error = VpnState.lastError
        val failed = VpnState.current == VpnState.State.ERROR
        if (failed && startedHere) {
            FlightNotifications.showFailed(context, error)
        } else if (!failed && CabinNetworks.workingWifi(context)?.let { FlightMemory.isFlightNetwork(context, it) } == true) {
            FlightMemory.snoozeFlight(context)
        }
        startedHere = false
    }
}
