package dev.skymux.screens

import android.content.Intent
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.text.format.DateUtils
import android.text.format.Formatter
import android.view.View
import android.view.ViewGroup
import android.widget.Button
import android.widget.ImageButton
import android.widget.TextView
import dev.skymux.R
import dev.skymux.background.Components
import dev.skymux.engine.VpnState
import dev.skymux.engine.canReachServer
import dev.skymux.state.AppPrefs
import dev.skymux.state.Engine
import dev.skymux.state.Express
import dev.skymux.state.SavedPage
import dev.skymux.state.SavedPages

/**
 * Express pages: a way to type an address, and the pages saved for the flight. It is also what
 * "Save for the flight" opens when a link is shared.
 */
class SavedPagesActivity : Page() {
    private val main = Handler(Looper.getMainLooper())
    private val poll = Runnable { refresh() }
    private val prefs by lazy { AppPrefs(this) }
    private var visible = false
    private var connected = false

    /** A shared link that still has to be saved. */
    private var link: String? = null
    private var shownPages: List<SavedPage>? = null

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        setPage(R.layout.activity_saved, R.string.express)
        onTap(R.id.update_all) { SavedPages.updateAll(this) }
        if (savedInstanceState == null) SavedPages.forgetResult()
        val isShare = intent.action == Intent.ACTION_SEND
        link = when {
            savedInstanceState != null -> savedInstanceState.getString(KEY_LINK)
            isShare -> Express.linkIn(intent.getStringExtra(Intent.EXTRA_TEXT))
            else -> null
        }
        findViewById<View>(R.id.no_link).show(isShare && savedInstanceState == null && link == null)
    }

    override fun onSaveInstanceState(outState: Bundle) {
        super.onSaveInstanceState(outState)
        outState.putString(KEY_LINK, link)
    }

    override fun onStart() {
        super.onStart()
        visible = true
        SavedPages.load(this)
        SavedPages.listen(this) { render() }
        refresh()
    }

    override fun onStop() {
        visible = false
        main.removeCallbacks(poll)
        SavedPages.stopListening(this)
        super.onStop()
    }

    private fun refresh() {
        Engine.read { engine ->
            if (!visible) return@read
            connected = engine.canReachServer
            // Sharing the link was the tap that asked for this.
            if (connected && prefs.expressNoticeAccepted) saveLink()
            render()
            main.removeCallbacks(poll)
            main.postDelayed(poll, REFRESH_MS)
        }
    }

    private fun saveLink() {
        val wanted = link ?: return
        if (SavedPages.isBusy) return
        link = null
        SavedPages.save(this, wanted)
    }

    private fun render() {
        val state = SavedPages.state
        val pages = SavedPages.pages
        showResult(state)
        findViewById<TextView>(R.id.link).setTextOrHide(link)
        findViewById<TextView>(R.id.about).setTextOrHide(
            when {
                state == SavedPages.State.Saving -> getString(R.string.saving)
                state is SavedPages.State.Updating -> getString(R.string.updating, state.done, state.total)
                !connected && link != null -> getString(R.string.save_needs_boost)
                connected && !prefs.expressNoticeAccepted -> getString(R.string.express_notice)
                !VpnState.isOn && !pages.isNullOrEmpty() -> getString(R.string.saved_needs_on)
                !connected -> getString(R.string.express_needs_boost)
                else -> getString(R.string.express_ready)
            },
        )
        showMainButton(!pages.isNullOrEmpty())

        findViewById<View>(R.id.saved_title).show(pages != null)
        findViewById<View>(R.id.saved_help).show(pages != null && pages.isEmpty())
        findViewById<View>(R.id.update_all).show(connected && !pages.isNullOrEmpty() && !SavedPages.isBusy)
        if (pages != null && pages != shownPages) showPages(pages)
    }

    private fun showResult(state: SavedPages.State) {
        val problem = (state as? SavedPages.State.NotSaved)?.problem
        val message = findViewById<TextView>(R.id.message)
        message.setBackgroundResource(if (problem != null) R.drawable.message_failed else R.drawable.message)
        message.compoundDrawableTintList = getColorStateList(if (problem != null) R.color.sky_danger else R.color.sky_caution)
        message.setTextOrHide(
            when {
                problem != null -> getString(problem.text)
                state is SavedPages.State.Updated && state.failed > 0 ->
                    getString(R.string.updated_some, state.total - state.failed, state.total)
                else -> null
            },
        )
        findViewById<TextView>(R.id.done).setTextOrHide(
            when (state) {
                SavedPages.State.Saved -> getString(R.string.saved)
                is SavedPages.State.Updated -> if (state.failed == 0) getString(R.string.updated_all) else null
                else -> null
            },
        )
    }

    private fun showMainButton(hasPages: Boolean) {
        val failed = SavedPages.state as? SavedPages.State.NotSaved
        val (label, action) = when {
            SavedPages.isBusy -> null to {}
            connected && failed != null && failed.problem.canRetry ->
                R.string.state_failed_action to { SavedPages.save(this, failed.link) }
            connected -> (if (link != null) R.string.save_share else R.string.express_enter_address) to ::useServer
            // Saved pages open in either mode, so nobody needs Boost just for them.
            link == null && hasPages && !VpnState.isOn ->
                R.string.turn_on_skymux to { startActivity(Components.turnOn(this)) }
            link == null && hasPages -> null to {}
            else -> turnOnBoostLabel() to ::turnOnBoost
        }
        val button = findViewById<Button>(R.id.go)
        button.setTextOrHide(label?.let(::getString))
        button.setOnClickListener { action() }
    }

    private fun useServer() {
        prefs.expressNoticeAccepted = true
        if (link != null) saveLink() else openWeb(Express.address(null))
    }

    private fun showPages(pages: List<SavedPage>) {
        shownPages = pages
        val list = findViewById<ViewGroup>(R.id.saved_pages)
        list.show(pages.isNotEmpty())
        list.removeAllViews()
        pages.forEach { page ->
            val row = layoutInflater.inflate(R.layout.saved_page_row, list, false) as RowView
            row.setTitle(page.title)
            row.summary = getString(
                R.string.saved_page_summary,
                page.site,
                DateUtils.getRelativeTimeSpanString(page.savedAtMs),
                Formatter.formatShortFileSize(this, page.bytes).replace(' ', '\u00A0'),
            )
            row.setOnClickListener {
                if (VpnState.isOn) openWeb(Express.address(page.url)) else startActivity(Components.turnOn(this))
            }
            row.findViewById<ImageButton>(R.id.remove_page).apply {
                contentDescription = getString(R.string.remove_page, page.title)
                setOnClickListener {
                    confirm(R.string.remove_page_title, R.string.remove_page_text, R.string.remove) {
                        SavedPages.remove(this@SavedPagesActivity, page)
                    }
                }
            }
            list.addView(row)
        }
    }

    private companion object {
        const val KEY_LINK = "link"
        const val REFRESH_MS = 1_000L
    }
}
