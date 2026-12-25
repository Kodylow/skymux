package dev.skymux.state

import android.content.Context
import java.net.URI
import java.net.URISyntaxException
import java.time.LocalDate
import org.json.JSONArray
import org.json.JSONException
import org.json.JSONObject

/**
 * Decides when the browser loads the next page early: SkyMux is on, the connection is quiet, and
 * guesses on this site have been paying off. The rules match the desktop extension's background.js,
 * except that a phone keeps one page ready instead of two, to save memory.
 *
 * Site names stay in this object, which lives as long as the browser. Main thread only.
 */
internal class ReadAhead(private val browser: Browser) {
    interface Browser {
        /** Finds likely next pages on the page shown and passes them to [links]. */
        fun findLinks()

        fun load(url: String)

        fun stopLoading()

        fun count(loaded: Int = 0, opened: Int = 0, bytes: Long = 0)
    }

    private class Ahead(val url: String, val since: Long) {
        var bytes = 0L
        var heardAt = since
        var quietTicks = 0
        var done = false
    }

    private val read = LinkedHashSet<String>()
    private val wrong = HashMap<String, Int>()
    private val swaps = HashSet<String>()

    /** The page on show, or null when there is nothing to guess from. */
    private var page: String? = null
    private var ahead: Ahead? = null

    /** Whether a page is loading early or waits to be opened. */
    val hasPage get() = ahead != null
    private var guessed = false
    private var searched = false
    private var lastBytes: Long? = null
    private var now = 0L

    /** The person moved to [url]. A different page still waiting was a wrong guess. */
    fun arrived(url: String) {
        ahead?.takeIf { it.url != withoutHash(url) }?.let { missed ->
            val site = siteOf(missed.url)
            wrong[site] = (wrong[site] ?: 0) + 1
        }
        stop()
        page = url
        remember(url)
    }

    /** Whether [url] is the page that is loaded or loading. If so, it counts as opened. */
    fun open(url: String): Boolean {
        val match = ahead?.takeIf { it.url == url } ?: return false
        ahead = null
        wrong.remove(siteOf(match.url))
        browser.count(opened = 1)
        return true
    }

    /**
     * The address changed without a new page. When the site swaps whole pages that way, one loaded
     * early would never be used there.
     */
    fun addressChanged(url: String) {
        val from = page ?: return
        if (pathOf(url) == pathOf(from)) return
        swaps += siteOf(from)
        stop()
    }

    fun scrolled() {
        searched = false
    }

    /** The browser gave up on the page, for example because it wanted to play sound. */
    fun failed(url: String) {
        if (ahead?.url == url) ahead = null
    }

    /** Leaves the current page alone from here on, and drops what was loaded for it. */
    fun stop() {
        if (ahead != null) browser.stopLoading()
        ahead = null
        guessed = false
        searched = false
        page = null
        lastBytes = null
    }

    /** Null from [found] means that the page is still loading. */
    fun links(found: List<String>?) {
        val from = page ?: return
        if (found == null) return
        searched = true
        if (guessed || ahead != null) return
        val url = found.firstOrNull { isSafe(it, from) && withoutHash(it) !in read } ?: return
        guessed = true
        ahead = Ahead(url, now)
        browser.count(loaded = 1)
        browser.load(url)
    }

    /** Called every [TICK_MS] with the bytes SkyMux has received, or null while it can't be used. */
    fun tick(nowMs: Long, received: Long?) {
        now = nowMs
        val before = lastBytes
        lastBytes = received
        if (received == null || before == null) return
        val used = (received - before).coerceAtLeast(0)
        val quiet = used < QUIET_BYTES
        val loading = ahead
        if (loading != null) {
            if (!loading.done) follow(loading, used, quiet)
            return
        }
        val from = page ?: return
        if (guessed || searched || !quiet || !from.startsWith("https://")) return
        val site = siteOf(from)
        if (site in swaps || (wrong[site] ?: 0) >= WRONG_GUESSES_ALLOWED) return
        browser.findLinks()
    }

    // Bytes that arrive while a page loads early are counted as its cost. Anything else that arrives
    // then makes the total too high, never too low.
    private fun follow(loading: Ahead, used: Long, quiet: Boolean) {
        loading.bytes += used
        if (used > 0) browser.count(bytes = used)
        if (!quiet) {
            loading.heardAt = now
            loading.quietTicks = 0
        } else if (loading.bytes >= QUIET_BYTES && ++loading.quietTicks >= QUIET_TICKS_WHEN_DONE) {
            loading.done = true
            return
        }
        val tooMuch = loading.bytes > PAGE_LIMIT_BYTES || now - loading.since > LOAD_LIMIT_MS
        if (tooMuch || now - loading.heardAt > SILENCE_LIMIT_MS) {
            ahead = null
            browser.stopLoading()
        }
    }

