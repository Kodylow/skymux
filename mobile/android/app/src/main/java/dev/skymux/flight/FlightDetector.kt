package dev.skymux.flight

import android.net.Network
import android.util.Log
import java.io.ByteArrayOutputStream
import java.io.InputStream
import java.net.HttpURLConnection
import java.net.URL
import java.util.Locale
import java.util.concurrent.Callable
import java.util.concurrent.ExecutorCompletionService
import java.util.concurrent.ExecutorService
import java.util.concurrent.Executors
import java.util.concurrent.Future
import java.util.concurrent.TimeUnit
import org.json.JSONObject

/** Outcome of one check. [conclusive] is false when a slow link hid the answer. */
internal data class FlightCheck(val flight: FlightContext, val conclusive: Boolean)

/**
 * Zero-permission in-flight airline, flight telemetry, and satellite provider detector.
 *
 * Asks the public cabin endpoints (Southwest, Delta, United, American, Intelsat/Gogo) for flight
 * data and looks up who runs the network. An airline is reported only when its portal returns
 * actual flight data, because some of these hosts also answer from the ground.
 */
object FlightDetector {
    private const val TAG = "FlightDetector"
    private const val PORTAL_TIMEOUT_MS = 2_500
    private const val PORTAL_DEADLINE_MS = 4_000L

    // A new HTTPS request takes about four round trips, which is 2.4 s or more over a GEO satellite.
    private const val PROVIDER_TIMEOUT_MS = 4_000
    private const val PROVIDER_DEADLINE_MS = 8_000L
    private const val LINK_CHECK_DEADLINE_MS = 10_000L

    /** Above any normal ground link, below the ~600 ms physical floor of a GEO satellite. */
    private const val SATELLITE_RTT_MS = 450L
    private const val MAX_BODY_BYTES = 65_536
    private const val LINK_CHECK_URL = "https://connectivitycheck.gstatic.com/generate_204"

    internal class Portal(val url: String, val parse: (JSONObject) -> FlightContext?)

    internal val PORTALS = listOf(
        Portal("https://getconnected.southwestwifi.com/current.json", ::parseSouthwest),
        Portal("https://wifi.delta.com/api/flight-data") { parseSimple("Delta", it) },
        Portal("https://www.unitedwifi.com/portal/r/getAllSessionData", ::parseUnited),
        Portal("https://www.aainflight.com/api/v1/connectivity/viasat/flight") { parseSimple("American", it) },
        Portal("https://wifi.inflightinternet.com/abp/v2/statusTray", ::parseIntelsatGogo),
    )

    /** Airline sign-in and portal hosts that must be reached directly, never through the tunnel. */
    val PORTAL_BYPASS_HOSTS: List<String> = listOf(
        "southwestwifi.com",
        "deltawifi.com",
        "wifi.delta.com",
        "unitedwifi.com",
        "wifi.united.com",
        "aainflight.com",
        "alaskawifi.com",
        "flyfi.com",
        "fly-fi.com",
        "gogoinflight.com",
        "inflightinternet.com",
        "wifionboard.com",
        "inflight-wifi.com",
        "lufthansa-flynet.com",
        "viasat.com",
        "panasonic.aero",
        "pacwisp.net",
        "inflight.onair.aero",
    ).flatMap { listOf(it, "*.$it") } + "connectivitycheck.gstatic.com"

    /** Check run while the app is open. */
    fun detect(): FlightContext = check(network = null, nameProvider = true).flight

    /** Check on [network] while the app is closed, where the provider's name has no use. */
    internal fun detectInBackground(network: Network): FlightCheck = check(network, nameProvider = false)

