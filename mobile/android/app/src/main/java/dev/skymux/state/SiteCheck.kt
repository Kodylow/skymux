package dev.skymux.state

import java.io.IOException
import java.net.InetSocketAddress
import java.net.Proxy
import java.net.URL
import javax.net.ssl.HttpsURLConnection
import javax.net.ssl.SSLContext

/**
 * Finds out how much sooner a well-known site answers with SkyMux than without, on the network the
 * phone is on. Each load starts from nothing, like a first visit: name lookup, connection,
 * encryption, answer. Some cabin Wi-Fi speeds up one of these steps by itself, so leaving any out
 * would make the comparison unfair to one side.
 */
internal class SiteCheck(private val load: (site: String, throughSkyMux: Boolean) -> Long?) {
    private var round = 0

    /**
     * Milliseconds, below 0 when SkyMux was slower. A load that failed counts as no gain, because
     * SkyMux may be the reason. Blocks for seconds, and at worst half a minute.
     */
    fun soonerMs(): Int {
        val site = SITES[round % SITES.size]
        // Whoever goes first might find things in a different state, so they take turns.
        val skyMuxFirst = round % 2 == 0
        round++
        // The radio and the satellite link need a moment to wake up, which neither side should pay for.
        load(site, true)
        val first = load(site, skyMuxFirst) ?: return 0
        val second = load(site, !skyMuxFirst) ?: return 0
        return (if (skyMuxFirst) second - first else first - second).toInt()
    }

    companion object {
        private const val TIMEOUT_MS = 10_000
        private val SKYMUX = Proxy(Proxy.Type.HTTP, InetSocketAddress("127.0.0.1", 8080))

        /** Among those that the check for slow internet uses. An odd number, so each gets both orders. */
        private val SITES = listOf(
            "www.wikipedia.org",
            "www.apple.com",
            "www.microsoft.com",
            "github.com",
            "www.cloudflare.com",
            "www.bbc.co.uk",
            "www.nytimes.com",
        )

        fun create() = SiteCheck(::answerTime)

        /** Asks for the headers of the front page. Null when no answer came. */
        private fun answerTime(site: String, throughSkyMux: Boolean): Long? {
            val started = System.nanoTime()
            val connection = URL("https://$site/").openConnection(if (throughSkyMux) SKYMUX else Proxy.NO_PROXY)
            return with(connection as HttpsURLConnection) {
                // Its own memory of encryption keys, or the second load would start ahead.
                sslSocketFactory = SSLContext.getInstance("TLS").apply { init(null, null, null) }.socketFactory
                requestMethod = "HEAD"
                connectTimeout = TIMEOUT_MS
                readTimeout = TIMEOUT_MS
                instanceFollowRedirects = false
                useCaches = false
                setRequestProperty("Connection", "close")
                // By default Android sends the phone's model and version here.
                setRequestProperty("User-Agent", "SkyMux")
                try {
                    // Any answer will do. Only its time matters.
                    if (responseCode == NO_ANSWER) null else (System.nanoTime() - started) / 1_000_000
                } catch (_: IOException) {
                    null
                } finally {
                    disconnect()
                }
            }
        }

        private const val NO_ANSWER = -1
    }
}
