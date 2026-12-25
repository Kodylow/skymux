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
 * except that a phone keeps one page ready instead of two, to save memory. Where a page takes long to
 * show anything, it first loads only the words of several others.
 *
 * Site names stay in this object, which lives as long as the browser. Main thread only.
 */
internal class ReadAhead(private val browser: Browser) {
    interface Browser {
        /** Finds likely next pages on the page shown and passes them to [links]. */
        fun findLinks()

        /** Loads only these pages themselves, and calls [wordsCame] for each. */
        fun loadWords(urls: List<String>)

        fun stopWords(urls: List<String>)

        fun load(url: String)

        fun stopLoading()

        fun count(loaded: Int = 0, opened: Int = 0, bytes: Long = 0)
    }

    /** Links to likely next pages, best first, and those of which the words are worth having. */
    class Found(val next: List<String>, val words: List<String>)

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

    /** Pages of which the words were asked for, and those of them that haven't come yet. */
    private val words = HashSet<String>()
    private val awaited = HashSet<String>()
    private val refusals = HashMap<String, Int>()
    private var wordsBytes = 0L
    private var wordsHeardAt = 0L
    private var countsWords = false
    private var helpsWithWords = false
    private var isQuiet = false
    private var busyTicks = 0
    private var lastBytes: Long? = null
    private var now = 0L

    /** The person moved to [url]. A different page still waiting was a wrong guess. */
    fun arrived(url: String) {
        val opened = withoutHash(url)
        if (opened in words) {
            wrong.remove(siteOf(url))
            browser.count(opened = 1)
        } else {
            (ahead?.url?.takeIf { it != opened } ?: words.firstOrNull())?.let { missed ->
                val site = siteOf(missed)
                wrong[site] = (wrong[site] ?: 0) + 1
            }
        }
        stopWords(keep = opened)
        stop()
        page = url
        remember(url)
    }

    /** Whether [url] is the page that is loaded or loading. If so, it counts as opened. */
    fun open(url: String): Boolean {
        val match = ahead?.takeIf { it.url == url } ?: return false
        ahead = null
        stopWords(keep = url)
        words.clear()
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

    /** The words of [url] are there, or the site refused to send them. */
    fun wordsCame(url: String, isRefused: Boolean) {
        if (!awaited.remove(url) || !isRefused) return
        val site = siteOf(url)
        refusals[site] = (refusals[site] ?: 0) + 1
    }

    /** Ends what is still on its way, except [keep]. */
    private fun stopWords(keep: String? = null) {
        val rest = awaited.filter { it != keep }
        awaited.clear()
        countsWords = false
        if (rest.isNotEmpty()) browser.stopWords(rest)
    }

    /** Leaves the current page alone from here on, and drops what was loaded for it. */
    fun stop() {
        stopWords()
        words.clear()
        wordsBytes = 0
        if (ahead != null) browser.stopLoading()
        ahead = null
        guessed = false
        searched = false
        page = null
        lastBytes = null
    }

    /** Null from [found] means that the page is still loading. */
    fun links(found: Found?) {
        val from = page ?: return
        if (found == null) return
        if (wantsWords(from)) {
            val fresh = found.words.map(::withoutHash).distinct()
                .filter { isSafe(it, from) && it !in read && it !in words && it != ahead?.url }
                .take(minOf(WORDS_AT_ONCE, MOST_WORDS - words.size))
            if (fresh.isNotEmpty()) {
                words += fresh
                awaited += fresh
                wordsHeardAt = now
                countsWords = true
                browser.count(loaded = fresh.size)
                // The best guess waits until these are there. It is much larger.
                return browser.loadWords(fresh)
            }
        }
        if (!isQuiet) return
        searched = true
        if (guessed || ahead != null) return
        val url = found.next.firstOrNull { isSafe(it, from) && withoutHash(it) !in read } ?: return
        guessed = true
        ahead = Ahead(url, now)
        if (url !in words) browser.count(loaded = 1)
        browser.load(url)
    }

    private fun wantsWords(from: String) =
        helpsWithWords && words.size < MOST_WORDS && wordsBytes <= WORDS_LIMIT_BYTES && (refusals[siteOf(from)] ?: 0) < REFUSALS_ALLOWED

    /**
     * Called every [TICK_MS] with the bytes SkyMux has received, or null while it can't be used.
     * [helpsWithWords] says whether a page would show its words before the rest of it.
     */
    fun tick(nowMs: Long, received: Long?, helpsWithWords: Boolean = false) {
        now = nowMs
        this.helpsWithWords = helpsWithWords
        val before = lastBytes
        lastBytes = received
        if (received == null) stopWords()
        if (received == null || before == null) return
        val used = (received - before).coerceAtLeast(0)
        val quiet = used < QUIET_BYTES
        isQuiet = quiet
        val loading = ahead
        if (loading?.done == false) return follow(loading, used, quiet)
        if (countsWords) return followWords(used, quiet)
        val from = page ?: return
        if (searched || !from.startsWith("https://") || (guessed && !wantsWords(from))) return
        // Some pages never go quiet, and words are small.
        if (quiet) busyTicks = 0 else if (!wantsWords(from) || ++busyTicks % BUSY_TICKS != 0) return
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

    private fun followWords(used: Long, quiet: Boolean) {
        if (used > 0) browser.count(bytes = used)
        wordsBytes += used
        if (!quiet) wordsHeardAt = now
        if (wordsBytes > WORDS_LIMIT_BYTES) stopWords()
        // The rest may still come, but the page on show is waiting for its best guess.
        countsWords = awaited.isNotEmpty() && now - wordsHeardAt <= SILENCE_LIMIT_MS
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
        private const val WORDS_AT_ONCE = 12

        /** A WebView keeps no more than this. */
        const val MOST_WORDS = 20
        private const val WORDS_LIMIT_BYTES = 3 * 1024 * 1024L
        private const val REFUSALS_ALLOWED = 2
        private const val BUSY_TICKS = 4

        /**
         * A script that returns the links worth loading for [parse], or null while the page loads.
         * [linksJs] is the desktop extension's links.js.
         */
        fun script(linksJs: String) = """(() => {
            if (document.readyState !== "complete") return null;
            try {
                $linksJs
                const { likelyNext, onScreen, isSignedIn, isPrivate } = globalThis.SkyMuxLinks;
                delete globalThis.SkyMuxLinks;
                if (isPrivate(document)) return {};
                return { next: likelyNext(document), words: isSignedIn(document) ? [] : onScreen(document, $WORDS_AT_ONCE) };
            } catch {
                return {};
            }
        })()"""

        /**
         * Makes a tap on a link to one of [urls] on the page [from] go to [OPEN] instead. A link's own
         * navigation makes the WebView throw away what it loaded early, or ask the site again; only the app
         * asking for the address shows it.
         */
        fun tapScript(urls: List<String>, from: String) = """document.URL === ${JSONObject.quote(from)} && addEventListener("click", (event) => {
            const href = event.target.closest?.("a[href]")?.href;
            if (event.defaultPrevented || !${JSONArray(urls)}.includes(href)) return;
            event.preventDefault();
            location.href = "$OPEN:" + encodeURIComponent(href);
        })"""

        /** Reads what [script] returned. The page can change the answer, so [links] checks it. */
        fun parse(json: String?): Found? = try {
            if (json == null || json == "null") null else JSONObject(json).run { Found(list("next"), list("words")) }
        } catch (_: JSONException) {
            Found(emptyList(), emptyList())
        }

        private fun JSONObject.list(name: String) =
            optJSONArray(name)?.let { all -> List(all.length()) { all.optString(it) } }.orEmpty()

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