    /**
     * The provider lookup sends the phone's address to ipinfo.io, so it runs only after a portal has
     * reported a flight or when the link is as slow as a satellite. Ordinary connections skip it.
     */
    private fun check(network: Network?, nameProvider: Boolean): FlightCheck {
        val pool = Executors.newFixedThreadPool(PORTALS.size + 1)
        return try {
            val rtt = pool.submit(Callable { measureRoundTripMs(network) })
            val flight = probePortals(pool, network)
            if (flight != null && !nameProvider) return FlightCheck(combine(flight, null), conclusive = true)

            if (flight == null) {
                val rttMs = rtt.getOrNull(LINK_CHECK_DEADLINE_MS)
                // No reply at all means offline or a sign-in page, where a lookup would fail too.
                if (rttMs == null) return FlightCheck(FlightContext(), conclusive = false)
                if (rttMs < SATELLITE_RTT_MS) return FlightCheck(FlightContext(), conclusive = true)
            }
            val provider = pool.submit(Callable { probeEgressProvider(network) }).getOrNull(PROVIDER_DEADLINE_MS)
            FlightCheck(combine(flight, provider), conclusive = flight != null || provider != null)
        } finally {
            pool.shutdownNow()
        }
    }

    internal fun combine(flight: FlightContext?, lookup: Pair<String?, String?>?): FlightContext {
        val base = flight ?: FlightContext()
        val provider = lookup?.first ?: base.provider
        return base.copy(
            provider = provider,
            rawOrg = lookup?.second,
            isGeoSatellite = provider?.endsWith(" GEO") == true,
        )
    }

    private fun <T> Future<T>.getOrNull(timeoutMs: Long): T? = try {
        get(timeoutMs, TimeUnit.MILLISECONDS)
    } catch (_: Exception) {
        null
    }

    /** Returns as soon as one portal reports a flight, and gives up on all of them together. */
    private fun probePortals(pool: ExecutorService, network: Network?): FlightContext? {
        val done = ExecutorCompletionService<FlightContext?>(pool)
        for (portal in PORTALS) {
            done.submit { fetchJson(portal.url, PORTAL_TIMEOUT_MS, network)?.let(portal.parse) }
        }
        val deadline = System.nanoTime() + TimeUnit.MILLISECONDS.toNanos(PORTAL_DEADLINE_MS)
        repeat(PORTALS.size) {
            val finished = done.poll(deadline - System.nanoTime(), TimeUnit.NANOSECONDS) ?: return null
            finished.getOrNull(0)?.let { return it }
        }
        return null
    }

    private fun open(url: String, timeoutMs: Int, network: Network?): HttpURLConnection {
        val target = URL(url)
        val conn = network?.openConnection(target) ?: target.openConnection()
        return (conn as HttpURLConnection).apply {
            connectTimeout = timeoutMs
            readTimeout = timeoutMs
            instanceFollowRedirects = false
            useCaches = false
            setRequestProperty("User-Agent", "SkyMux/0.6")
        }
    }

    private fun fetchJson(url: String, timeoutMs: Int, network: Network?): JSONObject? {
        var conn: HttpURLConnection? = null
        return try {
            conn = open(url, timeoutMs, network)
            conn.setRequestProperty("Accept", "application/json")
            if (conn.responseCode !in 200..299) return null
            conn.inputStream.use(::readBounded)?.let(::JSONObject)
        } catch (_: Exception) {
            null
        } finally {
            conn?.disconnect()
        }
    }

    internal fun readBounded(input: InputStream): String? {
        val out = ByteArrayOutputStream()
        val chunk = ByteArray(8_192)
        while (true) {
            val n = input.read(chunk)
            if (n < 0) return out.toString(Charsets.UTF_8.name())
            out.write(chunk, 0, n)
            if (out.size() > MAX_BODY_BYTES) return null
        }
    }

    /**
     * Times the second request on one kept-alive connection. Satellite gear answers TCP handshakes
     * locally, so only an encrypted reply from the far end shows the real distance.
     */
    private fun measureRoundTripMs(network: Network?): Long? {
        var elapsedMs: Long? = null
        repeat(2) {
            val started = System.nanoTime()
            try {
                val conn = open(LINK_CHECK_URL, PROVIDER_TIMEOUT_MS, network)
                if (conn.responseCode != HttpURLConnection.HTTP_NO_CONTENT) {
                    Log.i(TAG, "The link check on $network answered ${conn.responseCode}")
                    return null
                }
                conn.inputStream.close()
            } catch (e: Exception) {
                Log.i(TAG, "No answer to the link check on $network: $e")
                return null
            }
            elapsedMs = TimeUnit.NANOSECONDS.toMillis(System.nanoTime() - started)
        }
        return elapsedMs
    }

