package dev.skymux.screens

import android.content.Context
import android.content.Intent
import android.os.ParcelFileDescriptor
import android.os.SystemClock
import android.view.View
import android.webkit.WebView
import android.widget.FrameLayout
import androidx.test.ext.junit.runners.AndroidJUnit4
import androidx.test.platform.app.InstrumentationRegistry
import dev.skymux.R
import dev.skymux.engine.SkyMuxBridge
import dev.skymux.flight.CabinNetworks
import java.io.File
import org.junit.After
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Before
import org.junit.Test
import org.junit.runner.RunWith

/** Sends forms in the browser without a connection, and looks at what SkyMux offers to load later. */
@RunWith(AndroidJUnit4::class)
class KeepLiveTest {
    private val instrumentation = InstrumentationRegistry.getInstrumentation()
    private val app: Context = instrumentation.targetContext
    private val settings = app.getSharedPreferences("skymux_prefs", Context.MODE_PRIVATE)
    private lateinit var activity: BrowserActivity

    @Before
    fun goOffline() {
        settings.edit().putString("relay", "wss://relay.example.com/mux").putString("server_name", "relay.example.com").commit()
        File(SkyMuxBridge.savedPagesDir(app)).deleteRecursively()
        shell("svc wifi disable")
        shell("svc data disable")
        waitFor("no connection") { !CabinNetworks.isConnected(app) }
        activity = instrumentation.startActivitySync(
            Intent(app, BrowserActivity::class.java).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK),
        ) as BrowserActivity
    }

    @After
    fun goOnline() {
        activity.finish()
        settings.edit().clear().commit()
        shell("svc wifi enable")
        shell("svc data enable")
        waitFor("a connection") { CabinNetworks.hasInternet(app) }
    }

    @Test
    fun offersToRepeatASearchButNeverAnOrder() {
        submit("post")
        assertEquals("an order", View.GONE, visibility(R.id.keep))
        submit("get")
        waitFor("the offer for a search") { visibility(R.id.keep) == View.VISIBLE }
        instrumentation.runOnMainSync { activity.findViewById<View>(R.id.keep).performClick() }
        waitFor("the search on the list") { SkyMuxBridge.packJson(SkyMuxBridge.savedPagesDir(app))!!.contains("https://shop.example.com/go?q=blue") }
        waitFor("the way back") { visibility(R.id.kept) == View.VISIBLE }
        instrumentation.runOnMainSync { activity.findViewById<View>(R.id.kept_cancel).performClick() }
        waitFor("an empty list") { SkyMuxBridge.packJson(SkyMuxBridge.savedPagesDir(app))!!.contains("\"later\":[]") }
    }

    /** Shows a page with a form and sends it, then waits for the message that it failed. */
    private fun submit(method: String) {
        val page = "<body onload='document.forms[0].submit()'><form method=$method action=/go><input name=q value=blue></form>"
        instrumentation.runOnMainSync {
            val web = activity.findViewById<FrameLayout>(R.id.web).getChildAt(0) as WebView
            web.loadDataWithBaseURL("https://shop.example.com/$method", page, "text/html", "UTF-8", null)
        }
        waitFor("the $method form to fail") { visibility(R.id.retry) == View.VISIBLE }
        SystemClock.sleep(1_000)
        assertTrue(visibility(R.id.browser_message) == View.VISIBLE)
    }

    private fun visibility(id: Int): Int {
        var seen = View.GONE
        instrumentation.runOnMainSync { seen = activity.findViewById<View>(id).visibility }
        return seen
    }

    private fun shell(command: String) =
        ParcelFileDescriptor.AutoCloseInputStream(instrumentation.uiAutomation.executeShellCommand(command)).use { it.readBytes() }

    private fun waitFor(what: String, isDone: () -> Boolean) {
        val end = SystemClock.elapsedRealtime() + 40_000
        while (!isDone()) {
            assertTrue("waited for $what", SystemClock.elapsedRealtime() < end)
            SystemClock.sleep(200)
        }
    }
}
