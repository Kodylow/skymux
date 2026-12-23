package dev.skymux.state

import android.content.Context
import android.net.ConnectivityManager
import android.net.NetworkCapabilities
import dev.skymux.R
import dev.skymux.engine.SkyMuxBridge
import dev.skymux.engine.VpnState
import java.io.File
import org.json.JSONArray
import org.json.JSONException
import org.json.JSONObject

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
    val oneDownloadMbps: Double? = null,
) {
    /** How many times as fast eight downloads at once ran as one, which is what Boost has to gain. */
    val gainFromSeveral: Double?
        get() {
            val one = oneDownloadMbps?.takeIf { it > 0 } ?: return null
            return downloadMbps?.div(one)
        }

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
                oneDownloadMbps = summary.number("download_one_connection_mbps"),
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

    @Volatile
    private var wasLeft = false

    /** As many as fit in what Android lets apps share as text. */
    private const val MOST_SHARED = 20

    fun start(context: Context) {
        if (state == State.Recording) return
        val app = context.applicationContext
        if (!isOnWifi(app)) return set(State.Failed(R.string.record_no_wifi))
        wasLeft = false
        run(during = State.Recording) {
            val result = try {
                val answer = SkyMuxBridge.recordWifi(folder(app).path, details().toString())
                if (answer == null) AppLogBuffer.log("RECORD", "Failed: ${SkyMuxBridge.lastError()}")
                readRecorderAnswer(JSONObject(answer ?: "{}"))
            } catch (e: LinkageError) {
                AppLogBuffer.log("RECORD", "Native engine is missing: $e")
                State.Failed(R.string.record_failed)
            }
            if (wasLeft && result == State.Ready) State.Failed(R.string.record_left) else result
        }
    }

    fun stop() {
        if (state == State.Recording) SkyMuxBridge.stopRecording()
    }

    /** Stops because the screen went away, and says so to someone who comes back. */
    fun leave() {
        wasLeft = true
        stop()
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
        .put("skymux_on", VpnState.isOn)

    private fun isOnWifi(context: Context): Boolean {
        val connectivity = context.getSystemService(ConnectivityManager::class.java)
        val network = connectivity.getNetworkCapabilities(connectivity.activeNetwork)
        return network?.hasTransport(NetworkCapabilities.TRANSPORT_WIFI) == true
    }
}
