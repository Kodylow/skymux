package dev.skymux.screens

import android.app.ActivityManager
import android.content.ActivityNotFoundException
import android.content.Intent
import android.graphics.Bitmap
import android.net.ConnectivityManager
import android.net.NetworkCapabilities
import android.net.Uri
import android.net.http.SslError
import android.os.Build
import android.os.Bundle
import android.os.CancellationSignal
import android.os.Handler
import android.os.Looper
import android.os.SystemClock
import android.text.format.Formatter
import android.util.Log
import android.view.Menu
import android.view.View
import android.view.ViewGroup
import android.view.inputmethod.InputMethodManager
import android.webkit.ConsoleMessage
import android.webkit.CookieManager
import android.webkit.RenderProcessGoneDetail
import android.webkit.SslErrorHandler
import android.webkit.ValueCallback
import android.webkit.WebChromeClient
import android.webkit.WebResourceError
import android.webkit.WebResourceRequest
import android.webkit.WebResourceResponse
import android.webkit.WebSettings
import android.webkit.WebStorage
import android.webkit.WebView
import android.webkit.WebViewClient
import android.widget.EditText
import android.widget.FrameLayout
import android.widget.PopupMenu
import android.widget.ProgressBar
import android.widget.TextView
import android.widget.Toast
import android.window.OnBackInvokedDispatcher
import androidx.annotation.OptIn
import androidx.webkit.PrefetchException
import androidx.webkit.PrefetchNetworkException
import androidx.webkit.PrefetchParameters
import androidx.webkit.PrefetchResult
import androidx.webkit.PrerenderException
import androidx.webkit.PrerenderOperationCallback
import androidx.webkit.Profile
import androidx.webkit.ProxyConfig
import androidx.webkit.ProxyController
import androidx.webkit.ScriptHandler
import androidx.webkit.WebViewCompat
import androidx.webkit.WebViewFeature
import androidx.webkit.WebViewOutcomeReceiver
import dev.skymux.BuildConfig
import dev.skymux.R
import dev.skymux.background.Components
import dev.skymux.background.FlightAssist
import dev.skymux.background.PackJobs
import dev.skymux.engine.VpnState
import dev.skymux.engine.canReachServer
import dev.skymux.flight.CabinNetworks
import dev.skymux.flight.FlightDetector
import dev.skymux.state.AppPrefs
import dev.skymux.state.CredentialStore
import dev.skymux.state.DirectSites
import dev.skymux.state.Engine
import dev.skymux.state.Express
import dev.skymux.state.KeptPages
import dev.skymux.state.LaterPage
import dev.skymux.state.PackChoices
import dev.skymux.state.ReadAhead
import dev.skymux.state.ReadAheadPrefs
import dev.skymux.state.SavedPages
import dev.skymux.state.WebAddress

/**
 * A plain browser that keeps the next page ready while the person reads, and loads a page that didn't
 * open once there is a connection.
 */
class BrowserActivity : Page() {
    private val main = Handler(Looper.getMainLooper())
    private val tick = Runnable { tick() }
    private val prefs by lazy { ReadAheadPrefs(this) }
    private val linkScript by lazy {
        ReadAhead.script(assets.open("links.js").bufferedReader().use { it.readText() })
    }
    private val prefsForAll by lazy { AppPrefs(this) }
    private val wordsScript by lazy {
        // WebView can't be told "every https address", only "every address".
        "if (location.protocol === 'https:') {\n${assets.open("words.js").bufferedReader().use { it.readText() }}\n}"
    }
    private lateinit var address: EditText
    private var web: WebView? = null
    private var visible = false
    private var canExpress = false

    /** Whether pages go through SkyMux, or null before that was set. */
    private var proxied: Boolean? = null

    /** A page was asked for and hasn't arrived. Without this, an address change is the site's own. */
    private var expectsPage = false
    private var upgraded: String? = null

    /** The page the message is about, if it can be tried again. */
    private var failed: String? = null
    /** What the browser last set out to load. Written on a thread of the WebView. */
    @Volatile
    private var lastRequest: KeptPages.Request? = null

    /** A failed page, and how it waits in the engine's list. */
    private data class Kept(val url: String, val page: LaterPage)

    private var kept: Kept? = null
    private var choices: PackChoices? = null
    private var isOffline = false
    private var pickedFiles: ValueCallback<Array<Uri>>? = null
    private var loading: CancellationSignal? = null

