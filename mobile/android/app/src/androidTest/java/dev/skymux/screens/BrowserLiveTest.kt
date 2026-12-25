package dev.skymux.screens

import android.content.Context
import android.content.Intent
import android.graphics.Bitmap
import android.net.ConnectivityManager
import android.net.NetworkCapabilities
import android.os.SystemClock
import android.util.Log
import android.view.KeyEvent
import android.view.inputmethod.EditorInfo
import android.webkit.CookieManager
import android.webkit.WebView
import android.widget.EditText
import android.widget.FrameLayout
import androidx.test.ext.junit.runners.AndroidJUnit4
import androidx.test.platform.app.InstrumentationRegistry
import androidx.webkit.WebViewCompat
import androidx.webkit.WebViewFeature
import dev.skymux.R
import dev.skymux.engine.EngineStatus
import dev.skymux.engine.SkyMuxBridge
import dev.skymux.engine.VpnState
import dev.skymux.state.ReadAhead
import dev.skymux.state.ReadAheadPrefs
import java.io.File
import java.io.IOException
import java.net.InetAddress
import java.net.ServerSocket
import java.net.Socket
import java.util.concurrent.CompletableFuture
import java.util.concurrent.LinkedBlockingQueue
import java.util.concurrent.TimeUnit
import kotlin.concurrent.thread
import org.json.JSONObject
import org.junit.After
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Assert.fail
import org.junit.Before
import org.junit.Test
import org.junit.runner.RunWith

/** Reads public sites through the real engine in Direct Mode. */
@RunWith(AndroidJUnit4::class)
class BrowserLiveTest {
    private val instrumentation = InstrumentationRegistry.getInstrumentation()
    private val app: Context = instrumentation.targetContext
    private lateinit var activity: BrowserActivity
    private lateinit var link: SlowLink

    @Before
    fun startEngine() {
        waitForNetwork()
        forgetTotals()
        val config = JSONObject()
            .put("mode", "direct")
            .put("socks_listen", "127.0.0.1:1080")
            .put("http_listen", "127.0.0.1:$ENGINE_PORT")
        assertEquals(0, SkyMuxBridge.start(config.toString()))
        link = SlowLink(8080, ENGINE_PORT)
        // The browser only looks at the state, so the test needs no VPN permission.
        VpnState.current = VpnState.State.CONNECTED
    }

    private fun forgetTotals() {
        app.getSharedPreferences("skymux_read_ahead", Context.MODE_PRIVATE).edit().clear().commit()
    }

    /** An emulator says that it has started some seconds before it is online. */
    private fun waitForNetwork() {
        val networks = app.getSystemService(ConnectivityManager::class.java)
        repeat(60 * 5) {
            val network = networks.getNetworkCapabilities(networks.activeNetwork)
            if (network?.hasCapability(NetworkCapabilities.NET_CAPABILITY_VALIDATED) == true) return
            SystemClock.sleep(200)
        }
        fail("Waited 60 s for the phone to be online")
    }

    @After
    fun stopEngine() {
        if (::activity.isInitialized) close(activity)
        stopSkyMux()
    }

    private fun close(browser: BrowserActivity) {
        instrumentation.runOnMainSync { browser.finish() }
        waitFor("the browser to close", 30) { browser.isDestroyed }
    }

    private fun stopSkyMux() {
        VpnState.current = VpnState.State.DISCONNECTED
        SkyMuxBridge.stop()
        link.close()
        BrowserActivity.slowMs = 200.0
    }

    @Test
    fun opensThePageItLoadedEarly() {
        readAheadOnce()
        // Again in a new browser with words first as well. Android often destroys the browser that was
        // closed only after the new one has loaded a page early, and the delay can change by then too.
        val earlier = activity
        // SkyMux starts anew, and in between the page gets something without it.
        SkyMuxBridge.stop()
        link.close()
        fetchFromPage()
        startEngine()
        SystemClock.sleep(3 * ReadAhead.TICK_MS) // The browser looks at SkyMux now and then.
        val before = received()
        fetchFromPage()
        waitFor("the page to go through SkyMux again", 10) { received() > before }
        BrowserActivity.slowMs = 0.0
        readAheadOnce {
            close(earlier)
            BrowserActivity.slowMs = 1e9
        }
        staysClosed()
    }

