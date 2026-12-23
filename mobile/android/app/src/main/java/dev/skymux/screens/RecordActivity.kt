package dev.skymux.screens

import android.app.AlertDialog
import android.content.Intent
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.text.format.DateUtils
import android.view.View
import android.view.ViewGroup
import android.view.WindowManager
import android.widget.Button
import android.widget.ProgressBar
import android.widget.TextView
import dev.skymux.R
import dev.skymux.engine.SkyMuxBridge
import dev.skymux.state.Background
import dev.skymux.state.WifiRecorder
import dev.skymux.state.WifiRecording
import java.text.NumberFormat
import kotlin.math.max
import kotlin.math.roundToInt

/** One tap measures the Wi-Fi: delay, lost packets, speed and what the network blocks. */
class RecordActivity : Page() {
    private val main = Handler(Looper.getMainLooper())
    private val poll = Runnable { showStep() }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        setPage(R.layout.activity_record, R.string.record_wifi)
        if (savedInstanceState == null) WifiRecorder.forget()
        onTap(R.id.share) { share() }
        onTap(R.id.delete) { confirmDelete() }
    }

    override fun onStart() {
        super.onStart()
        WifiRecorder.listen(this, ::render)
    }

    override fun onStop() {
        WifiRecorder.stopListening(this)
        main.removeCallbacks(poll)
        // Android pauses apps in the background, and a paused recording would show losses that
        // never happened.
        if (!isChangingConfigurations) WifiRecorder.leave()
        super.onStop()
    }

    private fun render(state: WifiRecorder.State) {
        val recording = state == WifiRecorder.State.Recording
        val finished = state as? WifiRecorder.State.Finished
        findViewById<TextView>(R.id.intro).setTextOrHide(
            when (state) {
                WifiRecorder.State.Recording -> getString(R.string.record_keep_open)
                is WifiRecorder.State.Failed -> getString(state.message)
                is WifiRecorder.State.Finished -> verdict(state.recording)
                WifiRecorder.State.Ready -> getString(R.string.record_intro)
            },
        )
        findViewById<View>(R.id.progress).show(recording)
        findViewById<ViewGroup>(R.id.result).apply {
            show(finished != null)
            removeAllViews()
            finished?.let { rows(it.recording).forEach { (label, value) -> addView(row(getString(label), value)) } }
        }
        findViewById<Button>(R.id.run).apply {
            setText(
                when {
                    recording -> R.string.record_stop
                    finished != null -> R.string.record_again
                    else -> R.string.record_start
                },
            )
            val quiet = recording || finished != null
            setBackgroundResource(if (quiet) R.drawable.button_quiet else R.drawable.button_main)
            setTextColor(getColor(if (quiet) R.color.sky_ink else R.color.sky_on_accent))
            setOnClickListener {
                if (recording) WifiRecorder.stop() else WifiRecorder.start(this@RecordActivity)
            }
        }
        if (recording) {
            window.addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
            showStep()
        } else {
            window.clearFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
            main.removeCallbacks(poll)
        }
        showSaved(hidden = recording)
    }

    private fun showStep() {
        // The native library reports 0 until it has begun.
        val step = SkyMuxBridge.recordStep().coerceIn(1, STEPS.size)
        findViewById<TextView>(R.id.step).setTextOrHide(getString(STEPS[step - 1]))
        findViewById<ProgressBar>(R.id.step_bar).apply {
            max = STEPS.size
            progress = step
        }
        main.removeCallbacks(poll)
        main.postDelayed(poll, POLL_MS)
    }

    private fun showSaved(hidden: Boolean) {
        val app = applicationContext
        Background.execute {
            val saved = WifiRecorder.saved(app).mapNotNull(WifiRecording::parse)
            runOnUiThread {
                if (isDestroyed) return@runOnUiThread
                findViewById<View>(R.id.saved).show(saved.isNotEmpty() && !hidden)
                val card = findViewById<ViewGroup>(R.id.saved_list)
                card.removeAllViews()
                saved.take(MOST_LISTED).forEach { card.addView(row(title(it), shortResult(it))) }
            }
        }
    }

    private fun row(label: String, value: String) = ValueView(this).apply { set(label, value) }

    /** What the numbers mean for the choice this app offers. */
    private fun verdict(r: WifiRecording): String? {
        val gain = r.gainFromSeveral ?: return null
        return if (gain >= WORTH_BOOSTING) {
            getString(R.string.record_boost_helps, number(gain))
        } else {
            getString(R.string.record_boost_no_gain)
        }
    }

    private fun rows(r: WifiRecording): List<Pair<Int, String>> = listOf(
        R.string.detail_delay to delay(r),
        R.string.record_lost to loss(r),
        R.string.record_download to speed(r.downloadMbps),
        R.string.record_upload to speed(r.uploadMbps),
        R.string.record_udp to getString(if (r.udpWorks) R.string.record_works else R.string.record_blocked),
        R.string.record_blocked_ports to
            if (r.blockedPorts.isEmpty()) getString(R.string.record_none) else r.blockedPorts.joinToString(", "),
    )

    private fun title(r: WifiRecording): String {
        val time = DateUtils.formatDateTime(
            this,
            r.recordedAtMs,
            DateUtils.FORMAT_SHOW_DATE or DateUtils.FORMAT_SHOW_TIME or DateUtils.FORMAT_ABBREV_ALL,
        )
        return listOfNotNull(time, r.place).joinToString("\n")
    }

    private fun shortResult(r: WifiRecording): String =
        listOfNotNull(
            r.delayMs?.let { delay(r) },
            r.lossPercent?.let { getString(R.string.record_lost_short, loss(r)) },
            r.downloadMbps?.let(::speed),
        ).joinToString("\n")

    private fun delay(r: WifiRecording) =
        r.delayMs?.let { getString(R.string.milliseconds, it.roundToInt()) } ?: getString(R.string.record_unknown)

    private fun loss(r: WifiRecording) =
        r.lossPercent?.let { getString(R.string.record_percent, number(it)) } ?: getString(R.string.record_unknown)

    private fun speed(mbps: Double?) =
        mbps?.let { getString(R.string.record_mbps, number(it)) } ?: getString(R.string.record_unknown)

    private fun number(value: Double): String =
        NumberFormat.getInstance().apply { maximumFractionDigits = 1 }.format(value)

    private fun share() {
        val app = applicationContext
        Background.execute {
            val text = WifiRecorder.export(app)
            runOnUiThread {
                if (isDestroyed) return@runOnUiThread
                val send = Intent(Intent.ACTION_SEND)
                    .setType("text/plain")
                    .putExtra(Intent.EXTRA_SUBJECT, getString(R.string.record_subject))
                    .putExtra(Intent.EXTRA_TEXT, text)
                startActivity(Intent.createChooser(send, getString(R.string.record_subject)))
            }
        }
    }

    private fun confirmDelete() {
        AlertDialog.Builder(this)
            .setTitle(R.string.record_delete_title)
            .setPositiveButton(R.string.record_delete) { _, _ -> WifiRecorder.deleteAll(this) }
            .setNegativeButton(R.string.cancel, null)
            .show()
    }

    private companion object {
        const val POLL_MS = 300L
        const val MOST_LISTED = 10
        const val WORTH_BOOSTING = 1.5

        /** In the order of `Step` in the Rust recorder. */
        val STEPS = listOf(
            R.string.record_step_connect,
            R.string.record_step_ports,
            R.string.record_step_packets,
            R.string.record_step_download,
            R.string.record_step_download_many,
            R.string.record_step_upload,
        )
    }
}
