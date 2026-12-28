package dev.skymux.state

import android.os.Handler
import android.os.Looper
import java.io.IOException
import java.net.HttpURLConnection
import java.net.InetSocketAddress
import java.net.Proxy
import java.net.URL
import java.util.concurrent.Executor
import java.util.concurrent.FutureTask
import java.util.concurrent.TimeUnit
import java.util.concurrent.TimeoutException

/** What loading a real page found. */
internal enum class Pages {
    /** Not checked yet on this network. */
    UNKNOWN,
    LOADING,
    NO_INTERNET,

    /** The Wi-Fi loads pages, but not through SkyMux. */
    STUCK,
}

/**
 * Loads a small page through SkyMux now and then. While no Boost server answers, the engine's
 * own status can't tell a working connection from a dead one. Used on the main thread only.
 */
internal class PageCheck(
    private val loads: (throughSkyMux: Boolean) -> Boolean,
    private val background: Executor,
    private val main: Executor,
    /** Try without SkyMux too when no answer has come for this long. Null waits until SkyMux has failed. */
    private val compareAfterMs: Long? = null,
) {
    /** Called when an answer is in, so that nobody has to look again to see it. */
    var onAnswer: () -> Unit = {}

    private var pages = Pages.UNKNOWN
    private var network: Any? = null
    private var nextAt = 0L
    private var failedOnce = false

    /** Goes up when earlier answers stop counting, so a late one is ignored. */
    private var round = 0
    private var checking = false

    /** What is known now. Starts another check when one is due. */
    fun update(now: Long, on: Any?): Pages {
        if (on != network) {
            forget()
            network = on
        }
        if (!checking && now >= nextAt) check(now)
        return pages
    }

    fun forget() {
        round++
        pages = Pages.UNKNOWN
        nextAt = 0L
        failedOnce = false
        checking = false
    }

    private fun check(now: Long) {
        checking = true
        val thisRound = round
        background.execute {
            val without = FutureTask { loads(false) }
            val found = when {
                loadsThroughSkyMux(without) -> Pages.LOADING
                without.run { run(); get() } -> Pages.STUCK
                else -> Pages.NO_INTERNET
            }
            main.execute { if (thisRound == round) finish(now, found) }
        }
    }

    /** Lets [without] begin early if this takes long, so that a dead network is known in half the time. */
    private fun loadsThroughSkyMux(without: FutureTask<Boolean>): Boolean {
        val wait = compareAfterMs ?: return loads(true)
        val through = FutureTask { loads(true) }
        background.execute(through)
        return try {
            through.get(wait, TimeUnit.MILLISECONDS)
        } catch (_: TimeoutException) {
            background.execute(without)
            through.get()
        }
    }

    private fun finish(startedAt: Long, found: Pages) {
        checking = false
        nextAt = startedAt + if (found == Pages.LOADING) RECHECK_MS else RETRY_MS
        // Cabin Wi-Fi drops single requests all the time, so one failure doesn't undo a success.
        if (found != Pages.LOADING && pages == Pages.LOADING && !failedOnce) {
            failedOnce = true
            return
        }
        failedOnce = false
        pages = found
        onAnswer()
    }

    companion object {
        private const val RECHECK_MS = 30_000L
        private const val RETRY_MS = 5_000L
        private const val TIMEOUT_MS = 8_000
        private const val COMPARE_AFTER_MS = 2_000L

        // HTTPS, so a sign-in page can't pass for the real answer. Not the address that phones use to
        // look for sign-in pages, because some cabin Wi-Fi lets that one through before sign-in.
        private const val PAGE_URL = "https://www.google.com/generate_204"
        private val SKYMUX = Proxy(Proxy.Type.HTTP, InetSocketAddress("127.0.0.1", 8080))

        fun create(): PageCheck {
            val handler = Handler(Looper.getMainLooper())
            return PageCheck(::load, Background, { handler.post(it) }, COMPARE_AFTER_MS)
        }

        /** Blocks for up to 16 seconds. */
        fun load(throughSkyMux: Boolean): Boolean {
            val connection = URL(PAGE_URL).openConnection(if (throughSkyMux) SKYMUX else Proxy.NO_PROXY)
            return with(connection as HttpURLConnection) {
                connectTimeout = TIMEOUT_MS
                readTimeout = TIMEOUT_MS
                instanceFollowRedirects = false
                useCaches = false
                try {
                    responseCode == HttpURLConnection.HTTP_NO_CONTENT
                } catch (_: IOException) {
                    false
                } finally {
                    disconnect()
                }
            }
        }
    }
}