    /** A page that goes on storing things can't bring them back once its browser is closed. */
    private fun staysClosed() {
        js("setInterval(() => { document.cookie = 'kept=1'; }, 1)")
        waitFor("the cookie", 10) { cookies().contains("kept") }
        val earlier = activity
        instrumentation.runOnMainSync { earlier.finish() }
        startBrowser()
        waitFor("the earlier browser to close", 30) { earlier.isDestroyed }
        SystemClock.sleep(500)
        assertFalse("the closed page's cookie is back", cookies().contains("kept"))
    }

    private fun cookies() = CookieManager.getInstance().getCookie("https://$SITE").orEmpty()

    private fun fetchFromPage() {
        js("window.gotIt = false; void fetch('/?' + Math.random(), { cache: 'no-store' }).then(() => { window.gotIt = true; })")
        waitFor("a reply", 30) { js("window.gotIt") == "true" }
    }

    private fun received() = EngineStatus.parse(SkyMuxBridge.statusJson())?.receivedBytes ?: 0

    private fun readAheadOnce(whileItWaits: () -> Unit = {}) {
        Log.i(TAG, "WebView ${WebViewCompat.getCurrentWebViewPackage(app)?.versionName}")
        assertTrue("this WebView can't read ahead", WebViewFeature.isFeatureSupported(WebViewFeature.PRERENDER_WITH_URL))
        startBrowser()
        val prefs = ReadAheadPrefs(app)
        SystemClock.sleep(ReadAhead.TICK_MS)
        forgetTotals() // An earlier browser counts until this one covers it.

        open(SITE)
        waitFor("the page to load", 60) { js("document.readyState") == "\"complete\"" && js("location.host") == "\"$SITE\"" }
        saveScreenshot("page")
        waitFor("a page to load early", 60) { prefs.today.loaded >= 1 }
        waitFor("its data", 60) { prefs.today.bytes > 0 }
        whileItWaits()
        SystemClock.sleep(8_000)
        assertTrue("the engine carried the pages", EngineStatus.parse(SkyMuxBridge.statusJson())!!.receivedBytes > 20_000)

        val script = ReadAhead.script(app.assets.open("links.js").bufferedReader().use { it.readText() })
        val next = ReadAhead.parse(js(script))!!.next.first()
        val before = SystemClock.elapsedRealtime()
        js("[...document.links].find((link) => link.href.split('#')[0] === ${JSONObject.quote(next)}).click()")
        waitFor("the next page", 30) { js("location.href") == js("${JSONObject.quote(next)}") }
        Log.i(TAG, "Opened after ${SystemClock.elapsedRealtime() - before} ms, ${prefs.today.bytes} bytes loaded early")
        val navigation = "performance.getEntriesByType('navigation')[0]"
        Log.i(TAG, "Loaded ${js("Math.round($navigation.activationStart - $navigation.loadEventEnd)")} ms before it was opened")
        assertTrue("the page shown was the one loaded early", js("$navigation.activationStart > 0") == "true")
        assertEquals(1, prefs.today.opened)
        SystemClock.sleep(1_000)
        saveScreenshot("next-page")

        instrumentation.sendKeyDownUpSync(KeyEvent.KEYCODE_BACK)
        waitFor("the first page again", 30) { js("location.pathname") == "\"/\"" }
    }

