package dev.skymux

import android.app.Activity
import android.app.AlertDialog
import android.content.ClipData
import android.content.ClipboardManager
import android.content.Context
import android.graphics.Color
import android.graphics.Typeface
import android.hardware.Sensor
import android.hardware.SensorEvent
import android.hardware.SensorEventListener
import android.hardware.SensorManager
import android.os.Handler
import android.os.Looper
import android.text.InputType
import android.view.ViewGroup
import android.widget.EditText
import android.widget.LinearLayout
import android.widget.ScrollView
import android.widget.TextView
import android.widget.Toast
import org.json.JSONObject
import java.io.OutputStreamWriter
import java.net.HttpURLConnection
import java.net.URL
import java.util.concurrent.ExecutorService
import kotlin.math.sqrt

/**
 * Zero-permission accelerometer shake detector + confirmation dialog for sending
 * anonymized SkyMux bug reports to the relay's `/debug/report` endpoint.
 */
class ShakeBugReporter(
    private val activity: Activity,
    private val io: ExecutorService,
    private val relayHostProvider: () -> String,
    private val payloadProvider: (userNote: String?) -> JSONObject,
) : SensorEventListener {

    private val sensorManager = activity.getSystemService(Context.SENSOR_SERVICE) as? SensorManager
    private val accelerometer = sensorManager?.getDefaultSensor(Sensor.TYPE_ACCELEROMETER)
    private val mainHandler = Handler(Looper.getMainLooper())

    private var lastShakeTimeMs = 0L
    private var shakeCount = 0
    private var lastDialogTimeMs = 0L
    private var dialogOpen = false

    fun register() {
        val accel = accelerometer ?: return
        sensorManager?.registerListener(this, accel, SensorManager.SENSOR_DELAY_UI)
    }

    fun unregister() {
        sensorManager?.unregisterListener(this)
    }

    override fun onAccuracyChanged(sensor: Sensor?, accuracy: Int) {}

    override fun onSensorChanged(event: SensorEvent?) {
        if (event == null || dialogOpen) return
        val gX = event.values[0] / SensorManager.GRAVITY_EARTH
        val gY = event.values[1] / SensorManager.GRAVITY_EARTH
        val gZ = event.values[2] / SensorManager.GRAVITY_EARTH
        val gForce = sqrt((gX * gX + gY * gY + gZ * gZ).toDouble())

        if (gForce < SHAKE_THRESHOLD_G) return

        val now = System.currentTimeMillis()
        if (now - lastDialogTimeMs < DIALOG_COOLDOWN_MS) return

        if (now - lastShakeTimeMs > SHAKE_WINDOW_MS) {
            shakeCount = 0
        }
        lastShakeTimeMs = now
        shakeCount += 1

        if (shakeCount >= REQUIRED_SHAKES) {
            shakeCount = 0
            lastDialogTimeMs = now
            mainHandler.post { showReportDialog(triggeredByShake = true) }
        }
    }

    fun showReportDialog(triggeredByShake: Boolean = false) {
        if (dialogOpen || activity.isFinishing) return
        dialogOpen = true

        val previewPayload = payloadProvider(null)
        val density = activity.resources.displayMetrics.density
        fun dp(v: Int) = (v * density).toInt()

        val container = LinearLayout(activity).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(dp(20), dp(14), dp(20), dp(6))
        }

        val infoText = TextView(activity).apply {
            text = "Send an anonymized error report so we can fix this fast. Tokens, IP addresses, relay names, and emails are stripped. Your device model and airline are included."
            textSize = 13f
            setTextColor(Color.parseColor("#CBD5E1"))
            setPadding(0, 0, 0, dp(10))
        }
        container.addView(infoText)

        val noteInput = EditText(activity).apply {
            hint = "Optional: what happened? (e.g. 'hung on Connecting')"
            setTextColor(Color.WHITE)
            setHintTextColor(Color.parseColor("#64748B"))
            textSize = 13f
            inputType = InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_FLAG_CAP_SENTENCES
            setPadding(dp(10), dp(10), dp(10), dp(10))
            setBackgroundColor(Color.parseColor("#0F172A"))
        }
        container.addView(noteInput)

        val previewScroll = ScrollView(activity).apply {
            layoutParams = LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT,
                dp(150),
            ).apply { topMargin = dp(10) }
            setBackgroundColor(Color.parseColor("#090D16"))
        }
        val previewText = TextView(activity).apply {
            text = previewPayload.toString(2).take(2500)
            typeface = Typeface.MONOSPACE
            textSize = 10f
            setTextColor(Color.parseColor("#93C5FD"))
            setPadding(dp(8), dp(8), dp(8), dp(8))
        }
        previewScroll.addView(previewText)
        container.addView(previewScroll)

        val title = if (triggeredByShake) "Shake Detected — Report Bug?" else "Send Anonymized Bug Report"
        val dialog = AlertDialog.Builder(activity, android.R.style.Theme_DeviceDefault_Dialog_Alert)
            .setTitle(title)
            .setView(container)
            .setPositiveButton("Send Report") { _, _ ->
                val note = noteInput.text?.toString()
                val finalPayload = payloadProvider(note)
                sendReportAsync(finalPayload)
            }
            .setNeutralButton("Copy Logs") { _, _ ->
                val finalPayload = payloadProvider(noteInput.text?.toString())
                copyToClipboard("SkyMux Bug Report", finalPayload.toString(2))
                Toast.makeText(activity, "Anonymized logs copied", Toast.LENGTH_SHORT).show()
            }
            .setNegativeButton("Cancel", null)
            .setOnDismissListener { dialogOpen = false }
            .create()

        dialog.show()
    }

    private fun sendReportAsync(payload: JSONObject) {
        val host = relayHostProvider().ifBlank { "skymux.replit.app" }
        Toast.makeText(activity, "Sending anonymized bug report...", Toast.LENGTH_SHORT).show()
        io.execute {
            try {
                val url = URL("https://$host/debug/report")
                val conn = (url.openConnection() as HttpURLConnection).apply {
                    requestMethod = "POST"
                    connectTimeout = 10_000
                    readTimeout = 10_000
                    doOutput = true
                    setRequestProperty("Content-Type", "application/json")
                }
                OutputStreamWriter(conn.outputStream, Charsets.UTF_8).use {
                    it.write(payload.toString())
                }
                val code = conn.responseCode
                val stream = if (code in 200..299) conn.inputStream else conn.errorStream
                val respText = stream?.bufferedReader(Charsets.UTF_8)?.use { it.readText() }.orEmpty()
                conn.disconnect()

                if (code !in 200..299) {
                    throw IllegalStateException("HTTP $code: $respText")
                }
                val reportId = try {
                    JSONObject(respText).optString("report_id", "SENT")
                } catch (_: Throwable) {
                    "SENT"
                }
                AppLogBuffer.clearLastCrash(activity)
                mainHandler.post {
                    copyToClipboard("SkyMux Report ID", reportId)
                    Toast.makeText(
                        activity,
                        "Report sent ($reportId copied to clipboard)",
                        Toast.LENGTH_LONG,
                    ).show()
                }
            } catch (t: Throwable) {
                mainHandler.post {
                    copyToClipboard("SkyMux Bug Report", payload.toString(2))
                    Toast.makeText(
                        activity,
                        "Upload failed (${t.message}); anonymized logs copied to clipboard",
                        Toast.LENGTH_LONG,
                    ).show()
                }
            }
        }
    }

    private fun copyToClipboard(label: String, text: String) {
        val cm = activity.getSystemService(ClipboardManager::class.java) ?: return
        cm.setPrimaryClip(ClipData.newPlainText(label, text))
    }

    companion object {
        private const val SHAKE_THRESHOLD_G = 2.35
        private const val SHAKE_WINDOW_MS = 900L
        private const val REQUIRED_SHAKES = 2
        private const val DIALOG_COOLDOWN_MS = 3000L
    }
}
