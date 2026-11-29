package dev.skymux

import android.app.Activity
import android.content.Intent
import android.graphics.Color
import android.graphics.Typeface
import android.net.ConnectivityManager
import android.net.NetworkCapabilities
import android.net.VpnService
import android.os.Build
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.text.InputType
import android.view.View
import android.view.ViewGroup
import android.view.WindowManager
import android.widget.Button
import android.widget.CheckBox
import android.widget.EditText
import android.widget.LinearLayout
import android.widget.ScrollView
import android.widget.TextView
import androidx.activity.result.contract.ActivityResultContracts
import androidx.appcompat.app.AppCompatActivity
import org.json.JSONObject
import java.util.Locale
import java.util.concurrent.Executors

class MainActivity : AppCompatActivity() {
    private val store by lazy { CredentialStore(this) }
    private val io = Executors.newSingleThreadExecutor()
    private val mainHandler = Handler(Looper.getMainLooper())

    private lateinit var pairInput: EditText
    private lateinit var statusView: TextView
    private lateinit var probeView: TextView

    private val vpnLauncher =
        registerForActivityResult(ActivityResultContracts.StartActivityForResult()) { res ->
            if (res.resultCode == Activity.RESULT_OK) {
                startVpnServiceNow()
            } else {
                statusView.text = "VPN permission declined."
            }
        }

    private val statusPoller = object : Runnable {
        override fun run() {
            refreshStatus()
            mainHandler.postDelayed(this, 1500L)
        }
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)

        // Block screenshots, screen recording, and recents thumbnails on credential screens.
        window.setFlags(
            WindowManager.LayoutParams.FLAG_SECURE,
            WindowManager.LayoutParams.FLAG_SECURE
        )
        // Mitigate tapjacking by rejecting touch events when obscured by another window.
        window.decorView.filterTouchesWhenObscured = true