    /** Pages whose words are on their way. Clearing the cache drops those that came. */
    private val wordLoads = HashMap<String, CancellationSignal>()

    /** Links on the page that come to the app when they are tapped. */
    private val tappable = HashSet<String>()
    private var delayMs = 0.0
    private var receivedBefore = 0L

    /** Shows the words of every page first, while it is there. */
    private var wordsFirst: ScriptHandler? = null

    private val readAhead = ReadAhead(object : ReadAhead.Browser {
        override fun findLinks() {
            web?.evaluateJavascript(linkScript) { found -> if (visible) links(found) }
        }

        override fun loadWords(urls: List<String>) = loadWordsAhead(urls)

        override fun stopWords(urls: List<String>) = urls.forEach { wordLoads.remove(it)?.cancel() }

        override fun load(url: String) = loadAhead(url)

        override fun stopLoading() {
            loading?.cancel()
            loading = null
        }

        override fun count(loaded: Int, opened: Int, bytes: Long) = prefs.count(loaded, opened, bytes)
    })

    private fun links(found: String?): Unit = readAhead.links(ReadAhead.parse(found))

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        setContentView(R.layout.activity_browser)
        setTitle(R.string.browse)
        fitSystemBars()
        address = findViewById(R.id.address)
        address.setOnEditorActionListener { _, _, _ ->
            WebAddress.parse(address.text.toString())?.let(::go)
            true
        }
        onTap(R.id.back) { finish() }
        onTap(R.id.menu) { showMenu() }
        onTap(R.id.retry) { failed?.let(::go) }
        onTap(R.id.keep) {
            FlightAssist.askForNotifications(this)
            keepFailed()
        }
        onTap(R.id.kept_cancel) { forgetKept() }
        onTap(R.id.saved_copy) { failed?.let(::showSaved) }
        onTap(R.id.retry_express) { failed?.let { share(it, ExpressActivity::class.java) } }
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
            onBackInvokedDispatcher.registerOnBackInvokedCallback(OnBackInvokedDispatcher.PRIORITY_DEFAULT) { goBack() }
        }

        val view = createWebView()
        if (view == null) {
            showMessage(R.string.browser_missing)
            address.isEnabled = false
            findViewById<View>(R.id.menu).show(false)
            return
        }
        web = view
        openBrowsers += this
        findViewById<FrameLayout>(R.id.web).addView(view, 0, ViewGroup.LayoutParams(MATCH, MATCH))
        // Android can end the app without telling it, so what it left behind goes now.
        // Not while another browser is open: a link on a saved page must not sign that one out.
        if (savedInstanceState == null && openBrowsers.none { it !== this && !it.isFinishing }) {
            forgetPages(view)
            forgetSites()
        }
        if (savedInstanceState == null || view.restoreState(savedInstanceState) == null) {
            showMessage(R.string.browser_start)
            address.requestFocus()
        } else {
            showMessage(null)
        }
        if (savedInstanceState == null) intent.getStringExtra(Components.EXTRA_URL)?.let(::open)
    }

    override fun onSaveInstanceState(outState: Bundle) {
        super.onSaveInstanceState(outState)
        web?.saveState(outState)
    }

    override fun onStart() {
        super.onStart()
        visible = true
        proxied = null // SkyMux may have been off for a while without anyone looking.
        web?.onResume()
        tick()
    }

    override fun onStop() {
        visible = false
        main.removeCallbacks(tick)
        web?.onPause()
        super.onStop()
    }

    override fun onPause() {
        super.onPause()
        // onDestroy can come seconds later. Until then the page could store its sign-in again, after a
        // browser opened since has cleared everything.
        if (isFinishing) close()
    }

    override fun onDestroy() {
        close()
        super.onDestroy()
    }

    /** Ends the page. The last browser also clears what they all share, so none signs another out. */
    private fun close() {
        val view = web ?: return
        web = null
        readAhead.stop()
        openBrowsers -= this
        val isLast = isFinishing && openBrowsers.isEmpty()
        if (isLast) forgetPages(view)
        (view.parent as? ViewGroup)?.removeView(view)
        view.destroy()
        if (isLast) forgetSites() // After the page's end, when it can store nothing more.
    }

    /** From Android 13 the system calls the callback set in onCreate; older versions call this. */
    @Suppress("OVERRIDE_DEPRECATION")
    override fun onBackPressed() = goBack()

    override fun goBack() {
        val view = web
        if (view != null && failed != null && view.url == failed && view.canGoBack()) {
            // Behind the message is the WebView's own error page, so skip that too.
            showMessage(null)
            expectsPage = true
            view.goBack()
        } else if (view?.url != null && view.url != failed && findViewById<View>(R.id.browser_message).visibility == View.VISIBLE) {
            showMessage(null) // The page that didn't open never replaced the one behind the message.
            expectsPage = false
            showAddress()
        } else if (view != null && view.canGoBack()) {
            expectsPage = true
            view.goBack()
        } else {
            finish()
        }
    }

    private fun createWebView(): WebView? {
        val view = try {
            WebView(this)
        } catch (e: RuntimeException) { // Android System WebView is missing, turned off or updating.
            Log.w(TAG, "No WebView", e)
            return null
        }
        view.settings.apply {
            javaScriptEnabled = true
            domStorageEnabled = true
            builtInZoomControls = true
            displayZoomControls = false
            useWideViewPort = true
            loadWithOverviewMode = true
            allowFileAccess = false
            allowContentAccess = false
            mixedContentMode = WebSettings.MIXED_CONTENT_NEVER_ALLOW
        }
        if (WebViewFeature.isFeatureSupported(WebViewFeature.DOCUMENT_START_SCRIPT)) {
            // Videos load only once someone presses play.
            val script = assets.open("videos.js").bufferedReader().use { it.readText() }
            WebViewCompat.addDocumentStartJavaScript(view, script, setOf("*"))
        }
        view.webViewClient = Client()
        view.webChromeClient = object : WebChromeClient() {
            override fun onProgressChanged(view: WebView, percent: Int) = showProgress(percent)

            // Android would copy these into the system log, and problem reports include that log.
            override fun onConsoleMessage(message: ConsoleMessage) = true

            override fun onShowFileChooser(
                view: WebView, picked: ValueCallback<Array<Uri>>, params: FileChooserParams,
            ): Boolean = pickFiles(picked, params)
        }
        view.setDownloadListener { url, _, _, _, _ -> if (url.startsWith("https://")) openWeb(url) }
        view.setOnScrollChangeListener { _, _, _, _, _ -> readAhead.scrolled() }
        return view
    }

    private fun pickFiles(picked: ValueCallback<Array<Uri>>, params: WebChromeClient.FileChooserParams): Boolean {
        pickedFiles?.onReceiveValue(null)
        pickedFiles = null
        return try {
            @Suppress("DEPRECATION") // Its replacement needs the androidx activity library.
            startActivityForResult(params.createIntent(), PICK_FILES)
            pickedFiles = picked
            true
        } catch (_: ActivityNotFoundException) {
            false
        }
    }

    @Deprecated("Its replacement needs the androidx activity library.")
    override fun onActivityResult(requestCode: Int, resultCode: Int, data: Intent?) {
        if (requestCode != PICK_FILES) return
        // The page can't ask again until it has an answer, even if nothing was picked.
        pickedFiles?.onReceiveValue(WebChromeClient.FileChooserParams.parseResult(resultCode, data))
        pickedFiles = null
    }

    private fun forgetPages(view: WebView) {
        view.clearHistory()
        view.clearCache(true)
        view.clearFormData()
    }

    private fun forgetSites() {
        CookieManager.getInstance().removeAllCookies(null)
        WebStorage.getInstance().deleteAllData()
    }

    private fun go(url: String) {
        val view = web ?: return
        useSkyMux(VpnState.isOn)
        expectsPage = true
        showMessage(null)
        getSystemService(InputMethodManager::class.java).hideSoftInputFromWindow(address.windowToken, 0)
        view.requestFocus()
        // Loading the address is also what swaps in a page that was loaded early.
        view.loadUrl(url)
    }

    /** Chooses for the pages opened from now on. */
    private fun arrangeWords() {
        val view = web ?: return
        val wanted = canShowWords && prefs.wordsFirst && proxied == true && delayMs >= slowMs
        if (wanted == (wordsFirst != null)) return
        // Adding or removing a script makes the WebView drop a page loaded early, which is worth more. The
        // delay often changes while someone reads. What a person chooses counts at once.
        if (readAhead.hasPage && prefs.wordsFirst && proxied == true) return
        wordsFirst?.remove()
        // In a world of its own, so the page and the script can't change each other's code.
        // From there its request also skips the site's service worker, which could answer with other words or ask twice.
        wordsFirst = if (!wanted) null else WebViewCompat.addJavaScriptOnEvent(
            view, wordsScript, WebViewCompat.INJECTION_EVENT_DOCUMENT_START, setOf("*"),
            WebViewCompat.getExecutionWorld(view, "skymux"),
        )
    }

    private val canShowWords by lazy { WebViewFeature.isFeatureSupported(WebViewFeature.JS_INJECTION_IN_FRAME_AND_WORLD) }

    private fun tick() {
        main.removeCallbacks(tick)
        useSkyMux(VpnState.isOn)
        Engine.read { engine ->
            if (!visible) return@read
            if (engine == null) {
                receivedBefore = Long.MAX_VALUE
            } else {
                if (engine.receivedBytes < receivedBefore) { // SkyMux started again.
                    proxied = null
                    useSkyMux(VpnState.isOn)
                }
                receivedBefore = engine.receivedBytes
            }
            delayMs = engine?.takeIf { it.healthy > 0 }?.delayMs ?: 0.0
            arrangeWords()
            canExpress = engine.canReachServer && Express.isAllowed(CredentialStore(this).relayAddress())
            watchConnection()
            // A guess isn't worth mobile data, also when that only helps weak Wi-Fi out.
            val usable = engine != null && engine.healthy > 0 && !engine.addsMobileData &&
                prefs.isOn && canReadAhead && isOnWifi()
            readAhead.tick(
                SystemClock.elapsedRealtime(), engine?.receivedBytes.takeIf { usable }, wordsFirst != null && canKeepWords,
            )
            main.removeCallbacks(tick)
            main.postDelayed(tick, ReadAhead.TICK_MS)
        }
    }

    /** Opens the failed page as soon as there is internet, and doesn't leave anyone waiting without. */
    private fun watchConnection() {
        val wasOffline = isOffline
        isOffline = !CabinNetworks.hasInternet(this)
        val page = failed
        val asked = lastRequest
        if (page != null && wasOffline && !isOffline && KeptPages.canRepeat(page, asked)) {
            go(page)
        } else if (page == null && expectsPage && wasOffline && asked != null && !CabinNetworks.isConnected(this)) {
            // The engine holds requests while it reconnects, so the page itself may not fail for long.
            expectsPage = false
            web?.stopLoading()
            showFailure(R.string.browser_offline, asked.url)
        }
    }

    // --- Loading a failed page later ---

    private fun offerToKeep(url: String) {
        val store = CredentialStore(this)
        if (!KeptPages.canRepeat(url, lastRequest) || !store.hasRelay() || prefsForAll.passEnded()) return
        SavedPages.isSaved(this, url) { saved -> if (failed == url) findViewById<View>(R.id.saved_copy).show(saved) }
        if (kept?.url == url) return showKept()
        // A page that failed for another reason would most likely fail again.
        if (prefsForAll.keepsFailedPages && isOffline) return keepFailed()
        findViewById<View>(R.id.keep).show(true)
        findViewById<TextView>(R.id.keep_text).setTextOrHide(getString(R.string.keep_page_text))
    }

    private fun keepFailed() {
        val url = failed ?: return
        findViewById<View>(R.id.keep).show(false)
        SavedPages.keep(this, url) { page, list ->
            if (list != null) PackJobs.arrange(this, list, soon = true)
            if (failed != url) return@keep
            kept = page?.let { Kept(url, it) }
            choices = list?.choices
            showKept()
        }
    }

    private fun showKept() {
        val chosen = choices
        findViewById<View>(R.id.kept).show(kept != null && chosen != null)
        findViewById<TextView>(R.id.keep_text).setTextOrHide(
            getString(
                when {
                    kept == null || chosen == null -> R.string.keep_refused
                    chosen.keptOnMobileData -> R.string.kept_any
                    else -> R.string.kept_wifi
                },
            ),
        )
        if (chosen == null) return
        toggle(R.id.keep_always_row, R.id.keep_always_switch, prefsForAll.keepsFailedPages) {
            prefsForAll.keepsFailedPages = it
        }
        toggle(R.id.kept_mobile_row, R.id.kept_mobile_switch, chosen.keptOnMobileData) { isOn ->
            SavedPages.choose(this, chosen.copy(keptOnMobileData = isOn)) { list ->
                PackJobs.arrange(this, list, soon = true)
                choices = list.choices
                if (kept != null) showKept()
            }
        }
    }

    private fun forgetKept() {
        val page = kept ?: return
        kept = null
        findViewById<View>(R.id.kept).show(false)
        findViewById<View>(R.id.keep).show(failed != null)
        findViewById<TextView>(R.id.keep_text).setTextOrHide(getString(R.string.keep_page_text))
        SavedPages.forgetLater(this, page.page) { list -> PackJobs.arrange(this, list, soon = false) }
    }

    /** SkyMux leaves its own app out of the VPN, so the browser has to be pointed at the engine. */
    private fun useSkyMux(on: Boolean) {
        if (web == null || proxied == on || !WebViewFeature.isFeatureSupported(WebViewFeature.PROXY_OVERRIDE)) return
        proxied = on
        val proxy = ProxyController.getInstance()
        if (!on) return proxy.clearProxyOverride(mainExecutor) {}
        val config = ProxyConfig.Builder().addProxyRule("127.0.0.1:8080").addDirect()
            // After one failed request the WebView goes around SkyMux for five minutes, even if SkyMux is
            // back at once. It forgets that when the settings change, so they are never the same twice.
            .addBypassRule("${++proxyChanges}.skymux.invalid")
        FlightDetector.PORTAL_BYPASS_HOSTS.forEach(config::addBypassRule)
        proxy.setProxyOverride(config.build(), mainExecutor) {}
    }

    private val canReadAhead by lazy {
        WebViewFeature.isFeatureSupported(WebViewFeature.PRERENDER_WITH_URL) &&
            !getSystemService(ActivityManager::class.java).isLowRamDevice
    }

    private val canKeepWords by lazy {
        // The library hides the name of the second one, which covers how many pages and how long.
        WebViewFeature.isFeatureSupported(WebViewFeature.PROFILE_URL_PREFETCH) &&
            WebViewFeature.isFeatureSupported("PREFETCH_CACHE_V1")
    }

    private fun isOnWifi(): Boolean {
        val networks = getSystemService(ConnectivityManager::class.java)
        return networks.getNetworkCapabilities(networks.activeNetwork)
            ?.hasTransport(NetworkCapabilities.TRANSPORT_WIFI) == true
    }

    private fun catchTaps(view: WebView, urls: List<String>) {
        tappable += urls
        view.evaluateJavascript(ReadAhead.tapScript(urls, view.url ?: return), null)
    }

    /** Has the WebView keep these pages, without their styles, pictures and scripts, so words.js can show them. */
    @OptIn(Profile.ExperimentalUrlPrefetch::class)
    private fun loadWordsAhead(urls: List<String>) {
        val view = web ?: return
        catchTaps(view, urls)
        val pages = WebViewCompat.getProfile(view).prefetchCache
        pages.maxPrefetches = ReadAhead.MOST_WORDS
        pages.prefetchTtlSeconds = WORDS_KEPT_SECONDS
        // What the browser says about itself when someone opens a page.
        val asUsual = PrefetchParameters.Builder().setShouldSendClientHints(true).build()
        for (url in urls) {
            val signal = CancellationSignal()
            wordLoads[url] = signal
            pages.prefetchUrlAsync(
                url, signal, mainExecutor, asUsual,
                object : WebViewOutcomeReceiver<PrefetchResult, PrefetchException> {
                    override fun onResult(result: PrefetchResult) = came(isRefused = false)

                    override fun onError(error: PrefetchException) =
                        came(isRefused = error is PrefetchNetworkException && error.httpResponseStatusCode >= 400)

                    private fun came(isRefused: Boolean) {
                        if (wordLoads.remove(url, signal)) readAhead.wordsCame(url, isRefused)
                    }
                },
            )
        }
    }

    private fun loadAhead(url: String) {
        val view = web ?: return
        catchTaps(view, listOf(url))
        val signal = CancellationSignal()
        loading = signal
        WebViewCompat.prerenderUrlAsync(
            view, url, signal, mainExecutor,
            object : PrerenderOperationCallback {
                override fun onPrerenderActivated() = note("Opened the page loaded early")

                override fun onError(error: PrerenderException) {
                    note("The page loaded early is gone: $error, caused by ${error.cause}")
                    if (loading === signal) readAhead.failed(url)
                }
            },
        )
    }

    /** The browser's messages can hold addresses, and problem reports include the system log. */
    private fun note(message: String) {
        if (BuildConfig.DEBUG) Log.i(TAG, message)
    }

    private inner class Client : WebViewClient() {
        /** Not called again when a site sends the browser on to another address. */
        override fun shouldInterceptRequest(view: WebView, request: WebResourceRequest): WebResourceResponse? {
            if (request.isForMainFrame) lastRequest = KeptPages.Request(request.url.toString(), request.method)
            return null
        }

        override fun onPageFinished(view: WebView, url: String) {
            // Also called for the WebView's own error page.
            if (failed == null && !expectsPage && kept?.url?.let { it == lastRequest?.url } == true) forgetKept()
        }

        override fun shouldOverrideUrlLoading(view: WebView, request: WebResourceRequest): Boolean {
            if (!request.isForMainFrame) return false
            val url = request.url.toString()
            return when (request.url.scheme?.lowercase()) {
                "https" -> false
                ReadAhead.OPEN -> {
                    // Pages can come here without a tap too. It only opens what was loaded early for them.
                    Uri.decode(request.url.encodedSchemeSpecificPart).takeIf { it in tappable }?.let { ready ->
                        readAhead.open(ready)
                        go(ready)
                    }
                    true
                }
                "http" -> {
                    openSecurely(url)
                    true
                }
                in APP_SCHEMES -> {
                    if (request.hasGesture()) openApp(request.url)
                    true
                }
                else -> request.url.scheme !in PAGE_SCHEMES
            }
        }

        override fun onPageStarted(view: WebView, url: String, favicon: Bitmap?) {
            expectsPage = true
        }

        override fun doUpdateVisitedHistory(view: WebView, url: String, isReload: Boolean) {
            if (!address.hasFocus()) showAddress()
            if (expectsPage) {
                expectsPage = false
                upgraded = null
                tappable.clear()
                readAhead.arrived(url)
                SavedPages.noteVisit(this@BrowserActivity, url)
            } else {
                readAhead.addressChanged(url)
            }
        }

        override fun onReceivedError(view: WebView, request: WebResourceRequest, error: WebResourceError) {
            if (!request.isForMainFrame) return
            isOffline = isOffline || !CabinNetworks.hasInternet(this@BrowserActivity)
            showFailure(if (isOffline) R.string.browser_offline else R.string.browser_failed, request.url.toString())
        }

        override fun onReceivedSslError(view: WebView, handler: SslErrorHandler, error: SslError) {
            handler.cancel()
            // Also called for pictures and scripts, which are only left out.
            if (error.url == view.url || expectsPage) showFailure(R.string.browser_not_secure, error.url)
        }

        override fun onRenderProcessGone(view: WebView, detail: RenderProcessGoneDetail): Boolean {
            Toast.makeText(this@BrowserActivity, R.string.browser_closed, Toast.LENGTH_LONG).show()
            finish()
            return true
        }
    }

    /** Opens a link from a saved page. */
    private fun open(url: String) = if (url.startsWith("https://")) go(url) else openSecurely(url)

    /** SkyMux opens only https pages. A site that insists on http goes to the person's own browser. */
    private fun openSecurely(url: String) {
        val secure = "https" + url.substring("http".length)
        if (upgraded == secure) return openWeb(url)
        upgraded = secure
        go(secure)
    }

    private fun openApp(uri: Uri) {
        try {
            startActivity(Intent(Intent.ACTION_VIEW, uri))
        } catch (_: ActivityNotFoundException) {
            Log.i(TAG, "No app for this kind of link")
        }
    }

    private fun showAddress() {
        val url = web?.url ?: return
        if (address.text.toString() != url) address.setText(url)
    }

    private fun showFailure(text: Int, url: String) {
        readAhead.stop()
        showMessage(text, url)
        if (text != R.string.browser_not_secure) offerToKeep(url)
    }

    private fun showMessage(text: Int?, page: String? = null) {
        failed = page
        for (id in listOf(R.id.keep, R.id.keep_text, R.id.kept, R.id.saved_copy)) findViewById<View>(id).show(false)
        findViewById<View>(R.id.retry).show(page != null)
        findViewById<View>(R.id.retry_express).show(page != null && canExpress)
        findViewById<View>(R.id.browser_message).show(text != null)
        web?.show(text == null)
        findViewById<TextView>(R.id.browser_text).setTextOrHide(text?.let(::getString))
    }

    private fun showProgress(percent: Int) {
        findViewById<ProgressBar>(R.id.progress).apply {
            progress = percent
            visibility = if (percent < 100) View.VISIBLE else View.INVISIBLE
        }
    }

    private fun showMenu() {
        val url = web?.url?.takeIf { it.startsWith("https://") }
        val popup = PopupMenu(this, findViewById(R.id.menu))
        val menu = popup.menu
        fun add(text: Int, action: () -> Unit) = menu.add(text).setOnMenuItemClickListener {
            action()
            true
        }
        if (canReadAhead) {
            add(R.string.read_ahead) { turnReadAhead(!prefs.isOn) }.setCheckable(true).isChecked = prefs.isOn
            menu.add(Menu.NONE, Menu.NONE, Menu.NONE, readAheadSummary()).isEnabled = false
        } else {
            menu.add(R.string.read_ahead_unsupported).isEnabled = false
        }
        if (canShowWords) {
            add(R.string.words_first) {
                prefs.wordsFirst = !prefs.wordsFirst
                arrangeWords()
            }.setCheckable(true).isChecked = prefs.wordsFirst
        }
        if (url != null) {
            add(R.string.reload) { reload() }
            DirectSites.siteOf(url)?.let { addDirectChoice(menu, it) }
            if (canExpress) {
                add(R.string.express_share) { share(url, ExpressActivity::class.java) }
                add(R.string.save_share) { share(url, SavedPagesActivity::class.java) }
                add(R.string.load_later) { loadLater(url) }
            }
            add(R.string.open_in_browser) { openWeb(url) }
        }
        add(R.string.waiting_pages) { open(SavedPagesActivity::class.java) }
        popup.show()
    }

    /** Some sites turn away visitors who come through a server. */
    private fun addDirectChoice(menu: Menu, host: String) {
        if (!CredentialStore(this).hasRelay()) return
        val sites = DirectSites(this)
        val chosen = sites.covering(host)
        val item = menu.add(getString(R.string.direct_open, chosen ?: host)).setCheckable(true).setChecked(chosen != null)
        item.setOnMenuItemClickListener {
            if (chosen == null) {
                askToSkipBoost(host) { reload() }
            } else {
                sites.remove(chosen)
                reload()
            }
            true
        }
    }

    private fun reload() {
        expectsPage = true
        web?.reload()
    }

    private fun readAheadSummary(): String {
        if (!VpnState.isOn) return getString(R.string.read_ahead_needs_on)
        val today = prefs.today
        return getString(
            R.string.read_ahead_today, today.opened, today.loaded, Formatter.formatShortFileSize(this, today.bytes),
        )
    }

    private fun turnReadAhead(on: Boolean) {
        prefs.isOn = on
        val url = web?.url
        // Turning it off drops what is loading. Turning it on starts with the page on show.
        readAhead.stop()
        if (on && url != null) readAhead.arrived(url)
    }

    private fun loadLater(url: String) {
        var isRefused = false
        SavedPages.loadLater(this, url, onRefused = { isRefused = true }) { list ->
            PackJobs.arrange(this, list, soon = true)
            val answer = if (isRefused) R.string.save_private else R.string.load_later_done
            Toast.makeText(this, answer, Toast.LENGTH_LONG).show()
        }
    }

    private fun share(url: String, screen: Class<*>) = startActivity(
        Intent(this, screen).setAction(Intent.ACTION_SEND).setType("text/plain").putExtra(Intent.EXTRA_TEXT, url),
    )

    companion object {
        /** Round trip from which words are worth showing before the rest of a page, as in background.js. */
        internal var slowMs = 200.0

        private var proxyChanges = 0

        /** Browsers that haven't been destroyed yet. */
        private val openBrowsers = mutableSetOf<BrowserActivity>()

        private const val TAG = "SkyMux"
        private const val PICK_FILES = 1
        private const val WORDS_KEPT_SECONDS = 300 // As in Chrome. The WebView's own choice is 60.
        private const val MATCH = ViewGroup.LayoutParams.MATCH_PARENT
        private val APP_SCHEMES = setOf("mailto", "tel", "sms", "geo", "market")
        private val PAGE_SCHEMES = setOf("about", "blob", "data")
    }
}