    /** Over a link with a satellite's delay, on public pages whose styles are files of their own. */
    @Test
    fun showsTheWordsBeforeTheRestOfThePage() {
        assertTrue("this WebView can't show words first", WebViewFeature.isFeatureSupported(WebViewFeature.JS_INJECTION_IN_FRAME_AND_WORLD))
        val prefs = ReadAheadPrefs(app)
        prefs.isOn = false
        BrowserActivity.slowMs = 0.0
        link.delayMs = 300
        startBrowser()
        instrumentation.runOnMainSync {
            // The script leaves nothing behind, so note when its box is there. Sites add boxes to the root too,
            // but not with its place above everything.
            val script = "new MutationObserver((all) => all.forEach(({ target, addedNodes }) => addedNodes.forEach((node) => " +
                "{ if (target === document.documentElement && node.style?.zIndex === '2147483647') window.sawWords = true; })))" +
                ".observe(document, { childList: true, subtree: true })"
            WebViewCompat.addDocumentStartJavaScript(web(), script, setOf("*"))
        }
        val shown = mutableSetOf<String>()
        for (page in PAGES) {
            // The first round also warms up name lookups and connections.
            for ((round, on) in listOf(false, true, false).withIndex()) {
                // The same address again would count as loading the page anew.
                instrumentation.runOnMainSync { web().loadUrl("about:blank") }
                waitFor("an empty page", 30) { js("location.href") == "\"about:blank\"" }
                prefs.wordsFirst = on
                SystemClock.sleep(2 * ReadAhead.TICK_MS) // The browser looks at its settings now and then.
                instrumentation.runOnMainSync { web().clearCache(true) }
                open(page)
                waitFor(page, 90) { js("location.href.startsWith('https://$page') && document.readyState") == "\"complete\"" }
                SystemClock.sleep(500)
                val text = js("Math.round(performance.getEntriesByName('first-contentful-paint')[0]?.startTime)")
                val saw = js("window.sawWords === true") == "true"
                Log.i(
                    TAG,
                    "$page round $round, words first ${if (on) "on" else "off"}: first text after $text ms, " +
                        "saw words: $saw, service worker: ${js("navigator.serviceWorker.controller !== null")}",
                )
                assertTrue("words only when they are on", on || !saw)
                assertEquals("nothing is left behind", "false", js("[...document.documentElement.children].some((part) => part.style.zIndex === '2147483647')"))
                if (saw) shown += page
            }
            saveScreenshot("words-${page.substringBefore('/')}")
        }
        assertTrue("words first showed only on $shown", shown.size >= 2)
    }

    /** Over the same slow link, for a link that isn't the best guess, so that only its words are loaded. */
    @Test
    fun showsANextPageFromWordsItLoadedEarly() {
        val prefs = ReadAheadPrefs(app)
        BrowserActivity.slowMs = 0.0
        link.delayMs = 300
        val script = ReadAhead.script(app.assets.open("links.js").bufferedReader().use { it.readText() })
        var kept = ""
        for (start in STARTS) {
            for ((round, on) in listOf(false, true).withIndex()) {
                // A new browser, because one remembers which pages someone has read.
                if (::activity.isInitialized) close(activity)
                startBrowser()
                forgetTotals()
                prefs.isOn = on
                open(start)
                waitFor(start, 90) { js("location.href.startsWith('https://$start') && document.readyState") == "\"complete\"" }
                js("scrollBy(0, innerHeight)") // The top of a page is often mostly menus.
                val found = ReadAhead.parse(js(script))!!
                val next = found.words.last { it != found.next.firstOrNull() }
                if (on) waitFor("words", 40) { prefs.today.loaded >= 2 }
                SystemClock.sleep(8_000) // Someone reads.
                if (!on) assertEquals("words while it is off", 0, prefs.today.loaded)
                val tapped = js("window.tapped = Date.now(), [...document.links].find((link) => link.href === ${JSONObject.quote(next)}).click(), window.tapped")
                waitFor(next, 60) { js("location.href.startsWith('http') && location.href !== 'https://$start' && document.readyState") == "\"complete\"" }
                val how = js("performance.getEntriesByType('navigation')[0].deliveryType")
                val text = js("Math.round(performance.timeOrigin + performance.getEntriesByName('first-contentful-paint')[0].startTime - $tapped)")
                Log.i(TAG, "$start round $round, ${if (on) "words loaded early" else "without"}: $next shows text after $text ms, $how, ${prefs.today.bytes} bytes for ${prefs.today.loaded} pages")
                assertEquals("the reply loaded early was used", on, how == "\"navigational-prefetch\"")
                if (on) kept = found.words.first { it != next }
            }
        }
        // What was kept goes with the browser.
        close(activity)
        startBrowser()
        open(kept)
        waitFor(kept, 60) { js("location.href.startsWith('https') && document.readyState") == "\"complete\"" }
        assertEquals("a closed browser's page is still there", "\"\"", js("performance.getEntriesByType('navigation')[0].deliveryType"))
    }

