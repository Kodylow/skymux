package dev.skymux.screens

import android.content.Intent
import android.os.Bundle
import android.text.format.DateUtils
import android.util.Log
import android.view.View
import android.view.ViewGroup
import android.webkit.RenderProcessGoneDetail
import android.webkit.WebResourceRequest
import android.webkit.WebView
import android.webkit.WebViewClient
import android.widget.FrameLayout
import android.widget.TextView
import dev.skymux.R
import dev.skymux.background.Components
import dev.skymux.state.KeptPages
import dev.skymux.state.SavedCopy
import dev.skymux.state.SavedPages

/**
 * Shows a page saved on this phone, whether or not SkyMux is on. The page comes from a website, so
 * it runs no scripts and loads nothing. Links on it open in SkyMux's browser.
 */
class SavedPageActivity : Page() {
    private var web: WebView? = null

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        setContentView(R.layout.activity_saved_page)
        setTitle(R.string.saved_page)
        fitSystemBars()
        onTap(R.id.back) { finish() }
        show(intent)
    }

    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        setIntent(intent)
        show(intent)
    }

    override fun onDestroy() {
        web?.let {
            (it.parent as? ViewGroup)?.removeView(it)
            it.destroy()
        }
        web = null
        super.onDestroy()
    }

    private fun show(intent: Intent) {
        val url = intent.getStringExtra(Components.EXTRA_URL) ?: return finish()
        val address = findViewById<TextView>(R.id.address)
        address.text = url.substringAfter("://")
        // What was open before must not stay under the new address.
        web?.show(false)
        findViewById<View>(R.id.unchecked).show(false)
        onTap(R.id.full_page) { browse(url) }
        SavedPages.seen(this, url)
        SavedPages.readPage(this, url) { copy ->
            if (isDestroyed || getIntent() !== intent) return@readPage
            findViewById<View>(R.id.missing).show(copy == null)
            if (copy == null) return@readPage
            address.text = getString(
                R.string.saved_page_from, DateUtils.getRelativeTimeSpanString(copy.savedAtMs), url.substringAfter("://"),
            )
            findViewById<View>(R.id.unchecked).show(copy.isUnchecked)
            onTap(R.id.open_unchecked) {
                findViewById<View>(R.id.unchecked).show(false)
                show(copy)
            }
            if (!copy.isUnchecked) show(copy)
        }
    }

    private fun show(copy: SavedCopy) {
        val view = web ?: createWebView()
        view?.show(true)
        findViewById<View>(R.id.missing).show(view == null)
        view?.loadDataWithBaseURL(KeptPages.SAVED_BASE, KeptPages.content(copy), "text/html", "UTF-8", null)
    }

    private fun createWebView(): WebView? {
        val view = try {
            WebView(this)
        } catch (e: RuntimeException) { // Android System WebView is missing, turned off or updating.
            Log.w("SkyMux", "No WebView", e)
            return null
        }
        view.settings.apply {
            javaScriptEnabled = false
            blockNetworkLoads = true
            allowFileAccess = false
            allowContentAccess = false
            builtInZoomControls = true
            displayZoomControls = false
            useWideViewPort = true
            loadWithOverviewMode = true
        }
        view.webViewClient = object : WebViewClient() {
            override fun shouldOverrideUrlLoading(view: WebView, request: WebResourceRequest): Boolean {
                // Only a tap leads away from the page.
                if (request.hasGesture()) KeptPages.target(request.url.toString())?.let(::browse)
                return true
            }

            override fun onRenderProcessGone(view: WebView, detail: RenderProcessGoneDetail): Boolean {
                finish()
                return true
            }
        }
        findViewById<FrameLayout>(R.id.web).addView(view, 0)
        web = view
        return view
    }

    private fun browse(url: String) =
        startActivity(Intent(this, BrowserActivity::class.java).putExtra(Components.EXTRA_URL, url))
}
