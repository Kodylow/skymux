package dev.skymux.screens

import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.text.format.Formatter
import android.view.View
import android.view.ViewGroup
import dev.skymux.R
import dev.skymux.engine.EngineStatus
import dev.skymux.engine.VpnState
import dev.skymux.state.Engine
import dev.skymux.state.savedServerName
import kotlin.math.roundToInt

/** The numbers behind the main screen, for the curious and for fault finding. */
class DetailsActivity : Page() {
    private val main = Handler(Looper.getMainLooper())
    private val poll = Runnable { refresh() }
    private var visible = false

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        setPage(R.layout.activity_details, R.string.details)
        onTap(R.id.record_row) { open(RecordActivity::class.java) }
        onTap(R.id.report) { open(ReportActivity::class.java) }
        onTap(R.id.privacy) { openWeb(PRIVACY_URL) }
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
        Engine.read { status ->
            if (!visible) return@read
            show(rows(status))
            main.removeCallbacks(poll)
            main.postDelayed(poll, REFRESH_MS)
        }
    }

    /** What went wrong first, then what describes the connection now, then the counters. */
    private fun rows(s: EngineStatus?): List<Pair<Int, String>> = buildList {
        VpnState.lastError?.let { add(R.string.detail_error to it) }
        if (s != null) {
            if (!s.direct) add(R.string.detail_connections to getString(R.string.detail_of, s.healthy, s.target))
            add(
                R.string.detail_delay to
                    if (s.delayMs > 0) getString(R.string.milliseconds, s.delayMs.roundToInt()) else getString(R.string.detail_none),
            )
            add(R.string.detail_received to Formatter.formatShortFileSize(this@DetailsActivity, s.receivedBytes))
            add(R.string.detail_sent to Formatter.formatShortFileSize(this@DetailsActivity, s.sentBytes))
            if (!s.direct) savedServerName(this@DetailsActivity)?.let { add(R.string.detail_server to it) }
            add(R.string.detail_backup to number(s.backupWins))
            if (s.direct) {
                add(R.string.detail_lookups to number(s.lookupsSaved))
            } else {
                add(R.string.detail_stuck to number(s.stuckReplaced))
            }
            add(R.string.detail_opened to number(s.opened))
        }
    }

    private fun show(rows: List<Pair<Int, String>>) {
        val card = findViewById<ViewGroup>(R.id.values)
        card.show(rows.isNotEmpty())
        findViewById<View>(R.id.details_off).show(rows.isEmpty())
        // Reuse the views, so a screen reader keeps its place while the numbers change.
        while (card.childCount > rows.size) card.removeViewAt(card.childCount - 1)
        while (card.childCount < rows.size) card.addView(ValueView(this))
        rows.forEachIndexed { i, (label, value) -> (card.getChildAt(i) as ValueView).set(getString(label), value) }
    }

    private fun number(value: Long): String = "%,d".format(value)

    private companion object {
        const val REFRESH_MS = 1_000L
    }
}