    /** Android's optString turns a JSON null into the text "null", so read values through here. */
    private fun JSONObject.text(vararg keys: String): String? = keys.firstNotNullOfOrNull { key ->
        opt(key)?.takeIf { it != JSONObject.NULL }?.toString()?.trim()?.takeIf { it.isNotEmpty() }
    }

    private fun flight(
        airline: String,
        number: String?,
        origin: String?,
        destination: String?,
        altitude: Any?,
        provider: String? = null,
    ): FlightContext? {
        val route = if (origin != null && destination != null) "$origin→$destination" else null
        val altitudeFt = parseIntFlexible(altitude)
        if (number == null && route == null && (altitudeFt ?: 0) <= 0) return null
        return FlightContext(airline, number, route, altitudeFt, provider)
    }

    internal fun parseSouthwest(j: JSONObject): FlightContext? = flight(
        airline = "Southwest",
        number = j.text("flightNumber", "flight_number", "fltNum")
            ?.let { if (it.startsWith("WN", ignoreCase = true)) it else "WN $it" },
        origin = j.text("orig", "origin"),
        destination = j.text("dest", "destination"),
        altitude = j.opt("altVal") ?: j.opt("altitude"),
    )

    internal fun parseSimple(airline: String, j: JSONObject): FlightContext? =
        flight(airline, j.text("flightNumber"), j.text("origin"), j.text("destination"), j.opt("altitude"))

    internal fun parseUnited(j: JSONObject): FlightContext? {
        val flifo = j.optJSONObject("flifo") ?: j
        return flight(
            airline = "United",
            number = flifo.text("flightNumber"),
            origin = flifo.text("originAirportCode"),
            destination = flifo.text("destinationAirportCode"),
            altitude = flifo.opt("altitudeFt") ?: flifo.opt("altitude"),
        )
    }

    internal fun parseIntelsatGogo(j: JSONObject): FlightContext? {
        val info = (j.optJSONObject("Response") ?: j).optJSONObject("flightInfo") ?: return null
        val airline = when (val code = info.text("airlineCode")?.uppercase(Locale.US)) {
            null -> "In-Flight"
            "AS" -> "Alaska"
            "DL" -> "Delta"
            "AA" -> "American"
            "AC" -> "Air Canada"
            else -> code
        }
        return flight(
            airline = airline,
            number = info.text("flightNumberInfo"),
            origin = info.text("departureAirportCode"),
            destination = info.text("destinationAirportCode"),
            altitude = info.opt("altitude"),
            provider = InFlightProvider.GOGO,
        )
    }

    private fun probeEgressProvider(network: Network?): Pair<String?, String?>? {
        val org = fetchJson("https://ipinfo.io/json", PROVIDER_TIMEOUT_MS, network)?.text("org") ?: return null
        return Pair(classifyProvider(org), org)
    }

    /** [org] looks like "AS7155 Viasat Communications Inc.". */
    internal fun classifyProvider(org: String): String? {
        val lower = org.lowercase(Locale.US)
        val asn = lower.substringBefore(' ')
        return when {
            asn == "as7155" || "viasat" in lower -> "Viasat GEO"
            "anuvu" in lower || "global eagle" in lower -> InFlightProvider.ANUVU
            asn == "as11167" || "gogo business aviation" in lower || "gogo llc" in lower -> InFlightProvider.GOGO
            "intelsat" in lower -> "Intelsat GEO"
            asn == "as64294" || "panasonic avionics" in lower -> InFlightProvider.PANASONIC
            asn == "as14593" || "starlink" in lower || "spacex" in lower -> "Starlink LEO"
            "hughes network" in lower || "hughesnet" in lower -> "HughesNet GEO"
            "inmarsat" in lower -> "Inmarsat GEO"
            else -> null
        }
    }

    internal fun parseIntFlexible(value: Any?): Int? = when (value) {
        is Number -> value.toInt()
        is String -> value.replace(",", "").trim().toDoubleOrNull()?.toInt()
        else -> null
    }
}
