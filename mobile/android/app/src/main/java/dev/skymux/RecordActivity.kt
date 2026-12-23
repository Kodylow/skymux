package dev.skymux

import android.app.AlertDialog
import android.content.Context
import android.content.Intent
import android.net.ConnectivityManager
import android.net.NetworkCapabilities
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
import org.json.JSONArray
import org.json.JSONException
import org.json.JSONObject
import java.io.File
import java.text.NumberFormat
import kotlin.math.roundToInt

/** The main numbers of one saved recording. The rest stays in its file. */
internal data class WifiRecording(
    val recordedAtMs: Long,
    val place: String?,
    val delayMs: Double?,
    val lossPercent: Double?,
    val downloadMbps: Double?,
    val uploadMbps: Double?,
    val udpWorks: Boolean,
    val blockedPorts: List<Int>,
) {
    companion object {
        /** Null if [json] isn't a recording. */
        fun parse(json: JSONObject): WifiRecording? = try {
            val summary = json.getJSONObject("summary")
            val context = json.optJSONObject("context")
            val blocked = summary.getJSONArray("ports_blocked")
            WifiRecording(
                recordedAtMs = json.getLong("recorded_at") * 1000,
                place = context?.text("airline") ?: context?.text("provider"),
                delayMs = summary.number("delay_ms"),
                lossPercent = summary.number("loss_percent"),
                downloadMbps = summary.number("download_mbps"),
                uploadMbps = summary.number("upload_mbps"),
                udpWorks = summary.getBoolean("udp_works"),
                blockedPorts = List(blocked.length(), blocked::getInt),
            )
        } catch (_: JSONException) {
            null
        }

        private fun JSONObject.number(key: String): Double? = if (isNull(key)) null else getDouble(key)

        private fun JSONObject.text(key: String): String? = if (isNull(key)) null else getString(key)
    }
}

/** What the native library's answer means; its codes are listed at `skymux_record_wifi` in skymux.h. */
internal fun readRecorderAnswer(answer: JSONObject): WifiRecorder.State {
    val recording = answer.optJSONObject("record")?.let(WifiRecording::parse)
    if (recording != null) return WifiRecorder.State.Finished(recording)
    return when (answer.optString("error")) {
        "stopped" -> WifiRecorder.State.Ready
        "sign_in" -> WifiRecorder.State.Failed(R.string.record_no_wifi)
        "offline" -> WifiRecorder.State.Failed(R.string.record_offline)
        "storage" -> WifiRecorder.State.Failed(R.string.record_storage)
        else -> WifiRecorder.State.Failed(R.string.record_failed)
    }
}

/** Records the Wi-Fi with the native library, and keeps the recordings on this phone. */
internal object WifiRecorder : LongTask<WifiRecorder.State>(State.Ready) {
    sealed interface State {
        data object Ready : State
        data object Recording : State
        data class Failed(val message: Int) : State
        data class Finished(val recording: WifiRecording) : State
    }

    /** As many as fit in what Android lets apps share as text. */
    private const val MOST_SHARED = 20

    fun start(context: Context) {
        if (state == State.Recording) return
        val app = context.applicationContext
        if (!isOnWifi(app)) return set(State.Failed(R.string.record_no_wifi))
        run(during = State.Recording) {
            try {
                val answer = SkyMuxBridge.recordWifi(folder(app).path, details().toString())
                if (answer == null) AppLogBuffer.log("RECORD", "Failed: ${SkyMuxBridge.lastError()}")
                readRecorderAnswer(JSONObject(answer ?: "{}"))
            } catch (e: LinkageError) {
                AppLogBuffer.log("RECORD", "Native engine is missing: $e")
                State.Failed(R.string.record_failed)
            }
        }
    }

    fun stop() {
        if (state == State.Recording) SkyMuxBridge.stopRecording()
    }

    /** An old result is in the list below; it says nothing about the Wi-Fi the phone is on now. */
    fun forget() {
        if (state != State.Recording) set(State.Ready)
    }

    /** Saved recordings, newest first. */
    fun saved(context: Context): List<JSONObject> =
        folder(context).listFiles { file -> file.extension == "json" }.orEmpty()
            .sortedByDescending { it.name }
            .mapNotNull { file ->
                try {
                    JSONObject(file.readText())
                } catch (_: JSONException) {
                    null
                }
            }

    fun export(context: Context): String = JSONArray(saved(context).take(MOST_SHARED)).toString()

    fun deleteAll(context: Context) {
        folder(context).deleteRecursively()
        forget()
    }

    private fun folder(context: Context) = File(context.filesDir, "wifi-records")

    /** What the recording can't measure. No flight number, because recordings are made to be shared. */
    private fun details() = JSONObject()
        .put("airline", CurrentFlight.flight?.airline ?: JSONObject.NULL)
        .put("provider", CurrentFlight.flight?.let { it.provider ?: it.rawOrg } ?: JSONObject.NULL)
        .put("skymux_on", FlightAssist.isOn())

    private fun isOnWifi(context: Context): Boolean {
        val connectivity = context.getSystemService(ConnectivityManager::class.java)
        val network = connectivity.getNetworkCapabilities(connectivity.activeNetwork)
        return network?.hasTransport(NetworkCapabilities.TRANSPORT_WIFI) == true
    }
}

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
        if (!isChangingConfigurations) WifiRecorder.stop()
        super.onStop()
    }

    private fun render(state: WifiRecorder.State) {
        val recording = state == WifiRecorder.State.Recording
        val finished = state as? WifiRecorder.State.Finished
        findViewById<TextView>(R.id.intro).setTextOrHide(
            when (state) {
                WifiRecorder.State.Recording -> getString(R.string.record_keep_open)
                is WifiRecorder.State.Failed -> getString(state.message)
                is WifiRecorder.State.Finished -> null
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
