package dev.skymux.state

import android.content.Context
import dev.skymux.BuildConfig
import dev.skymux.engine.VpnState
import java.io.IOException
import java.net.HttpURLConnection
import java.net.URL
import java.util.UUID
import org.json.JSONException
import org.json.JSONObject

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

    // A lost response must not turn Retry into a second report with new logs.
    private var pending: Pair<String, JSONObject>? = null

    fun reset() {
        if (state != State.Sending) {
            pending = null
            set(State.Writing)
        }
    }

    /** Reads the system log, so call it away from the main thread. */
    fun build(context: Context, note: String?): JSONObject {
        val store = CredentialStore(context)
        return AppLogBuffer.collectAnonymizedReport(
            context = context,
            appVersion = BuildConfig.VERSION_NAME,
            mode = store.getMode(),
            hasRelay = store.hasRelay(),
            vpnState = VpnState.current.name,
            lastError = VpnState.lastError,
            flightContext = CurrentFlight.flight,
            userNote = note,
        )
    }

    fun send(context: Context, note: String) {
        if (state == State.Sending) return
        val app = context.applicationContext
        run(during = State.Sending) {
            try {
                val report = pending?.takeIf { it.first == note }?.second
                    ?: build(app, note).put("submission_id", UUID.randomUUID().toString())
                pending = note to report
                State.Sent(post(report)).also {
                    pending = null
                    AppLogBuffer.clearLastCrash(app)
                }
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
