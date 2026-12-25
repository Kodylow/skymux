package dev.skymux.flight

import android.content.Context
import android.content.SharedPreferences
import android.net.Network
import dev.skymux.engine.VpnState
import java.util.concurrent.TimeUnit

/** What SkyMux remembers between flights: the person's choice, the flight, and what not to repeat. */
internal object FlightMemory {
    private const val PREFS = "flight_assist"
    private const val KEY_MODE = "mode"
    private const val KEY_WAITING_SINCE = "waiting_for_sign_in_since"
    private const val KEY_WAITING_AUTO = "waiting_auto"
    private const val KEY_AUTO_SESSION = "auto_session"
    private const val KEY_FLIGHT_NETWORK = "flight_network"
    private const val KEY_FLIGHT_LABEL = "flight_label"
    private const val KEY_FLIGHT_AIRLINE = "flight_airline"
    private const val KEY_FLIGHT_ROUTE = "flight_route"
    private const val KEY_SNOOZE_UNTIL = "snooze_until"
    private const val KEY_SNOOZE_LABEL = "snooze_label"
    private const val KEY_SATELLITE_QUIET_UNTIL = "satellite_quiet_until"
    private const val KEY_ASKED_NOTIFICATIONS = "asked_notifications"

    private val SIGN_IN_WINDOW_MS = TimeUnit.HOURS.toMillis(1)
    private val FLIGHT_SNOOZE_MS = TimeUnit.HOURS.toMillis(6)
    private val SATELLITE_REPEAT_MS = TimeUnit.DAYS.toMillis(1)
    private val SATELLITE_SNOOZE_MS = TimeUnit.DAYS.toMillis(30)

    fun prefs(context: Context): SharedPreferences =
        context.applicationContext.getSharedPreferences(PREFS, Context.MODE_PRIVATE)

    fun mode(context: Context): FlightMode {
        val saved = prefs(context).getString(KEY_MODE, null)
        return FlightMode.entries.firstOrNull { it.name == saved } ?: FlightMode.ASK
    }

    /** True when SkyMux is off because the airline's sign-in page has to be completed first. */
    fun isWaitingForSignIn(context: Context): Boolean =
        !VpnState.isOn && msWaitingForSignIn(context) in 0 until SIGN_IN_WINDOW_MS

    fun msWaitingForSignIn(context: Context): Long =
        System.currentTimeMillis() - prefs(context).getLong(KEY_WAITING_SINCE, 0L)

    fun saveMode(context: Context, mode: FlightMode) = prefs(context).edit().putString(KEY_MODE, mode.name).apply()

    fun startWaiting(context: Context, automatic: Boolean) = prefs(context).edit()
        .putLong(KEY_WAITING_SINCE, System.currentTimeMillis())
        .putBoolean(KEY_WAITING_AUTO, automatic)
        .apply()

    fun stopWaiting(context: Context) = prefs(context).edit().remove(KEY_WAITING_SINCE).apply()

    /** Whether the start that waits for a sign-in was SkyMux's own idea. */
    fun isWaitAutomatic(context: Context): Boolean = prefs(context).getBoolean(KEY_WAITING_AUTO, false)

    fun saveAutomatic(context: Context, automatic: Boolean) =
        prefs(context).edit().putBoolean(KEY_AUTO_SESSION, automatic).apply()

    fun rememberFlight(context: Context, network: Network, flight: FlightContext) = prefs(context).edit()
        .putString(KEY_FLIGHT_NETWORK, CabinNetworks.networkId(context, network))
        .putString(KEY_FLIGHT_LABEL, flight.flightLabel())
        .putString(KEY_FLIGHT_AIRLINE, flight.airline)
        .putString(KEY_FLIGHT_ROUTE, flight.route)
        .apply()

    /** True the first time it is called on this phone. */
    fun isFirstNotificationRequest(context: Context): Boolean {
        if (prefs(context).getBoolean(KEY_ASKED_NOTIFICATIONS, false)) return false
        prefs(context).edit().putBoolean(KEY_ASKED_NOTIFICATIONS, true).apply()
        return true
    }

    fun isFlightNetwork(context: Context, network: Network): Boolean =
        prefs(context).getString(KEY_FLIGHT_NETWORK, null) == CabinNetworks.networkId(context, network)

    fun flightLabel(context: Context): String? = prefs(context).getString(KEY_FLIGHT_LABEL, null)

    /** The flight's name, but only while the phone is on that flight's Wi-Fi. */
    fun currentFlightLabel(context: Context): String? = if (isOnFlightWifi(context)) flightLabel(context) else null

    /** The flight whose Wi-Fi the phone is on, with the airline and the route if they are known. */
    fun currentFlight(context: Context): FlightContext? {
        if (!isOnFlightWifi(context)) return null
        val prefs = prefs(context)
        return FlightContext(
            airline = prefs.getString(KEY_FLIGHT_AIRLINE, null),
            route = prefs.getString(KEY_FLIGHT_ROUTE, null),
        )
    }

    private fun isOnFlightWifi(context: Context): Boolean =
        CabinNetworks.workingWifi(context)?.let { isFlightNetwork(context, it) } == true

    fun wasAutomatic(context: Context): Boolean = prefs(context).getBoolean(KEY_AUTO_SESSION, false)

    // --- Not nagging ---

    fun snoozeFlight(context: Context) {
        prefs(context).edit()
            .putLong(KEY_SNOOZE_UNTIL, System.currentTimeMillis() + FLIGHT_SNOOZE_MS)
            .putString(KEY_SNOOZE_LABEL, flightLabel(context))
            .apply()
    }

    fun snoozeSatellite(context: Context, dismissed: Boolean) {
        val quietFor = if (dismissed) SATELLITE_SNOOZE_MS else SATELLITE_REPEAT_MS
        prefs(context).edit()
            .putLong(KEY_SATELLITE_QUIET_UNTIL, System.currentTimeMillis() + quietFor)
            .apply()
    }

    fun isSnoozed(context: Context, flight: FlightContext): Boolean {
        val p = prefs(context)
        val now = System.currentTimeMillis()
        return if (flight.cabinWifi == CabinWifi.SATELLITE) {
            now < p.getLong(KEY_SATELLITE_QUIET_UNTIL, 0L)
        } else {
            now < p.getLong(KEY_SNOOZE_UNTIL, 0L) &&
                FlightRules.sameFlight(p.getString(KEY_SNOOZE_LABEL, null), flight.flightLabel())
        }
    }
}
