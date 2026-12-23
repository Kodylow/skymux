package dev.skymux.screens

import android.content.Context
import android.content.Intent
import android.graphics.Bitmap
import android.os.SystemClock
import android.util.Log
import android.view.KeyEvent
import android.view.inputmethod.EditorInfo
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
import java.util.concurrent.CompletableFuture
import java.util.concurrent.TimeUnit
import org.json.JSONObject
import org.junit.After
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Assert.fail
import org.junit.Before
import org.junit.Test
import org.junit.runner.RunWith

/** Reads a public site through the real engine in Direct Mode, and opens the page loaded early. */
@RunWith(AndroidJUnit4::class)
class BrowserLiveTest {
    private val instrumentation = InstrumentationRegistry.getInstrumentation()
    private val app: Context = instrumentation.targetContext
    private lateinit var activity: BrowserActivity

    @Before
    fun startEngine() {
        app.getSharedPreferences("skymux_read_ahead", Context.MODE_PRIVATE).edit().clear().commit()
        val config = JSONObject()
            .put("mode", "direct")
            .put("socks_listen", "127.0.0.1:1080")
            .put("http_listen", "127.0.0.1:8080")
        assertEquals(0, SkyMuxBridge.start(config.toString()))
        // The browser only looks at the state, so the test needs no VPN permission.
        VpnState.current = VpnState.State.CONNECTED
    }

    @After
    fun stopEngine() {
        VpnState.current = VpnState.State.DISCONNECTED
        SkyMuxBridge.stop()
    }

    @Test
    fun opensThePageItLoadedEarly() {
        Log.i(TAG, "WebView ${WebViewCompat.getCurrentWebViewPackage(app)?.versionName}")
        assertTrue("this WebView can't read ahead", WebViewFeature.isFeatureSupported(WebViewFeature.PRERENDER_WITH_URL))
        activity = instrumentation.startActivitySync(
            Intent(app, BrowserActivity::class.java).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK),
        ) as BrowserActivity
        val prefs = ReadAheadPrefs(app)

        instrumentation.runOnMainSync {
            activity.findViewById<EditText>(R.id.address).run {
                setText(SITE)
                onEditorAction(EditorInfo.IME_ACTION_GO)
            }
        }
        waitFor("the page to load", 60) { js("document.readyState") == "\"complete\"" && js("location.host") == "\"$SITE\"" }
        saveScreenshot("page")
        waitFor("a page to load early", 60) { prefs.today.loaded == 1 }
        waitFor("its data", 60) { prefs.today.bytes > 0 }
        SystemClock.sleep(8_000)
        assertTrue("the engine carried the pages", EngineStatus.parse(SkyMuxBridge.statusJson())!!.receivedBytes > 20_000)

        val script = ReadAhead.script(app.assets.open("links.js").bufferedReader().use { it.readText() })
        val next = ReadAhead.parse(js(script))!!.first()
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

    private fun js(script: String): String {
        val result = CompletableFuture<String>()
        instrumentation.runOnMainSync {
            val web = activity.findViewById<FrameLayout>(R.id.web).getChildAt(0) as WebView
            web.evaluateJavascript(script) { result.complete(it) }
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
    }
}
