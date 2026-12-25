package dev.skymux.state

import android.os.Bundle
import java.net.URI
import java.net.URISyntaxException
import java.util.Locale
import org.json.JSONException
import org.json.JSONObject

/** Where a server lives, from whatever form its owner typed or pasted. */
internal data class ServerAddress(val host: String, val port: Int?, val path: String) {
    val authority: String get() = if (port == null) host else "$host:$port"
    val relay: String get() = "wss://$authority$path"

    companion object {
        /** Accepts `relay.example.com`, `relay.example.com:8443` and full `https://` or `wss://` addresses. */
        fun parse(raw: String): ServerAddress? {
            val text = raw.trim()
            if (text.isEmpty()) return null
            val uri = try {
                URI(if (text.contains("://")) text else "wss://$text")
            } catch (_: URISyntaxException) {
                return null
            }
            if (uri.scheme?.lowercase(Locale.US) !in setOf("wss", "https")) return null
            if (uri.userInfo != null || uri.query != null || uri.fragment != null) return null
            val host = uri.host?.takeIf { it.isNotEmpty() } ?: return null
            // A shared web link such as https://host/ still means the default relay path.
            val path = uri.path?.takeIf { it.length > 1 } ?: "/mux"
            return ServerAddress(host.lowercase(Locale.US), uri.port.takeIf { it > 0 }, path)
        }
    }
}

/** What someone put in the server code field. */
internal sealed interface ServerCode {
    data class Digits(val value: String) : ServerCode
    data class Token(val value: String) : ServerCode
    data class Bundle(val json: JSONObject) : ServerCode
    data object Empty : ServerCode
    data object WrongLength : ServerCode
    data object BrokenBundle : ServerCode

    companion object {
        private const val DIGITS = 6
        private val DIGITS_ONLY = Regex("""[\d\s-]+""")

        fun parse(raw: String): ServerCode {
            val text = raw.trim()
            return when {
                text.isEmpty() -> Empty
                text.startsWith("{") -> try {
                    Bundle(JSONObject(text))
                } catch (_: JSONException) {
                    BrokenBundle
                }
                DIGITS_ONLY.matches(text) -> {
                    val digits = text.filter(Char::isDigit)
                    if (digits.length == DIGITS) Digits(digits) else WrongLength
                }
                else -> Token(text)
            }
        }
    }
}

internal object PassCode {
    private val FORMAT = Regex("SKYMUX([0-9A-F]{32})")
    private val BETWEEN = Regex("""[\s-]+""")

    /** The code in its stored form, or null when it can't be one. No code has an O, so that is a 0. */
    fun parse(raw: String): String? {
        val code = raw.replace(BETWEEN, "").uppercase(Locale.US).replace('O', '0')
        val digits = FORMAT.matchEntire(code)?.groupValues?.get(1) ?: return null
        return "SKYMUX-" + digits.chunked(4).joinToString("-")
    }
}

/** A `skymux://` link. Any web page can open one, so it only ever fills in a form. */
internal sealed interface SetupLink {
    data class Pass(val code: String) : SetupLink
    data class Server(val address: String, val code: String) : SetupLink

    companion object {
        fun parse(scheme: String?, host: String?, parameter: (String) -> String?): SetupLink? {
            if (!scheme.equals("skymux", ignoreCase = true)) return null
            val code = parameter("code")?.trim().orEmpty()
            return when (host?.lowercase(Locale.US)) {
                "activate" -> Pass(code)
                "pair" -> Server(parameter("relay")?.trim().orEmpty(), code)
                else -> null
            }
        }
    }
}
