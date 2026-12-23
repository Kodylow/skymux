package dev.skymux

import android.content.Context
import android.content.Intent
import android.hardware.Sensor
import android.hardware.SensorEvent
import android.hardware.SensorEventListener
import android.hardware.SensorManager
import android.os.Bundle
import android.view.View
import android.widget.Button
import android.widget.EditText
import android.widget.TextView
import org.json.JSONException
import org.json.JSONObject
import java.io.IOException
import java.net.HttpURLConnection
import java.net.URL
import kotlin.math.sqrt

internal object ProblemReport : LongTask<ProblemReport.State>(State.Writing) {
    sealed interface State {
        data object Writing : State
        data object Sending : State
        data object Failed : State
        data class Sent(val reference: String) : State
    }

    private const val TIMEOUT_MS = 15_000

    /** Reports always go to SkyMux, because the owner of a private server can't act on them. */
    private const val URL_TO = "https://${SkyMuxServer.HOST}/debug/report"

    fun reset() {
        if (state != State.Sending) set(State.Writing)
    }

    /** Reads the system log, so call it away from the main thread. */
    fun build(context: Context, note: String?): JSONObject {
        val store = CredentialStore(context)
        return AppLogBuffer.collectAnonymizedReport(
            context = context,
            appVersion = BuildConfig.VERSION_NAME,
            mode = store.getMode(),
            hasRelay = store.hasRelay(),
            vpnState = SkyMuxVpnService.currentState.name,
            lastError = SkyMuxVpnService.lastServiceError,
            flightContext = CurrentFlight.flight,
            userNote = note,
        )
    }

    fun send(context: Context, note: String) {
        if (state == State.Sending) return
        val app = context.applicationContext
        run(during = State.Sending) {
            try {
                State.Sent(post(build(app, note))).also { AppLogBuffer.clearLastCrash(app) }
            } catch (e: IOException) {
                AppLogBuffer.log("REPORT", "Sending failed: $e")
                State.Failed
            } catch (_: JSONException) {
                State.Failed
            }
        }
    }

    private fun post(report: JSONObject): String {
        val connection = (URL(URL_TO).openConnection() as HttpURLConnection).apply {
            requestMethod = "POST"
            connectTimeout = TIMEOUT_MS
            readTimeout = TIMEOUT_MS
            instanceFollowRedirects = false
            doOutput = true
            setRequestProperty("Content-Type", "application/json")
        }
        try {
            connection.outputStream.use { it.write(report.toString().toByteArray()) }
            if (connection.responseCode !in 200..299) throw IOException("HTTP ${connection.responseCode}")
            return JSONObject(connection.inputStream.bufferedReader().use { it.readText() }).getString("report_id")
        } finally {
            connection.disconnect()
        }
    }
}

class ReportActivity : Page() {
    private var previewShown = false

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        setPage(R.layout.activity_report, R.string.report_problem)
        if (savedInstanceState == null) ProblemReport.reset()
        onTap(R.id.send) { ProblemReport.send(this, note()) }
        onTap(R.id.share) { share() }
        onTap(R.id.preview_toggle) { showPreview(!previewShown) }
        showPreview(savedInstanceState?.getBoolean(KEY_PREVIEW) ?: false)
    }

    override fun onSaveInstanceState(outState: Bundle) {
        super.onSaveInstanceState(outState)
        outState.putBoolean(KEY_PREVIEW, previewShown)
    }

    override fun onStart() {
        super.onStart()
        ProblemReport.listen(this, ::render)
    }

    override fun onStop() {
        ProblemReport.stopListening(this)
        super.onStop()
    }

    private fun note() = findViewById<EditText>(R.id.note).text.toString()

    private fun render(state: ProblemReport.State) {
        val sent = state as? ProblemReport.State.Sent
        findViewById<View>(R.id.form).show(sent == null)
        findViewById<View>(R.id.share).show(sent == null)
        findViewById<TextView>(R.id.sent).setTextOrHide(
            sent?.let { getString(R.string.report_sent) + "\n" + getString(R.string.report_sent_text, it.reference) },
        )
        findViewById<Button>(R.id.send).apply {
            show(sent == null)
            setText(if (state == ProblemReport.State.Sending) R.string.report_sending else R.string.report_send)
        }
        findViewById<TextView>(R.id.message).apply {
            setBackgroundResource(R.drawable.message_failed)
            compoundDrawableTintList = getColorStateList(R.color.sky_danger)
            setTextOrHide(if (state == ProblemReport.State.Failed) getString(R.string.report_failed) else null)
        }
    }

    private fun showPreview(shown: Boolean) {
        previewShown = shown
        findViewById<Button>(R.id.preview_toggle).setText(if (shown) R.string.report_hide else R.string.report_show)
        val preview = findViewById<TextView>(R.id.preview)
        preview.show(shown)
        if (shown) withReport { preview.text = it }
    }

    private fun share() = withReport { report ->
        val send = Intent(Intent.ACTION_SEND)
            .setType("text/plain")
            .putExtra(Intent.EXTRA_SUBJECT, getString(R.string.report_subject))
            .putExtra(Intent.EXTRA_TEXT, report)
        startActivity(Intent.createChooser(send, getString(R.string.report_subject)))
    }

    private fun withReport(use: (String) -> Unit) {
        val note = note()
        val app = applicationContext
        Background.execute {
            val report = ProblemReport.build(app, note).toString(2)
            runOnUiThread { if (!isDestroyed) use(report) }
        }
    }

    private companion object {
        const val KEY_PREVIEW = "preview"
    }
}

/** Calls [onShake] when the phone is shaken hard twice in a row. */
internal class ShakeDetector(context: Context, private val onShake: () -> Unit) : SensorEventListener {
    private val sensors = context.getSystemService(SensorManager::class.java)
    private var lastJolt = 0L
    private var jolts = 0

    fun start() {
        val sensor = sensors.getDefaultSensor(Sensor.TYPE_ACCELEROMETER) ?: return
        sensors.registerListener(this, sensor, SensorManager.SENSOR_DELAY_UI)
    }

    fun stop() = sensors.unregisterListener(this)

    override fun onAccuracyChanged(sensor: Sensor?, accuracy: Int) = Unit

    override fun onSensorChanged(event: SensorEvent) {
        val (x, y, z) = event.values
        if (sqrt(x * x + y * y + z * z) < JOLT_G * SensorManager.GRAVITY_EARTH) return
        val now = event.timestamp / NANOS_PER_MS
        jolts = if (now - lastJolt > WINDOW_MS) 1 else jolts + 1
        lastJolt = now
        if (jolts >= JOLTS_NEEDED) {
            jolts = 0
            onShake()
        }
    }

    private companion object {
        const val JOLT_G = 2.35f
        const val WINDOW_MS = 900L
        const val JOLTS_NEEDED = 2
        const val NANOS_PER_MS = 1_000_000L
    }
}