    private fun startBrowser() {
        activity = instrumentation.startActivitySync(
            // A new one even if the earlier one is still there.
            Intent(app, BrowserActivity::class.java).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK or Intent.FLAG_ACTIVITY_MULTIPLE_TASK),
        ) as BrowserActivity
    }

    private fun open(address: String) = instrumentation.runOnMainSync {
        activity.findViewById<EditText>(R.id.address).run {
            setText(address)
            onEditorAction(EditorInfo.IME_ACTION_GO)
        }
    }

    private fun web() = activity.findViewById<FrameLayout>(R.id.web).getChildAt(0) as WebView

    private fun js(script: String): String {
        val result = CompletableFuture<String>()
        instrumentation.runOnMainSync {
            web().evaluateJavascript(script) { result.complete(it) }
        }
        return result.get(20, TimeUnit.SECONDS)
    }

    private fun waitFor(what: String, seconds: Int, isDone: () -> Boolean) {
        repeat(seconds * 5) {
            if (isDone()) return
            SystemClock.sleep(200)
        }
        saveScreenshot("failed")
        fail("Waited $seconds s for $what. The page says ${js("[location.href, document.readyState, document.links.length].join(' ')")}")
    }

    private fun saveScreenshot(name: String) {
        val file = File(app.getExternalFilesDir(null), "$name.png")
        file.outputStream().use { instrumentation.uiAutomation.takeScreenshot().compress(Bitmap.CompressFormat.PNG, 100, it) }
    }

    private companion object {
        const val TAG = "BrowserLiveTest"
        const val SITE = "hacks.mozilla.org"
        const val ENGINE_PORT = 8090
        val STARTS = listOf("hacks.mozilla.org/", "www.gov.uk/browse/abroad")
        val PAGES = listOf("hacks.mozilla.org/", "en.wikipedia.org/wiki/Airplane", "www.gov.uk/browse/abroad", "www.python.org/", "web.dev/articles/vitals")
    }
}

/** Passes connections on, each piece [delayMs] later in both directions. */
private class SlowLink(port: Int, private val to: Int) : AutoCloseable {
    @Volatile var delayMs = 0L
    private val server = ServerSocket(port, 50, InetAddress.getByName("127.0.0.1"))

    init {
        thread(isDaemon = true) {
            try {
                while (true) {
                    val near = server.accept()
                    val far = Socket("127.0.0.1", to)
                    pass(near, far)
                    pass(far, near)
                }
            } catch (_: IOException) {
                // Closed.
            }
        }
    }

    private fun pass(from: Socket, onward: Socket) {
        val pieces = LinkedBlockingQueue<Pair<Long, ByteArray?>>()
        thread(isDaemon = true) {
            val buffer = ByteArray(64 * 1024)
            while (true) {
                val size = try {
                    from.getInputStream().read(buffer)
                } catch (_: IOException) {
                    -1
                }
                pieces.put(SystemClock.elapsedRealtime() + delayMs to if (size < 0) null else buffer.copyOf(size))
                if (size < 0) break
            }
        }
        thread(isDaemon = true) {
            try {
                while (true) {
                    val (due, piece) = pieces.take()
                    SystemClock.sleep(maxOf(0, due - SystemClock.elapsedRealtime()))
                    if (piece == null) break
                    onward.getOutputStream().write(piece)
                }
                onward.shutdownOutput()
            } catch (_: IOException) {
                from.close()
            }
        }
    }

    override fun close() = server.close()
}
