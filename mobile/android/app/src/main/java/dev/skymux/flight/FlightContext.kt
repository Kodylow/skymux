package dev.skymux.flight

import java.util.Locale
import org.json.JSONObject

/** What kind of Wi-Fi the phone is on, as far as the evidence goes. */
enum class CabinWifi {
    /** An airline portal reported a flight, or the network belongs to an in-flight provider. */
    FLIGHT,

    /** A satellite provider that also serves homes and ships, so not proof of a flight. */
    SATELLITE,

    NONE,
}

data class FlightContext(
    val airline: String? = null,
    val flightNumber: String? = null,
    val route: String? = null,
    val altitudeFt: Int? = null,
    val provider: String? = null,
    val rawOrg: String? = null,
    val isGeoSatellite: Boolean = false,
) {
    val cabinWifi: CabinWifi
        get() = when {
            !airline.isNullOrBlank() || provider in InFlightProvider.ALL -> CabinWifi.FLIGHT
            isGeoSatellite -> CabinWifi.SATELLITE
            else -> CabinWifi.NONE
        }

    /** Short name for notifications, such as "Southwest WN 1234", or null when unknown. */
    fun flightLabel(): String? {
        val name = airline?.takeIf { it.isNotBlank() } ?: return null
        return listOfNotNull(name, flightNumber?.takeIf { it.isNotBlank() }).joinToString(" ")
    }

    fun summaryBadge(): String {
        val parts = mutableListOf<String>()
        if (!airline.isNullOrBlank()) {
            val fl = flightNumber?.takeIf { it.isNotBlank() }?.let { " $it" }.orEmpty()
            parts.add("✈ $airline$fl")
        }
        if (!route.isNullOrBlank()) {
            parts.add(route)
        }
        if (altitudeFt != null && altitudeFt > 0) {
            parts.add(String.format(Locale.US, "%,d ft", altitudeFt))
        }
        if (!provider.isNullOrBlank()) {
            parts.add(provider)
        } else if (!rawOrg.isNullOrBlank()) {
            parts.add(rawOrg)
        }
        if (parts.isEmpty()) {
            return "No flight detected"
        }
        return parts.joinToString(" · ")
    }

    fun recommendation(): String = when {
        isGeoSatellite -> "Slow satellite Wi-Fi detected — Relay Mode recommended"
        provider?.contains("Starlink", ignoreCase = true) == true -> "Starlink LEO detected — low latency link"
        !airline.isNullOrBlank() -> "In-flight Wi-Fi detected — run A/B Test to compare Direct vs Relay"
        else -> ""
    }

    fun toJson(): JSONObject = JSONObject().apply {
        put("airline", airline ?: JSONObject.NULL)
        put("flight_number", flightNumber ?: JSONObject.NULL)
        put("route", route ?: JSONObject.NULL)
        put("altitude_ft", altitudeFt ?: JSONObject.NULL)
        put("provider", provider ?: JSONObject.NULL)
        put("raw_org", rawOrg ?: JSONObject.NULL)
        put("is_geo_satellite", isGeoSatellite)
    }

    /**
     * The subset that is safe in a report described as anonymous. A flight number or route next
     * to the report's timestamp narrows the sender to one cabin, so neither is included.
     */
    fun toAnonymousJson(): JSONObject = JSONObject().apply {
        put("airline", airline ?: JSONObject.NULL)
        put("provider", provider ?: JSONObject.NULL)
        put("is_geo_satellite", isGeoSatellite)
    }
}

/** In-flight Wi-Fi companies, by the names that SkyMux shows. */
internal object InFlightProvider {
    const val GOGO = "Gogo"
    const val PANASONIC = "Panasonic Avionics GEO"
    const val ANUVU = "Anuvu / Global Eagle GEO"
    val ALL = setOf(GOGO, PANASONIC, ANUVU)
}
