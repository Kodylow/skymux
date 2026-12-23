package dev.skymux

import android.Manifest
import android.app.Activity
import android.content.Context
import android.content.Intent
import android.content.SharedPreferences
import android.content.pm.PackageManager
import android.net.ConnectivityManager
import android.net.Network
import android.net.NetworkCapabilities
import android.net.VpnService
import android.os.Build
import android.provider.Settings
import android.util.Log
import java.util.concurrent.TimeUnit

/**
 * Lets passengers use SkyMux without opening the app: it recognises cabin Wi-Fi, offers to connect
 * (or connects, if the user chose that), steps aside for the airline's sign-in page, and turns off
 * after landing.
 */
object FlightAssist {
    enum class Mode {
        /** Never look for cabin Wi-Fi in the background. */
        OFF,

        /** Show a notification that connects with one tap. */
        ASK,

        /** Connect without asking. Only ever set by the user. */
        AUTO,
    }

    enum class StartResult { STARTED, WAITING_FOR_SIGN_IN, NEEDS_VPN_PERMISSION, NEEDS_APP }

    /** Opens the app to finish turning on, for example when VPN access has not been granted yet. */
    const val ACTION_CONNECT = "dev.skymux.CONNECT"

    private const val TAG = "FlightAssist"
    private const val PREFS = "flight_assist"
    private const val KEY_MODE = "mode"
    private const val KEY_WAITING_SINCE = "waiting_for_sign_in_since"
    private const val KEY_WAITING_AUTO = "waiting_auto"
    private const val KEY_AUTO_SESSION = "auto_session"
    private const val KEY_FLIGHT_NETWORK = "flight_network"
    private const val KEY_FLIGHT_LABEL = "flight_label"
    private const val KEY_SNOOZE_UNTIL = "snooze_until"
    private const val KEY_SNOOZE_LABEL = "snooze_label"
    private const val KEY_SATELLITE_QUIET_UNTIL = "satellite_quiet_until"
    private const val KEY_ASKED_NOTIFICATIONS = "asked_notifications"
    private const val REQUEST_NOTIFICATIONS = 7301

    private val SIGN_IN_WINDOW_MS = TimeUnit.HOURS.toMillis(1)
    private val FLIGHT_SNOOZE_MS = TimeUnit.HOURS.toMillis(6)
    private val SATELLITE_REPEAT_MS = TimeUnit.DAYS.toMillis(1)
    private val SATELLITE_SNOOZE_MS = TimeUnit.DAYS.toMillis(30)

    /** True while a start that this class made has not been reported as failed. */
    @Volatile
    private var startedHere = false

    internal fun prefs(context: Context): SharedPreferences =
        context.applicationContext.getSharedPreferences(PREFS, Context.MODE_PRIVATE)

    fun mode(context: Context): Mode {
        val saved = prefs(context).getString(KEY_MODE, null)
        return Mode.entries.firstOrNull { it.name == saved } ?: Mode.ASK
    }

    fun setMode(context: Context, mode: Mode) {
        prefs(context).edit().putString(KEY_MODE, mode.name).apply()
        if (mode == Mode.OFF) {
            FlightNotifications.cancelOffer(context)
            FlightWatch.disarm(context)
        } else {
            FlightWatch.arm(context)
        }
    }