        val root = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(36, 36, 36, 48)
            setBackgroundColor(Color.parseColor("#0B1120"))
            filterTouchesWhenObscured = true
        }

        fun header(text: String) = TextView(this).apply {
            this.text = text
            setTextColor(Color.parseColor("#F8FAFC"))
            textSize = 16f
            setTypeface(null, Typeface.BOLD)
            setPadding(0, 24, 0, 8)
        }

        fun monoBox(initial: String) = TextView(this).apply {
            text = initial
            setTextColor(Color.parseColor("#CBD5E1"))
            setBackgroundColor(Color.parseColor("#111A2E"))
            typeface = Typeface.MONOSPACE
            textSize = 12f
            setPadding(24, 20, 24, 20)
        }

        fun actionBtn(label: String, bgHex: String, onClick: () -> Unit) = Button(this).apply {
            text = label
            setTextColor(Color.WHITE)
            setBackgroundColor(Color.parseColor(bgHex))
            filterTouchesWhenObscured = true
            setOnClickListener { onClick() }
            layoutParams = LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT,
                ViewGroup.LayoutParams.WRAP_CONTENT
            ).apply { setMargins(0, 12, 0, 0) }
        }

        root.addView(TextView(this).apply {
            text = "SkyMux — Satellite Wi-Fi Accelerator"
            setTextColor(Color.parseColor("#2DD4BF"))
            textSize = 20f
            setTypeface(null, Typeface.BOLD)
        })

        root.addView(header("1. Pairing Bundle (from `skymux pair` on your relay)"))
        pairInput = EditText(this).apply {
            hint = "Paste JSON from `skymux pair --relay IP:4433 ...`"
            setTextColor(Color.WHITE)
            setHintTextColor(Color.parseColor("#64748B"))
            setBackgroundColor(Color.parseColor("#111A2E"))
            minLines = 3
            maxLines = 5
            setPadding(20, 16, 20, 16)
            filterTouchesWhenObscured = true
            inputType = InputType.TYPE_CLASS_TEXT or
                InputType.TYPE_TEXT_FLAG_MULTI_LINE or
                InputType.TYPE_TEXT_FLAG_NO_SUGGESTIONS
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
                importantForAutofill = View.IMPORTANT_FOR_AUTOFILL_NO
            }
        }
        root.addView(pairInput)
        root.addView(actionBtn("Save Pairing Bundle", "#1E40AF") { importPairingBundle() })

        root.addView(header("2. VPN Accelerator"))
        val edgeToggle = CheckBox(this).apply {
            text = "Enable local 1-RTT Edge listener (127.0.0.1:8081, opt-in)"
            setTextColor(Color.parseColor("#CBD5E1"))
            filterTouchesWhenObscured = true
            isChecked = store.isEdgeEnabled()
            setOnCheckedChangeListener { _, checked ->
                store.setEdgeEnabled(checked)
            }
        }
        root.addView(edgeToggle)
        root.addView(actionBtn("Connect SkyMux VPN", "#059669") { requestAndStartVpn() })
        root.addView(actionBtn("Disconnect", "#991B1B") { stopVpn() })

        root.addView(header("3. Live Carrier Telemetry"))
        statusView = monoBox("Not connected yet. Save pairing bundle, then tap Connect.")
        root.addView(statusView)

        root.addView(header("4. Baseline vs SkyMux — Dispositive A/B Proof"))
        root.addView(actionBtn("Run Live A/B Proof (3x Interleaved)", "#2563EB") { runLiveAbProbe() })
        root.addView(actionBtn("Share Proof & Redacted Logs", "#0F766E") { shareDiagnosticBundle() })
        probeView = monoBox("Tap 'Run Live A/B Proof' once connected to measure Direct Baseline vs SkyMux SOCKS5 vs SkyMux 1-RTT Edge on your real network.")
        root.addView(probeView)

        setContentView(ScrollView(this).apply {
            filterTouchesWhenObscured = true
            addView(root)
        })
    }

    override fun onResume() {
        super.onResume()
        mainHandler.post(statusPoller)
    }

    override fun onPause() {
        mainHandler.removeCallbacks(statusPoller)
        // Clear any unimported sensitive pairing bundle text when leaving the foreground.
        if (::pairInput.isInitialized) {
            pairInput.text?.clear()
        }
        super.onPause()
    }

    override fun onDestroy() {
        if (::pairInput.isInitialized) {
            pairInput.text?.clear()
        }
        io.shutdownNow()
        super.onDestroy()
    }

    private fun importPairingBundle() {
        val raw = pairInput.text.toString().trim()
        if (raw.isEmpty()) {
            statusView.text = "Paste the JSON output of `skymux pair` first."
            return
        }
        try {
            val obj = JSONObject(raw)
            val relay = CredentialStore.validateRelay(obj.getString("relay"))
            val serverName = obj.optString("server_name", "localhost")
            val authToken = obj.optString("auth_token", "")
            val spkiPin = obj.optString("relay_spki_pin_sha256", "")
                .ifBlank { obj.optString("spki_pin_sha256", "") }
                .ifBlank { null }
            if (relay.lowercase(Locale.US).startsWith("wss://")) {
                val saved = store.saveWsPairing(relay, serverName, authToken, spkiPin)
                pairInput.text?.clear()
                val pinNote = if (saved.relaySpkiPinSha256 != null) " [SPKI pinned]" else ""
                statusView.text = "Saved WebSocket relay bundle (${saved.relay}$pinNote). Tap Connect."
            } else {
                val saved = store.saveMtlsPairing(
                    relayRaw = relay,
                    serverNameRaw = serverName,
                    caCertPemRaw = obj.getString("ca_cert_pem"),
                    clientCertPemRaw = obj.getString("client_cert_pem"),
                    clientKeyPemRaw = obj.getString("client_key_pem"),
                )
                pairInput.text?.clear()
                statusView.text = "Saved mTLS pairing bundle for relay ${saved.relay} (SNI: ${saved.serverName}). Tap Connect."
            }
        } catch (e: Exception) {
            statusView.text = "Invalid pairing JSON: ${e.message}"
        }
    }

    private fun requestAndStartVpn() {
        val config = try {
            store.loadConfig()
        } catch (e: Exception) {
            statusView.text = "Stored credentials could not be read: ${e.message}. Re-import pairing bundle."
            return
        }
        if (config == null) {
            statusView.text = "No relay configured yet. Paste and save a `skymux pair` bundle first."
            return
        }
        try {
            CredentialStore.validateForVpnStart(config)
        } catch (e: Exception) {
            statusView.text = "Invalid relay configuration: ${e.message}"
            return
        }
        val prep = VpnService.prepare(this)
        if (prep != null) {
            vpnLauncher.launch(prep)
        } else {
            startVpnServiceNow()
        }
    }

    private fun startVpnServiceNow() {
        val config = try {
            store.loadConfig()
        } catch (e: Exception) {
            statusView.text = "Stored credentials could not be read: ${e.message}"
            return
        } ?: return

        val intent = Intent(this, SkyMuxVpnService::class.java).apply {
            action = SkyMuxVpnService.ACTION_START
        }
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
            startForegroundService(intent)
        } else {
            startService(intent)
        }
        statusView.text = "Starting SkyMux pool to ${config.relay}..."
    }

    private fun stopVpn() {
        val intent = Intent(this, SkyMuxVpnService::class.java).apply {
            action = SkyMuxVpnService.ACTION_STOP
        }
        startService(intent)
        statusView.text = "SkyMux disconnected."
    }

    private fun refreshStatus() {
        val raw = try {
            SkyMuxBridge.statusJson()
        } catch (_: Throwable) {
            null
        }
        if (raw == null) {
            val err = try { SkyMuxBridge.lastError() } catch (_: Throwable) { null }
            if (!err.isNullOrBlank()) {
                statusView.text = "Stopped (last error: $err)"
            }
            return
        }
        try {
            val m = JSONObject(raw)
            statusView.text = buildString {
                appendLine("Relay     : ${m.optString("relay_addr")}")
                appendLine("Carriers  : ${m.optInt("live_carriers")}/${m.optInt("target_carriers")} live (${m.optInt("healthy_carriers")} healthy)")
                appendLine("Avg RTT   : ${m.optDouble("avg_rtt_ms")} ms")
                appendLine("Streams   : ${m.optLong("total_streams_opened")} opened | Edge: ${m.optLong("edge_requests")} (cache hits: ${m.optLong("edge_cache_hits")})")
                appendLine("Resilience: ${m.optLong("hedged_failovers")} race wins | ${m.optLong("blackhole_evictions")} blackhole evictions")
                appendLine("Traffic   : TX ${m.optLong("bytes_tx") / 1024} KB / RX ${m.optLong("bytes_rx") / 1024} KB")
            }.trimEnd()
        } catch (e: Exception) {
            statusView.text = "Status parse error: ${e.message}"
        }
    }

    private fun runLiveAbProbe() {
        probeView.text = "Running 3x interleaved Direct vs SkyMux SOCKS5 vs SkyMux 1-RTT Edge probe..."
        io.execute {
            try {
                val body = SkyMuxBridge.runAbProbe(null, 3)
                if (body == null) {
                    val err = try { SkyMuxBridge.lastError() } catch (_: Throwable) { null }
                    val msg = err?.takeIf { it.isNotBlank() } ?: "native engine not running"
                    mainHandler.post { probeView.text = "Probe failed (is SkyMux connected?): $msg" }
                    return@execute
                }
                val d = JSONObject(body)
                val direct = d.getJSONObject("baseline_direct")
                val socks = d.getJSONObject("skymux_socks_e2e")
                val edge = d.optJSONObject("skymux_edge_1rtt")
                val summary = buildString {
                    appendLine("Target: ${d.optString("target_url")} (${d.optInt("rounds")}x interleaved)")
                    appendLine("Direct Baseline : p50=${direct.optDouble("p50_ms")}ms p95=${direct.optDouble("p95_ms")}ms (${direct.optInt("ok")}/${direct.optInt("total")})")
                    appendLine("SkyMux SOCKS5   : p50=${socks.optDouble("p50_ms")}ms p95=${socks.optDouble("p95_ms")}ms (${socks.optInt("ok")}/${socks.optInt("total")}) [${d.opt("socks_vs_direct_speedup")}x]")
                    if (edge != null) {
                        appendLine("SkyMux 1-RTT Ed : p50=${edge.optDouble("p50_ms")}ms p95=${edge.optDouble("p95_ms")}ms (${edge.optInt("ok")}/${edge.optInt("total")}) [${d.opt("edge_vs_direct_speedup")}x]")
                    }
                    appendLine("Saved to Flight Recorder! Tap 'Share Proof & Redacted Logs' to send.")
                }.trimEnd()
                mainHandler.post { probeView.text = summary }
            } catch (e: Throwable) {
                mainHandler.post { probeView.text = "Probe failed (is SkyMux connected?): ${e.message}" }
            }
        }
    }

    private fun currentNetworkTransport(): String {
        val cm = getSystemService(ConnectivityManager::class.java) ?: return "unknown"
        val caps = cm.getNetworkCapabilities(cm.activeNetwork) ?: return "offline"
        return when {
            caps.hasTransport(NetworkCapabilities.TRANSPORT_WIFI) -> "wifi"
            caps.hasTransport(NetworkCapabilities.TRANSPORT_CELLULAR) -> "cellular"
            caps.hasTransport(NetworkCapabilities.TRANSPORT_ETHERNET) -> "ethernet"
            else -> "other"
        }
    }

    private fun shareDiagnosticBundle() {
        val coreJson = try {
            SkyMuxBridge.diagnosticsJson()
        } catch (_: Throwable) {
            null
        }
        if (coreJson == null) {
            probeView.text = "Connect SkyMux first to export a diagnostic bundle."
            return
        }
        val wrapped = JSONObject().apply {
            put("android_device", "${Build.MANUFACTURER} ${Build.MODEL}")
            put("android_sdk", Build.VERSION.SDK_INT)
            put("network_transport", currentNetworkTransport())
            put("skymux_bundle", JSONObject(coreJson))
        }.toString(2)

        val share = Intent(Intent.ACTION_SEND).apply {
            type = "text/plain"
            putExtra(Intent.EXTRA_SUBJECT, "SkyMux Android Proof & Diagnostic Bundle")
            putExtra(Intent.EXTRA_TEXT, wrapped)
        }
        startActivity(Intent.createChooser(share, "Share SkyMux Proof & Logs"))
    }
}