    private fun remember(url: String) {
        read.remove(withoutHash(url))
        read += withoutHash(url)
        if (read.size > REMEMBERED_PAGES) read.remove(read.first())
    }

    companion object {
        /** Longer than a satellite round trip, or a reply on its way looks like silence. */
        const val TICK_MS = 1_500L
        const val QUIET_BYTES = 8 * 1024L
        const val OPEN = "skymux-open"
        private const val QUIET_TICKS_WHEN_DONE = 3
        private const val PAGE_LIMIT_BYTES = 8 * 1024 * 1024L
        private const val LOAD_LIMIT_MS = 90_000L
        private const val SILENCE_LIMIT_MS = 10_000L
        private const val WRONG_GUESSES_ALLOWED = 4
        private const val REMEMBERED_PAGES = 300

        /**
         * A script that returns the links worth loading, best first, or null while the page loads.
         * [linksJs] is the desktop extension's links.js.
         */
        fun script(linksJs: String) = """(() => {
            if (document.readyState !== "complete") return null;
            try {
                $linksJs
                const { likelyNext, isPrivate } = globalThis.SkyMuxLinks;
                delete globalThis.SkyMuxLinks;
                return isPrivate(document) ? [] : likelyNext(document);
            } catch {
                return [];
            }
        })()"""

        /**
         * Makes a tap on the link to [url] go to [OPEN] instead. A link's own navigation makes the
         * WebView throw away the page loaded early; only the app asking for the address shows it.
         */
        fun tapScript(url: String) = """addEventListener("click", (event) => {
            if (event.defaultPrevented || event.target.closest?.("a[href]")?.href !== ${JSONObject.quote(url)}) return;
            event.preventDefault();
            location.href = "$OPEN:";
        })"""

        /** Reads what [script] returned. The page can change the answer, so [links] checks it. */
        fun parse(json: String?): List<String>? = try {
            if (json == null || json == "null") null else JSONArray(json).let { a -> List(a.length()) { a.optString(it) } }
        } catch (_: JSONException) {
            emptyList()
        }

        /** Only https pages on the same site as the page on show. */
        fun isSafe(url: String, from: String): Boolean {
            val (a, b) = (parseUri(url) ?: return false) to (parseUri(from) ?: return false)
            return a.scheme == "https" && b.scheme == "https" && a.userInfo == null &&
                a.host != null && a.host == b.host && a.port == b.port
        }

        private fun parseUri(url: String): URI? = try {
            URI(url)
        } catch (_: URISyntaxException) {
            null
        }

        fun withoutHash(url: String) = url.substringBefore('#')

        private fun pathOf(url: String) = withoutHash(url).substringBefore('?')

        private fun siteOf(url: String) = url.substringAfter("://").substringBefore('/')
    }
}

/** What stays on the phone after the browser closes: two switches and today's totals. No addresses. */
internal class ReadAheadPrefs(context: Context) {
    private val prefs = context.applicationContext.getSharedPreferences("skymux_read_ahead", Context.MODE_PRIVATE)

    class Totals(val loaded: Int, val opened: Int, val bytes: Long)

    var isOn: Boolean
        get() = prefs.getBoolean("on", true)
        set(value) = prefs.edit().putBoolean("on", value).apply()

    var wordsFirst: Boolean
        get() = prefs.getBoolean("words_first", true)
        set(value) = prefs.edit().putBoolean("words_first", value).apply()

    val today: Totals
        get() = if (prefs.getLong("day", 0) == LocalDate.now().toEpochDay()) {
            Totals(prefs.getInt("loaded", 0), prefs.getInt("opened", 0), prefs.getLong("bytes", 0))
        } else {
            Totals(0, 0, 0)
        }

    fun count(loaded: Int, opened: Int, bytes: Long) {
        val before = today
        prefs.edit()
            .putLong("day", LocalDate.now().toEpochDay())
            .putInt("loaded", before.loaded + loaded)
            .putInt("opened", before.opened + opened)
            .putLong("bytes", before.bytes + bytes)
            .apply()
    }
}