    /** Android 13 and later hide every notification until the user allows them. Asks once. */
    fun askForNotifications(activity: Activity): Boolean {
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.TIRAMISU) return false
        val permission = Manifest.permission.POST_NOTIFICATIONS
        if (activity.checkSelfPermission(permission) == PackageManager.PERMISSION_GRANTED) return false
        if (prefs(activity).getBoolean(KEY_ASKED_NOTIFICATIONS, false)) return false
        prefs(activity).edit().putBoolean(KEY_ASKED_NOTIFICATIONS, true).apply()
        activity.requestPermissions(arrayOf(permission), REQUEST_NOTIFICATIONS)
        return true
    }

    fun isOn(): Boolean = SkyMuxVpnService.currentState.let {
        it == SkyMuxVpnService.State.CONNECTED || it == SkyMuxVpnService.State.CONNECTING
    }

    /** Turns SkyMux on, or arranges for it to turn on once the airline's sign-in page is done. */
    internal fun start(context: Context, automatic: Boolean = false): StartResult {
        if (VpnService.prepare(context) != null) return StartResult.NEEDS_VPN_PERMISSION
        if (!hasUsableSettings(context)) return StartResult.NEEDS_APP
        FlightNotifications.cancelOffer(context)
        if (blockingSignIn(context) != null) {
            waitForSignIn(context, automatic)
            return StartResult.WAITING_FOR_SIGN_IN
        }
        stopWaiting(context)
        prefs(context).edit().putBoolean(KEY_AUTO_SESSION, automatic).apply()
        startedHere = true
        SkyMuxVpnService.currentState = SkyMuxVpnService.State.CONNECTING
        SkyMuxVpnService.lastServiceError = null
        return try {
            context.startForegroundService(vpnIntent(context, SkyMuxVpnService.ACTION_START))
            StartResult.STARTED
        } catch (e: IllegalStateException) {
            // Android 12+ may refuse a start from the background.
            Log.w(TAG, "Android refused to start the VPN service", e)
            SkyMuxVpnService.currentState = SkyMuxVpnService.State.DISCONNECTED
            startedHere = false
            StartResult.NEEDS_APP
        }
    }

    internal fun stop(context: Context) {
        stopWaiting(context)
        if (isOn()) context.startService(vpnIntent(context, SkyMuxVpnService.ACTION_STOP))
    }

    internal fun vpnIntent(context: Context, action: String): Intent =
        Intent(context, SkyMuxVpnService::class.java).setAction(action)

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

    /** True when SkyMux is off because the airline's sign-in page has to be completed first. */
    fun isWaitingForSignIn(context: Context): Boolean {
        val age = System.currentTimeMillis() - prefs(context).getLong(KEY_WAITING_SINCE, 0L)
        return !isOn() && age in 0 until SIGN_IN_WINDOW_MS
    }

    internal fun waitForSignIn(context: Context, automatic: Boolean = wasAutomatic(context)) {
        prefs(context).edit()
            .putLong(KEY_WAITING_SINCE, System.currentTimeMillis())
            .putBoolean(KEY_WAITING_AUTO, automatic)
            .apply()
        FlightNotifications.showSignIn(context)
        FlightWatch.listen(context)
    }

    internal fun stopWaiting(context: Context) {
        prefs(context).edit().remove(KEY_WAITING_SINCE).apply()
        FlightNotifications.cancelSignIn(context)
    }

    internal fun resumeAfterSignIn(context: Context) {
        val automatic = prefs(context).getBoolean(KEY_WAITING_AUTO, false)
        stopWaiting(context)
        if (start(context, automatic) != StartResult.STARTED) {
            FlightNotifications.showOffer(context, flightLabel(context), CabinWifi.FLIGHT)
        }
    }

    /** The Wi-Fi network that still needs a sign-in, unless mobile data already gives a way out. */
    internal fun blockingSignIn(context: Context): Network? {
        val cm = context.getSystemService(ConnectivityManager::class.java)
        if (hasMobileInternet(cm)) return null
        return findNetwork(cm, NetworkCapabilities.TRANSPORT_WIFI, NetworkCapabilities.NET_CAPABILITY_CAPTIVE_PORTAL)
    }

    internal fun workingWifi(context: Context): Network? {
        val cm = context.getSystemService(ConnectivityManager::class.java)
        return findNetwork(cm, NetworkCapabilities.TRANSPORT_WIFI, NetworkCapabilities.NET_CAPABILITY_VALIDATED)
    }

    internal fun hasMobileInternet(cm: ConnectivityManager): Boolean = findNetwork(
        cm,
        NetworkCapabilities.TRANSPORT_CELLULAR,
        NetworkCapabilities.NET_CAPABILITY_VALIDATED,
    ) != null

    @Suppress("DEPRECATION") // allNetworks is the only way to look without registering a callback.
    private fun findNetwork(cm: ConnectivityManager, transport: Int, capability: Int): Network? =
        cm.allNetworks.firstOrNull { network ->
            val caps = cm.getNetworkCapabilities(network)
            // A VPN also reports the transport beneath it, so SkyMux itself must be ruled out.
            caps != null && caps.hasTransport(transport) && caps.hasCapability(capability) &&
                caps.hasCapability(NetworkCapabilities.NET_CAPABILITY_NOT_VPN)
        }

    // --- What we know about the current flight ---

    /** Network handles restart after a reboot, so the boot count keeps old ones from matching. */
    internal fun networkId(context: Context, network: Network): String {
        val boot = Settings.Global.getInt(context.contentResolver, Settings.Global.BOOT_COUNT, 0)
        return "$boot:${network.networkHandle}"
    }

    internal fun rememberFlight(context: Context, network: Network, flight: FlightContext) {
        prefs(context).edit()
            .putString(KEY_FLIGHT_NETWORK, networkId(context, network))
            .putString(KEY_FLIGHT_LABEL, flight.flightLabel())
            .apply()
        if (isOn()) FlightNotifications.refreshOngoing(context)
    }

    internal fun isFlightNetwork(context: Context, network: Network): Boolean =
        prefs(context).getString(KEY_FLIGHT_NETWORK, null) == networkId(context, network)

    internal fun flightLabel(context: Context): String? = prefs(context).getString(KEY_FLIGHT_LABEL, null)

    /** The flight's name, but only while the phone is on that flight's Wi-Fi. */
    internal fun currentFlightLabel(context: Context): String? =
        workingWifi(context)?.takeIf { isFlightNetwork(context, it) }?.let { flightLabel(context) }

    internal fun wasAutomatic(context: Context): Boolean = prefs(context).getBoolean(KEY_AUTO_SESSION, false)

    // --- Not nagging ---

    internal fun snoozeFlight(context: Context) {
        prefs(context).edit()
            .putLong(KEY_SNOOZE_UNTIL, System.currentTimeMillis() + FLIGHT_SNOOZE_MS)
            .putString(KEY_SNOOZE_LABEL, flightLabel(context))
            .apply()
    }

    internal fun snoozeSatellite(context: Context, dismissed: Boolean) {
        val quietFor = if (dismissed) SATELLITE_SNOOZE_MS else SATELLITE_REPEAT_MS
        prefs(context).edit()
            .putLong(KEY_SATELLITE_QUIET_UNTIL, System.currentTimeMillis() + quietFor)
            .apply()
    }

    internal fun isSnoozed(context: Context, flight: FlightContext): Boolean {
        val p = prefs(context)
        val now = System.currentTimeMillis()
        return if (flight.cabinWifi == CabinWifi.SATELLITE) {
            now < p.getLong(KEY_SATELLITE_QUIET_UNTIL, 0L)
        } else {
            now < p.getLong(KEY_SNOOZE_UNTIL, 0L) &&
                FlightRules.sameFlight(p.getString(KEY_SNOOZE_LABEL, null), flight.flightLabel())
        }
    }

    /** Called when the VPN service ends for a reason other than our own pause or landing. */
    internal fun onSessionEnded(context: Context) {
        val error = SkyMuxVpnService.lastServiceError
        val failed = SkyMuxVpnService.currentState == SkyMuxVpnService.State.ERROR
        if (failed && startedHere) {
            FlightNotifications.showFailed(context, error)
        } else if (!failed && workingWifi(context)?.let { isFlightNetwork(context, it) } == true) {
            snoozeFlight(context)
        }
        startedHere = false
    }
}

