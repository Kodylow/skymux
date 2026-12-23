package dev.skymux

import android.app.Activity
import android.content.ActivityNotFoundException
import android.content.ClipData
import android.content.ClipboardManager
import android.content.Intent
import android.net.Uri
import android.os.Build
import android.view.View
import android.view.WindowInsets
import android.widget.TextView
import android.widget.Toast

/** What every SkyMux screen shares: drawing behind the system bars, and a title with a back button. */
abstract class Page : Activity() {

    /** Shows [layout] under a back button and [title]. */
    protected fun setPage(layout: Int, title: Int) {
        setContentView(R.layout.page)
        layoutInflater.inflate(layout, findViewById(R.id.page), true)
        findViewById<View>(R.id.back).setOnClickListener { goBack() }
        setPageTitle(title)
        fitSystemBars()
    }

    protected fun setPageTitle(title: Int) {
        val view = findViewById<TextView>(R.id.page_title)
        val text = getString(title)
        if (view.text.toString() != text) view.text = text
        setTitle(text)
    }

    protected open fun goBack() = finish()

    /** Keeps content clear of the status bar, navigation bar, camera cutout and keyboard. */
    protected fun fitSystemBars() {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            window.setDecorFitsSystemWindows(false)
        } else {
            @Suppress("DEPRECATION")
            window.decorView.systemUiVisibility = window.decorView.systemUiVisibility or
                View.SYSTEM_UI_FLAG_LAYOUT_STABLE or
                View.SYSTEM_UI_FLAG_LAYOUT_FULLSCREEN or
                View.SYSTEM_UI_FLAG_LAYOUT_HIDE_NAVIGATION
        }
        findViewById<View>(android.R.id.content).setOnApplyWindowInsetsListener { view, insets ->
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
                val bars = insets.getInsets(
                    WindowInsets.Type.systemBars() or WindowInsets.Type.displayCutout() or WindowInsets.Type.ime(),
                )
                view.setPadding(bars.left, bars.top, bars.right, bars.bottom)
            } else {
                @Suppress("DEPRECATION")
                view.setPadding(
                    insets.systemWindowInsetLeft,
                    insets.systemWindowInsetTop,
                    insets.systemWindowInsetRight,
                    insets.systemWindowInsetBottom,
                )
            }
            insets
        }
    }

    protected fun onTap(id: Int, action: () -> Unit) = findViewById<View>(id).setOnClickListener { action() }

    protected fun open(screen: Class<out Activity>) = startActivity(Intent(this, screen))

    protected fun openWeb(url: String) {
        try {
            startActivity(Intent(Intent.ACTION_VIEW, Uri.parse(url)))
        } catch (_: ActivityNotFoundException) {
            Toast.makeText(this, getString(R.string.no_browser, url.substringBefore('#')), Toast.LENGTH_LONG).show()
        }
    }

    protected fun copy(text: CharSequence) {
        getSystemService(ClipboardManager::class.java).setPrimaryClip(ClipData.newPlainText("SkyMux", text))
    }

    protected fun clipboardText(): String =
        getSystemService(ClipboardManager::class.java).primaryClip
            ?.takeIf { it.itemCount > 0 }
            ?.getItemAt(0)?.coerceToText(this)?.toString()?.trim().orEmpty()

    protected companion object {
        const val PRIVACY_URL = "https://${SkyMuxServer.HOST}/privacy"
    }
}

/** The server SkyMux runs itself. */
internal object SkyMuxServer {
    const val HOST = "skymux.replit.app"
    const val RELAY = "wss://$HOST/mux"
}
