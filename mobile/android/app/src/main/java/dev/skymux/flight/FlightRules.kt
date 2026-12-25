package dev.skymux.flight

import java.util.concurrent.TimeUnit

/** What to do when the phone joins cabin Wi-Fi. */
enum class FlightMode {
    /** Never look for cabin Wi-Fi in the background. */
    OFF,

    /** Show a notification that connects with one tap. */
    ASK,

    /** Connect without asking. Only ever set by the user. */
    AUTO,
}

/** The decisions, kept free of Android types so they can be tested directly. */
internal object FlightRules {
    enum class Action { NOTHING, OFFER, CONNECT }

    enum class Wifi { NONE, CABIN, OTHER }

    private val LEFT_CABIN_MS = TimeUnit.MINUTES.toMillis(2)
    private val NO_NETWORK_MS = TimeUnit.MINUTES.toMillis(30)

    private val SOON_MS = TimeUnit.SECONDS.toMillis(10)
    private val SELDOM_MS = TimeUnit.MINUTES.toMillis(2)

    fun onWifi(mode: FlightMode, wifi: CabinWifi, isOn: Boolean, snoozed: Boolean): Action = when {
        wifi == CabinWifi.NONE || isOn || snoozed || mode == FlightMode.OFF -> Action.NOTHING
        mode == FlightMode.AUTO && wifi == CabinWifi.FLIGHT -> Action.CONNECT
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

    /** How long until the next look whether the sign-in is done, less often the longer it takes. */
    fun untilNextSignInLook(msWaited: Long): Long = (msWaited / 4).coerceIn(SOON_MS, SELDOM_MS)

    /** An unknown flight counts as the same one, so a gap in the data never causes a repeat offer. */
    fun sameFlight(a: String?, b: String?): Boolean = a == null || b == null || a == b
}
