package dev.skymux

import org.json.JSONObject
import java.net.HttpURLConnection
import java.net.URL
import java.util.Locale
import java.util.concurrent.Callable
import java.util.concurrent.Executors
import java.util.concurrent.TimeUnit

data class FlightContext(
    val airline: String? = null,
    val flightNumber: String? = null,
    val route: String? = null,
    val altitudeFt: Int? = null,
    val provider: String? = null,
    val rawOrg: String? = null,
    val isGeoSatellite: Boolean = false,
) {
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
            return "Network detected · Ready"
        }
        return parts.joinToString(" · ")
    }

    fun recommendation(): String = when {
        isGeoSatellite -> "GEO satellite detected — 8× Relay Mode recommended"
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

/**
 * Zero-permission in-flight airline, flight telemetry, and satellite provider detector.
 *
 * Probes public onboard cabin JSON endpoints (Southwest, Delta, United, American, Intelsat/Gogo)
 * and the egress ASN in parallel with strict 1.5-2s timeouts.
 */
object FlightDetector {
    private const val ONBOARD_TIMEOUT_MS = 1600
    private const val ASN_TIMEOUT_MS = 2200

    fun detect(): FlightContext {
        val pool = Executors.newFixedThreadPool(6)
        return try {
            val onboardFutures = listOf(
                pool.submit(Callable { probeSouthwest() }),
                pool.submit(Callable { probeDelta() }),
                pool.submit(Callable { probeUnited() }),
                pool.submit(Callable { probeAmerican() }),
                pool.submit(Callable { probeIntelsatGogo() }),
            )
            val asnFuture = pool.submit(Callable { probeEgressProvider() })

            var flight: FlightContext? = null
            for (f in onboardFutures) {
                try {
                    val res = f.get(2200, TimeUnit.MILLISECONDS)
                    if (res != null && flight == null) {
                        flight = res
                    }
                } catch (_: Throwable) {
                }
            }

            val asnInfo = try {
                asnFuture.get(2600, TimeUnit.MILLISECONDS)
            } catch (_: Throwable) {
                null
            }

            val base = flight ?: FlightContext()
            val provider = asnInfo?.first ?: base.provider
            val rawOrg = asnInfo?.second
            val isGeo = isGeoProvider(provider, rawOrg) || (base.airline != null && provider?.contains("Starlink", true) != true)

            base.copy(
                provider = provider,
                rawOrg = rawOrg,
                isGeoSatellite = isGeo,
            )
        } finally {
            pool.shutdownNow()
        }
    }

    private fun fetchJson(urlStr: String, timeoutMs: Int): JSONObject? {
        var conn: HttpURLConnection? = null
        return try {
            conn = (URL(urlStr).openConnection() as HttpURLConnection).apply {
                requestMethod = "GET"
                connectTimeout = timeoutMs
                readTimeout = timeoutMs
                instanceFollowRedirects = false
                setRequestProperty("Accept", "application/json")
                setRequestProperty("User-Agent", "SkyMux/0.6")
            }
            if (conn.responseCode !in 200..299) return null
            val body = conn.inputStream.bufferedReader(Charsets.UTF_8).use { it.readText() }
            if (body.length > 65_536) return null
            JSONObject(body)
        } catch (_: Throwable) {
            null
        } finally {
            try {
                conn?.disconnect()
            } catch (_: Throwable) {
            }
        }
    }

    private fun probeSouthwest(): FlightContext? {
        val j = fetchJson("https://getconnected.southwestwifi.com/current.json", ONBOARD_TIMEOUT_MS)
            ?: return null
        val alt = parseIntFlexible(j.opt("altVal") ?: j.opt("altitude"))
        val orig = j.optString("orig", "").ifBlank { j.optString("origin", "") }.trim()
        val dest = j.optString("dest", "").ifBlank { j.optString("destination", "") }.trim()
        val route = if (orig.isNotEmpty() && dest.isNotEmpty()) "$orig→$dest" else null
        val flightNum = j.optString("flightNumber", "")
            .ifBlank { j.optString("flight_number", "") }
            .ifBlank { j.optString("fltNum", "") }
            .trim()
            .takeIf { it.isNotEmpty() }
            ?.let { if (it.startsWith("WN", ignoreCase = true)) it else "WN $it" }
        return FlightContext(
            airline = "Southwest",
            flightNumber = flightNum,
            route = route,
            altitudeFt = alt,
        )
    }

    private fun probeDelta(): FlightContext? {
        val j = fetchJson("https://wifi.delta.com/api/flight-data", ONBOARD_TIMEOUT_MS) ?: return null
        val flightNum = j.optString("flightNumber", "").trim().takeIf { it.isNotEmpty() }
        val orig = j.optString("origin", "").trim()
        val dest = j.optString("destination", "").trim()
        val route = if (orig.isNotEmpty() && dest.isNotEmpty()) "$orig→$dest" else null
        val alt = parseIntFlexible(j.opt("altitude"))
        return FlightContext(
            airline = "Delta",
            flightNumber = flightNum,
            route = route,
            altitudeFt = alt,
        )
    }

    private fun probeUnited(): FlightContext? {
        val j = fetchJson("https://www.unitedwifi.com/portal/r/getAllSessionData", ONBOARD_TIMEOUT_MS)
            ?: return null
        val flifo = j.optJSONObject("flifo") ?: j
        val flightNum = flifo.optString("flightNumber", "").trim().takeIf { it.isNotEmpty() }
        val orig = flifo.optString("originAirportCode", "").trim()
        val dest = flifo.optString("destinationAirportCode", "").trim()
        val route = if (orig.isNotEmpty() && dest.isNotEmpty()) "$orig→$dest" else null
        val alt = parseIntFlexible(flifo.opt("altitudeFt") ?: flifo.opt("altitude"))
        return FlightContext(
            airline = "United",
            flightNumber = flightNum,
            route = route,
            altitudeFt = alt,
        )
    }

    private fun probeAmerican(): FlightContext? {
        val j = fetchJson("https://www.aainflight.com/api/v1/connectivity/viasat/flight", ONBOARD_TIMEOUT_MS)
            ?: return null
        val flightNum = j.optString("flightNumber", "").trim().takeIf { it.isNotEmpty() }
        val orig = j.optString("origin", "").trim()
        val dest = j.optString("destination", "").trim()
        val route = if (orig.isNotEmpty() && dest.isNotEmpty()) "$orig→$dest" else null
        val alt = parseIntFlexible(j.opt("altitude"))
        return FlightContext(
            airline = "American",
            flightNumber = flightNum,
            route = route,
            altitudeFt = alt,
        )
    }

    private fun probeIntelsatGogo(): FlightContext? {
        val j = fetchJson("https://wifi.inflightinternet.com/abp/v2/statusTray", ONBOARD_TIMEOUT_MS)
            ?: return null
        val resp = j.optJSONObject("Response") ?: j
        val info = resp.optJSONObject("flightInfo") ?: return null
        val airlineCode = info.optString("airlineCode", "").trim()
        val flightNum = info.optString("flightNumberInfo", "").trim().takeIf { it.isNotEmpty() }
        val orig = info.optString("departureAirportCode", "").trim()
        val dest = info.optString("destinationAirportCode", "").trim()
        val route = if (orig.isNotEmpty() && dest.isNotEmpty()) "$orig→$dest" else null
        val alt = parseIntFlexible(info.opt("altitude"))
        val airlineName = when (airlineCode.uppercase(Locale.US)) {
            "AS" -> "Alaska"
            "DL" -> "Delta"
            "AA" -> "American"
            "AC" -> "Air Canada"
            else -> if (airlineCode.isNotEmpty()) airlineCode else "In-Flight"
        }
        return FlightContext(
            airline = airlineName,
            flightNumber = flightNum,
            route = route,
            altitudeFt = alt,
            provider = "Intelsat / Gogo GEO",
        )
    }

    private fun probeEgressProvider(): Pair<String?, String?>? {
        val j = fetchJson("https://ipinfo.io/json", ASN_TIMEOUT_MS) ?: return null
        val org = j.optString("org", "").trim().takeIf { it.isNotEmpty() } ?: return null
        val mapped = classifyProvider(org)
        return Pair(mapped, org)
    }

    internal fun classifyProvider(org: String): String? {
        val lower = org.lowercase(Locale.US)
        return when {
            lower.contains("as7155") || lower.contains("viasat") -> "Viasat GEO"
            lower.contains("as26415") || lower.contains("as395954") || lower.contains("anuvu") || lower.contains("global eagle") -> "Anuvu / Global Eagle GEO"
            lower.contains("as36195") || lower.contains("gogo") || lower.contains("intelsat") -> "Intelsat / Gogo GEO"
            lower.contains("as36924") || lower.contains("panasonic") -> "Panasonic Avionics GEO"
            lower.contains("as14593") || lower.contains("starlink") || lower.contains("spacex") -> "Starlink LEO"
            lower.contains("hughes") -> "HughesNet GEO"
            lower.contains("inmarsat") -> "Inmarsat GEO"
            else -> null
        }
    }

    private fun isGeoProvider(provider: String?, rawOrg: String?): Boolean {
        val text = "${provider.orEmpty()} ${rawOrg.orEmpty()}".lowercase(Locale.US)
        return text.contains("geo") ||
            text.contains("viasat") ||
            text.contains("anuvu") ||
            text.contains("global eagle") ||
            text.contains("intelsat") ||
            text.contains("gogo") ||
            text.contains("panasonic") ||
            text.contains("inmarsat") ||
            text.contains("hughes")
    }

    private fun parseIntFlexible(value: Any?): Int? {
        if (value == null || value == JSONObject.NULL) return null
        return when (value) {
            is Number -> value.toInt()
            is String -> value.replace(",", "").trim().toDoubleOrNull()?.toInt()
            else -> null
        }
    }
}
