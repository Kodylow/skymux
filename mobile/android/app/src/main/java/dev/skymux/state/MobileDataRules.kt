package dev.skymux.state

import dev.skymux.engine.EngineStatus
import dev.skymux.flight.CabinWifi
import dev.skymux.flight.FlightCheck
import java.util.concurrent.TimeUnit

/** When mobile data may be used beside Wi-Fi, kept free of Android types so it can be tested directly. */
internal object MobileDataRules {
    /** How long the connections over mobile data stay after Wi-Fi is lost, until the others have moved. */
    val AFTER_WIFI_MS: Long = TimeUnit.SECONDS.toMillis(10)

    /** The phone as it is now. */
    data class Phone(
        val turnedOn: Boolean,
        val isUsedUp: Boolean,
        val flightMode: Boolean,
        /** The person asked Android to save mobile data. */
        val dataSaver: Boolean,
        val onWifi: Boolean,
        /** How long ago Wi-Fi was lost while mobile data was in use beside it, or null. */
        val msSinceWifi: Long?,
    )

    fun mayUse(phone: Phone): Boolean = phone.turnedOn && !phone.isUsedUp && !phone.flightMode && !phone.dataSaver &&
        (phone.onWifi || phone.msSinceWifi != null && phone.msSinceWifi < AFTER_WIFI_MS)

    /**
     * Whether a Wi-Fi network was checked and doesn't look like a plane's, where phones must not use
     * mobile data even if flight mode is off. A satellite provider may serve a home, but may as well
     * serve a plane. A plane whose portal SkyMux doesn't know can still pass, so this doesn't replace
     * flight mode. Without a clear answer, the network has to be checked again.
     */
    fun isOnGround(check: FlightCheck): Boolean = check.conclusive && check.flight.cabinWifi == CabinWifi.NONE
}

/** Turns the engine's count, which starts at zero with each engine, into what is new since the last look. */
internal class MobileDataMeter {
    private var seen = 0L
    private var isRunning = false

    fun start() {
        seen = 0
        isRunning = true
    }

    /** Bytes used since the last call. */
    fun read(status: EngineStatus?): Long {
        val used = status?.mobileBytes ?: return 0
        if (!isRunning || used <= seen) return 0
        return (used - seen).also { seen = used }
    }

    /** The last call for this engine. */
    fun finish(status: EngineStatus?): Long = read(status).also { isRunning = false }
}
