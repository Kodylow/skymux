package dev.skymux.screens

import android.app.AlertDialog
import android.content.ActivityNotFoundException
import android.content.ClipData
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
import android.widget.Toast
import androidx.core.content.FileProvider
import dev.skymux.R
import dev.skymux.background.Components
import dev.skymux.background.KeptWhileOn
import dev.skymux.background.PackJobs
import dev.skymux.background.PageNotifications
import dev.skymux.engine.VpnState
import dev.skymux.engine.canReachServer
import dev.skymux.state.AppPrefs
import dev.skymux.state.CredentialStore
import dev.skymux.state.Engine
import dev.skymux.state.Express
import dev.skymux.state.PackChoices
import dev.skymux.state.PackList
import dev.skymux.state.ReceivedPages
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
    private var showsPacked = false
    private var shownList: PackList? = null

    /** The page being saved, whose stories may be wanted once it is here. */
    private var isPicking = false

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        setPage(R.layout.activity_saved, R.string.express)
        onTap(R.id.update_all) { SavedPages.updateAll(this) }
        onTap(R.id.load_later) { loadLater() }
        onTap(R.id.send_pages) { choosePagesToSend() }
        onTap(R.id.receive_pages) { chooseFile() }
        onTap(R.id.packed_row) {
            showsPacked = !showsPacked
            render()
        }
        onTap(R.id.remove_packed) {
            confirm(R.string.remove_packed, R.string.remove_packed_text, R.string.remove) {
                SavedPages.removePacked(this, ::arrangeJobs)
            }
        }
        if (savedInstanceState == null) {
            SavedPages.forgetResult()
            SavedPages.forgetSent(this)
        }
        val file = intent.data.takeIf { intent.action == Intent.ACTION_VIEW }
        // Any app can send a file here, so the person decides.
        if (file != null && savedInstanceState == null) {
            AlertDialog.Builder(this)
                .setTitle(R.string.receive_pages)
                .setMessage(R.string.receive_pages_text)
                .setNegativeButton(R.string.cancel, null)
                .setPositiveButton(R.string.receive_add) { _, _ -> SavedPages.receive(this, file) }
                .show()
        }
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
        PageNotifications.cancel(this)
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
        isPicking = true
        SavedPages.save(this, wanted)
    }

    private fun loadLater() {
        val wanted = link ?: return
        link = null
        SavedPages.loadLater(this, wanted, onChanged = ::arrangeJobs)
    }

    /** One page or all of them, then Android's own list with Quick Share and the rest. */
    private fun choosePagesToSend() {
        val pages = SavedPages.pages.orEmpty().filter { !it.isPacked }
        if (pages.size < 2) return send(pages.firstOrNull())
        val names = listOf(getString(R.string.send_all)) + pages.map { it.title }
        AlertDialog.Builder(this)
            .setTitle(R.string.send_pages)
            .setItems(names.toTypedArray()) { _, chosen -> send(pages.getOrNull(chosen - 1)) }
            .setNegativeButton(R.string.cancel, null)
            .show()
    }

    private fun send(page: SavedPage?) = SavedPages.send(this, page) { file ->
        if (!visible) return@send
        val uri = FileProvider.getUriForFile(this, "$packageName.sent", file)
        val send = Intent(Intent.ACTION_SEND)
            .setType(PAGES_TYPE)
            .putExtra(Intent.EXTRA_STREAM, uri)
            .addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
        // The chooser passes the permission on only for what is in the clip.
        send.clipData = ClipData.newRawUri(null, uri)
        startActivity(Intent.createChooser(send, getString(R.string.send_pages)))
    }

    private fun chooseFile() {
        // Not by type: a file that came over AirDrop or a cable often has none.
        val choose = Intent(Intent.ACTION_OPEN_DOCUMENT).addCategory(Intent.CATEGORY_OPENABLE).setType("*/*")
        try {
            @Suppress("DEPRECATION")
            startActivityForResult(choose, REQUEST_FILE)
        } catch (_: ActivityNotFoundException) {
            Toast.makeText(this, R.string.no_file_picker, Toast.LENGTH_LONG).show()
        }
    }

    @Deprecated("The replacement needs AndroidX's activity library")
    override fun onActivityResult(requestCode: Int, resultCode: Int, data: Intent?) {
        val file = data?.data
        if (requestCode == REQUEST_FILE && resultCode == RESULT_OK && file != null) SavedPages.receive(this, file)
    }

    private fun arrangeJobs(list: PackList) = PackJobs.arrange(this, list, soon = true)

    private fun render() {
        val state = SavedPages.state
        val pages = SavedPages.pages
        showResult(state)
        if (isPicking && !SavedPages.isBusy) {
            isPicking = false
            if (state == SavedPages.State.Saved) SavedPages.packSoon(this, ::arrangeJobs)
        }
        findViewById<TextView>(R.id.link).setTextOrHide(link)
        findViewById<TextView>(R.id.about).setTextOrHide(
            when {
                state == SavedPages.State.Saving -> getString(R.string.saving)
                state == SavedPages.State.Receiving -> getString(R.string.receiving)
                state is SavedPages.State.Updating -> getString(R.string.updating, state.done, state.total)
                !connected && link != null -> getString(R.string.save_needs_boost)
                connected && !prefs.expressNoticeAccepted -> getString(R.string.express_notice)
                !connected -> getString(R.string.express_needs_boost)
                else -> getString(R.string.express_ready)
            },
        )
        showMainButton(!pages.isNullOrEmpty())

        val hasAsked = pages.orEmpty().any { !it.isPacked && !it.isKept }
        findViewById<View>(R.id.saved_title).show(pages != null)
        findViewById<View>(R.id.saved_help).show(pages != null && !hasAsked)
        findViewById<View>(R.id.update_all).show(connected && !pages.isNullOrEmpty() && !SavedPages.isBusy)
        findViewById<View>(R.id.send_pages).show(hasAsked && !SavedPages.isBusy)
        findViewById<View>(R.id.receive_pages).show(pages != null && !SavedPages.isBusy)
        if (pages != null && pages != shownPages) {
            shownPages = pages
            val (packed, others) = pages.partition { it.isPacked }
            val (kept, asked) = others.partition { it.isKept }
            showPages(R.id.saved_pages, asked)
            showPages(R.id.kept_pages, kept)
            findViewById<View>(R.id.kept_title).show(kept.isNotEmpty())
            findViewById<View>(R.id.kept_help).show(kept.isNotEmpty())
            showPages(R.id.packed_pages, packed)
        }
        showPacking(pages.orEmpty().filter { it.isPacked })
        // Turning on Boost is quicker, but there may be nothing to connect to.
        findViewById<View>(R.id.load_later).show(!connected && link != null && CredentialStore(this).hasRelay())
    }

    private fun showPacking(packed: List<SavedPage>) {
        val list = SavedPages.packList
        val canPack = list != null && (list.choices.isOn || CredentialStore(this).hasRelay())
        findViewById<View>(R.id.packing).show(canPack)
        findViewById<View>(R.id.packed).show(packed.isNotEmpty())
        findViewById<RowView>(R.id.packed_row).summary = resources.getQuantityString(
            R.plurals.packed_summary, packed.size, packed.size, size(packed.sumOf { it.bytes }),
        )
        findViewById<View>(R.id.packed_pages).show(showsPacked)
        findViewById<View>(R.id.remove_packed).show(showsPacked)
        if (list == null || list == shownList) return
        shownList = list
        if (list.arrived.isNotEmpty()) SavedPages.allSeen(this)

        toggle(R.id.next_row, R.id.next_switch, prefs.loadsNextPages) {
            prefs.loadsNextPages = it
            KeptWhileOn.chooseNextPages(this)
        }
        val choices = list.choices
        toggle(R.id.pack_row, R.id.pack_switch, choices.isOn) { choose(choices.copy(isOn = it)) }
        toggle(R.id.links_row, R.id.links_switch, choices.links) { choose(choices.copy(links = it)) }
        toggle(R.id.sites_row, R.id.sites_switch, choices.sites) { choose(choices.copy(sites = it)) }
        toggle(R.id.mobile_row, R.id.mobile_switch, choices.mobileData) { choose(choices.copy(mobileData = it)) }
        findViewById<View>(R.id.pack_choices).show(choices.isOn)
        findViewById<TextView>(R.id.pack_state).setTextOrHide(
            when {
                !choices.isOn -> null
                list.problem != null -> getString(R.string.pack_stopped, list.problem)
                list.packedAtMs == 0L -> getString(R.string.pack_waiting)
                else -> getString(
                    R.string.pack_done, DateUtils.getRelativeTimeSpanString(list.packedAtMs), size(list.bytes),
                )
            },
        )
        showLater(list)
    }

    private fun choose(choices: PackChoices) = SavedPages.choose(this, choices, ::arrangeJobs)

    private fun showLater(packList: PackList) {
        val later = packList.later
        val choices = packList.choices
        findViewById<View>(R.id.keep_choices).show(later.any { it.isKept } || prefs.keepsFailedPages)
        toggle(R.id.keep_always_row, R.id.keep_always_switch, prefs.keepsFailedPages) { prefs.keepsFailedPages = it }
        toggle(R.id.kept_mobile_row, R.id.kept_mobile_switch, choices.keptOnMobileData) {
            choose(choices.copy(keptOnMobileData = it))
        }
        findViewById<View>(R.id.later_title).show(later.isNotEmpty())
        val list = findViewById<ViewGroup>(R.id.later_pages)
        list.show(later.isNotEmpty())
        list.removeAllViews()
        later.forEach { page ->
            val row = layoutInflater.inflate(R.layout.saved_page_row, list, false) as RowView
            row.setTitle(page.url)
            val waitsForWifi = page.isKept && !choices.keptOnMobileData
            row.summary = page.problem
                ?: getString(if (waitsForWifi) R.string.kept_waiting_wifi else R.string.later_waiting)
            row.isClickable = false
            row.findViewById<ImageButton>(R.id.remove_page).apply {
                contentDescription = getString(R.string.remove_page, page.url)
                setOnClickListener { SavedPages.forgetLater(this@SavedPagesActivity, page, ::arrangeJobs) }
            }
            list.addView(row)
        }
    }

    private fun size(bytes: Long): String = Formatter.formatShortFileSize(this, bytes).replace(' ', '\u00A0')

    private fun showResult(state: SavedPages.State) {
        val problem = (state as? SavedPages.State.NotSaved)?.problem
        val message = findViewById<TextView>(R.id.message)
        message.setBackgroundResource(if (problem != null) R.drawable.message_failed else R.drawable.message)
        message.compoundDrawableTintList = getColorStateList(if (problem != null) R.color.sky_danger else R.color.sky_caution)
        message.setTextOrHide(
            when {
                problem != null -> getString(problem.text)
                state == SavedPages.State.NotReceived -> getString(R.string.not_received)
                state == SavedPages.State.NotSent -> getString(R.string.not_sent)
                state is SavedPages.State.Updated && state.failed > 0 ->
                    getString(R.string.updated_some, state.total - state.failed, state.total)
                else -> null
            },
        )
        findViewById<TextView>(R.id.done).setTextOrHide(
            when (state) {
                SavedPages.State.Saved -> getString(R.string.saved)
                is SavedPages.State.Updated -> if (state.failed == 0) getString(R.string.updated_all) else null
                is SavedPages.State.Received -> describe(state.pages)
                else -> null
            },
        )
    }

    private fun describe(received: ReceivedPages): String {
        val parts = listOf(
            R.plurals.received_added to received.added,
            R.plurals.received_had to received.had,
            R.plurals.received_left_out to received.leftOut,
        )
        return parts.filter { (text, count) -> count > 0 || text == R.plurals.received_added }
            .joinToString(" ") { (text, count) -> resources.getQuantityString(text, count, count) }
    }

    private fun showMainButton(hasPages: Boolean) {
        val failed = SavedPages.state as? SavedPages.State.NotSaved
        val (label, action) = when {
            SavedPages.isBusy -> null to {}
            connected && failed != null && failed.problem.canRetry ->
                R.string.state_failed_action to { SavedPages.save(this, failed.link) }
            connected -> (if (link != null) R.string.save_share else R.string.express_enter_address) to ::useServer
            // Saved pages open without it.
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

    private fun showPages(id: Int, pages: List<SavedPage>) {
        val list = findViewById<ViewGroup>(id)
        list.show(pages.isNotEmpty())
        list.removeAllViews()
        pages.forEach { page ->
            val row = layoutInflater.inflate(R.layout.saved_page_row, list, false) as RowView
            row.setTitle(page.title)
            row.summary = getString(
                if (page.isUnchecked) R.string.unchecked_page_summary else R.string.saved_page_summary,
                page.site,
                DateUtils.getRelativeTimeSpanString(page.savedAtMs),
                size(page.bytes),
            )
            row.setOnClickListener {
                if (VpnState.isOn) openWeb(Express.address(page.url)) else showSaved(page.url)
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
        const val REQUEST_FILE = 1
        const val PAGES_TYPE = "application/vnd.skymux.pages"
    }
}