/** The decisions, kept free of Android types so they can be tested directly. */
internal object FlightRules {
    enum class Action { NOTHING, OFFER, CONNECT }

    enum class Wifi { NONE, CABIN, OTHER }

    private val LEFT_CABIN_MS = TimeUnit.MINUTES.toMillis(2)
    private val NO_NETWORK_MS = TimeUnit.MINUTES.toMillis(30)

    fun onWifi(mode: FlightAssist.Mode, wifi: CabinWifi, isOn: Boolean, snoozed: Boolean): Action = when {
        wifi == CabinWifi.NONE || isOn || snoozed || mode == FlightAssist.Mode.OFF -> Action.NOTHING
        mode == FlightAssist.Mode.AUTO && wifi == CabinWifi.FLIGHT -> Action.CONNECT
        else -> Action.OFFER
    }

    /**
     * Cabin Wi-Fi drops often in the air, so losing it alone is not landing. Mobile data or a
     * different Wi-Fi network is, once it has lasted long enough to rule out a brief gap.
     */
    fun hasLanded(msSinceCabinWifi: Long, wifi: Wifi, mobileInternet: Boolean): Boolean = when {
        wifi == Wifi.CABIN -> false
        wifi == Wifi.OTHER || mobileInternet -> msSinceCabinWifi >= LEFT_CABIN_MS
        else -> msSinceCabinWifi >= NO_NETWORK_MS
    }

    /** An unknown flight counts as the same one, so a gap in the data never causes a repeat offer. */
    fun sameFlight(a: String?, b: String?): Boolean = a == null || b == null || a == b
}
