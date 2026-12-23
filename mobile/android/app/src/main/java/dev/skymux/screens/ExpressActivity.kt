package dev.skymux.screens

import android.content.Intent
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.widget.Button
import android.widget.TextView
import dev.skymux.R
import dev.skymux.background.Components
import dev.skymux.engine.VpnState
import dev.skymux.engine.canReachServer
import dev.skymux.state.AppPrefs
import dev.skymux.state.Engine
import dev.skymux.state.Express
import dev.skymux.state.SavedPages

/**
 * Opens a shared link as an Express page. Other apps can start this screen, but it does nothing they
 * couldn't do by opening the same local address in the browser themselves.
 */
class ExpressActivity : Page() {
    private val main = Handler(Looper.getMainLooper())
    private val poll = Runnable { refresh() }
    private val prefs by lazy { AppPrefs(this) }
    private var link: String? = null
    private var visible = false

    /** Whether the page is on this phone, or null until that is known. */
    private var isSaved: Boolean? = null

    /** Sharing a link is the tap that asks for it, so a page that can open right away does. */
    private var opensByItself = false

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        setPage(R.layout.activity_express, R.string.express)
        val shared = Express.linkIn(intent.getStringExtra(Intent.EXTRA_TEXT))
        link = shared
        opensByItself = savedInstanceState == null && shared != null
        findViewById<TextView>(R.id.link).setTextOrHide(shared)
        onTap(R.id.full_page) {
            shared?.let(::openWeb)
            finish()
        }
        if (shared == null) isSaved = false else SavedPages.isSaved(this, shared) {
            isSaved = it
            refresh()
        }
    }

    override fun onStart() {
        super.onStart()
        visible = true
        refresh()
    }

    override fun onStop() {
        visible = false
        main.removeCallbacks(poll)
        super.onStop()
    }

    private fun refresh() {
        Engine.read { engine ->
            val saved = isSaved
            if (!visible || isFinishing || saved == null) return@read
            render(engine.canReachServer, saved)
            main.removeCallbacks(poll)
            main.postDelayed(poll, REFRESH_MS)
        }
    }

    private fun render(connected: Boolean, saved: Boolean) {
        val canOpen = connected || (saved && VpnState.isOn)
        val needsNotice = !saved && !prefs.expressNoticeAccepted
        if (canOpen && !needsNotice && opensByItself) return openPage()
        opensByItself = opensByItself && canOpen

        findViewById<TextView>(R.id.about).setTextOrHide(
            getString(
                when {
                    link == null -> R.string.express_no_link
                    !canOpen && saved -> R.string.express_saved_needs_on
                    !canOpen -> R.string.express_needs_boost
                    needsNotice -> R.string.express_notice
                    else -> R.string.express_ready
                },
            ),
        )
        findViewById<Button>(R.id.full_page).show(link != null)
        val (label, action) = when {
            link == null -> null to {}
            canOpen -> R.string.express_open to {
                if (needsNotice) prefs.expressNoticeAccepted = true
                openPage()
            }
            saved -> R.string.turn_on_skymux to { startActivity(Components.turnOn(this)) }
            else -> turnOnBoostLabel() to ::turnOnBoost
        }
        val go = findViewById<Button>(R.id.go)
        go.setTextOrHide(label?.let(::getString))
        go.setOnClickListener { action() }
    }

    private fun openPage() {
        openWeb(Express.address(link))
        finish()
    }

    private companion object {
        const val REFRESH_MS = 1_000L
    }
}
