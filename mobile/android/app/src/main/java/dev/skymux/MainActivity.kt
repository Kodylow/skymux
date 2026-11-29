package dev.skymux

import android.app.Activity
import android.content.ClipboardManager
import android.content.Intent
import android.graphics.Color
import android.graphics.Typeface
import android.graphics.drawable.GradientDrawable
import android.net.ConnectivityManager
import android.net.NetworkCapabilities
import android.net.VpnService
import android.os.Build
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.text.InputType
import android.util.TypedValue
import android.view.Gravity
import android.view.View
import android.view.ViewGroup
import android.view.WindowManager
import android.widget.Button
import android.widget.CheckBox
import android.widget.EditText
import android.widget.FrameLayout
import android.widget.LinearLayout
import android.widget.ScrollView
import android.widget.TextView
import androidx.activity.result.contract.ActivityResultContracts
import androidx.appcompat.app.AppCompatActivity
import org.json.JSONObject
import java.net.URI
import java.util.Locale
import java.util.concurrent.Executors

class MainActivity : AppCompatActivity() {
    private val store by lazy { CredentialStore(this) }
    private val io = Executors.newSingleThreadExecutor()
    private val mainHandler = Handler(Looper.getMainLooper())

    // WARP-style hero toggle elements
    private lateinit var switchTrack: FrameLayout
    private lateinit var switchTrackBg: GradientDrawable
    private lateinit var switchThumb: View
    private lateinit var heroTitle: TextView
    private lateinit var heroSubtitle: TextView
    private lateinit var relayPill: TextView
    private lateinit var settingsBtn: TextView

    // Live carrier telemetry card
    private lateinit var telemetryCard: LinearLayout
    private lateinit var carrierDotsRow: LinearLayout
    private val carrierDots = mutableListOf<View>()
    private lateinit var telemetrySummary: TextView

    // Collapsible setup / settings card
    private lateinit var settingsCard: LinearLayout
    private lateinit var relayUrlInput: EditText
    private lateinit var authTokenInput: EditText
    private lateinit var jsonInput: EditText
    private lateinit var jsonSection: LinearLayout
    private lateinit var jsonToggleBtn: TextView
    private lateinit var saveFeedback: TextView
    private lateinit var probeView: TextView

    private var settingsVisible = false
    private var jsonModeVisible = false

    private val vpnLauncher =
        registerForActivityResult(ActivityResultContracts.StartActivityForResult()) { res ->
            if (res.resultCode == Activity.RESULT_OK) {
                startVpnServiceNow()
            } else {
                SkyMuxVpnService.currentState = SkyMuxVpnService.State.DISCONNECTED
                renderHeroState(
                    title = "Disconnected",
                    subtitle = "VPN permission was declined. Tap the switch to try again.",
                    accent = COLOR_SLATE,
                    isOn = false,
                )
            }
        }

    private val statusPoller = object : Runnable {
        override fun run() {
            refreshStatus()
            mainHandler.postDelayed(this, 1000L)
        }
    }

    private fun dp(value: Int): Int = TypedValue.applyDimension(
        TypedValue.COMPLEX_UNIT_DIP,
        value.toFloat(),
        resources.displayMetrics
    ).toInt()

    private fun pillBg(fillHex: String, radiusDp: Int, strokeHex: String? = null, strokeDp: Int = 1): GradientDrawable =
        GradientDrawable().apply {
            shape = GradientDrawable.RECTANGLE
            cornerRadius = dp(radiusDp).toFloat()
            setColor(Color.parseColor(fillHex))
            if (strokeHex != null) {
                setStroke(dp(strokeDp), Color.parseColor(strokeHex))
            }
        }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        supportActionBar?.hide()

        // Keep FLAG_SECURE to prevent recents thumbnails / screenshots of tokens,
        // without filterTouchesWhenObscured (which can drop taps under screen dimmers/bubbles).
        window.setFlags(
            WindowManager.LayoutParams.FLAG_SECURE,
            WindowManager.LayoutParams.FLAG_SECURE
        )
        window.statusBarColor = Color.parseColor(COLOR_BG)
        window.navigationBarColor = Color.parseColor(COLOR_BG)

        val existingConfig = try {
            store.loadConfig()
        } catch (_: Throwable) {
            null
        }
        settingsVisible = existingConfig == null

        val root = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            setBackgroundColor(Color.parseColor(COLOR_BG))
            setPadding(dp(20), dp(24), dp(20), dp(36))
            layoutParams = ViewGroup.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT,
                ViewGroup.LayoutParams.WRAP_CONTENT
            )
        }

        // --- Top Bar ---
        val topBar = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
            layoutParams = LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT,
                ViewGroup.LayoutParams.WRAP_CONTENT
            )
        }

        val brand = TextView(this).apply {
            text = "SkyMux"
            setTextColor(Color.parseColor("#F8FAFC"))
            textSize = 24f
            setTypeface(null, Typeface.BOLD)
            layoutParams = LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f)
        }
        topBar.addView(brand)

        settingsBtn = TextView(this).apply {
            text = if (existingConfig != null) "● Settings" else "● Setup Relay"
            setTextColor(Color.parseColor(if (existingConfig != null) "#34D399" else "#FBBF24"))
            textSize = 13f
            setTypeface(null, Typeface.BOLD)
            background = pillBg("#131C2E", 20, "#24324B")
            setPadding(dp(14), dp(8), dp(14), dp(8))
            setOnClickListener {
                settingsVisible = !settingsVisible
                settingsCard.visibility = if (settingsVisible) View.VISIBLE else View.GONE
            }
        }
        topBar.addView(settingsBtn)
        root.addView(topBar)

        // --- WARP-Style Center Hero ---
        val heroContainer = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            gravity = Gravity.CENTER_HORIZONTAL
            setPadding(0, dp(36), 0, dp(24))
            layoutParams = LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT,
                ViewGroup.LayoutParams.WRAP_CONTENT
            )
        }

        switchTrackBg = GradientDrawable().apply {
            shape = GradientDrawable.RECTANGLE
            cornerRadius = dp(52).toFloat()
            setColor(Color.parseColor(COLOR_SLATE))
            setStroke(dp(2), Color.parseColor("#2A3954"))
        }

        switchTrack = FrameLayout(this).apply {
            background = switchTrackBg
            layoutParams = LinearLayout.LayoutParams(dp(210), dp(100))
            isClickable = true
            isFocusable = true
            setOnClickListener { onWarpToggleClicked() }
        }

        val thumbBg = GradientDrawable().apply {
            shape = GradientDrawable.OVAL
            setColor(Color.WHITE)
        }
        switchThumb = View(this).apply {
            background = thumbBg
            elevation = dp(6).toFloat()
            layoutParams = FrameLayout.LayoutParams(dp(80), dp(80)).apply {
                gravity = Gravity.CENTER_VERTICAL or Gravity.START
                marginStart = dp(10)
            }
        }
        switchTrack.addView(switchThumb)
        heroContainer.addView(switchTrack)

        heroTitle = TextView(this).apply {
            text = "Disconnected"
            setTextColor(Color.parseColor("#F8FAFC"))
            textSize = 26f
            setTypeface(null, Typeface.BOLD)
            gravity = Gravity.CENTER
            setPadding(0, dp(22), 0, dp(6))
        }
        heroContainer.addView(heroTitle)

        heroSubtitle = TextView(this).apply {
            text = if (existingConfig != null) {
                "Tap the switch to accelerate cabin Wi-Fi"
            } else {
                "Enter your Relay URL and Auth Token below to get started"
            }
            setTextColor(Color.parseColor("#94A3B8"))
            textSize = 14f
            gravity = Gravity.CENTER
            setPadding(dp(12), 0, dp(12), dp(10))
        }
        heroContainer.addView(heroSubtitle)

        relayPill = TextView(this).apply {
            text = existingConfig?.let { relayHostLabel(it.relay) } ?: "No relay configured"
            setTextColor(Color.parseColor("#64748B"))
            textSize = 12f
            typeface = Typeface.MONOSPACE
            background = pillBg("#0F172A", 14, "#1E293B")
            setPadding(dp(12), dp(5), dp(12), dp(5))
        }
        heroContainer.addView(relayPill)
        root.addView(heroContainer)

        // --- Live Carrier Telemetry Card (visible when connected/connecting) ---
        telemetryCard = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            background = pillBg("#111A2E", 16, "#1E2D4A")
            setPadding(dp(16), dp(14), dp(16), dp(14))
            visibility = View.GONE
            layoutParams = LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT,
                ViewGroup.LayoutParams.WRAP_CONTENT
            ).apply { bottomMargin = dp(16) }
        }

        carrierDotsRow = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = Gravity.CENTER
            setPadding(0, 0, 0, dp(10))
        }
        repeat(8) {
            val dot = View(this).apply {
                background = GradientDrawable().apply {
                    shape = GradientDrawable.OVAL
                    setColor(Color.parseColor("#334155"))
                }
                layoutParams = LinearLayout.LayoutParams(dp(12), dp(12)).apply {
                    setMargins(dp(5), 0, dp(5), 0)
                }
            }
            carrierDots.add(dot)
            carrierDotsRow.addView(dot)
        }
        telemetryCard.addView(carrierDotsRow)

        telemetrySummary = TextView(this).apply {
            text = "Warming up 8 multiplexed carriers..."
            setTextColor(Color.parseColor("#CBD5E1"))
            typeface = Typeface.MONOSPACE
            textSize = 12f
            gravity = Gravity.CENTER
        }
        telemetryCard.addView(telemetrySummary)
        root.addView(telemetryCard)

        // --- Collapsible Setup / Settings Card ---
        settingsCard = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            background = pillBg("#111A2E", 16, "#1E2D4A")
            setPadding(dp(18), dp(18), dp(18), dp(18))
            visibility = if (settingsVisible) View.VISIBLE else View.GONE
            layoutParams = LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT,
                ViewGroup.LayoutParams.WRAP_CONTENT
            )
        }

        settingsCard.addView(sectionLabel("Relay Setup"))

        settingsCard.addView(fieldLabel("Relay URL"))
        relayUrlInput = EditText(this).apply {
            setText(existingConfig?.relay ?: DEFAULT_RELAY_URL)
            hint = DEFAULT_RELAY_URL
            setTextColor(Color.WHITE)
            setHintTextColor(Color.parseColor("#64748B"))
            background = pillBg("#090D16", 10, "#24324B")
            setPadding(dp(14), dp(12), dp(14), dp(12))
            textSize = 14f
            isSingleLine = true
            inputType = InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_VARIATION_URI
        }
        settingsCard.addView(relayUrlInput)

        settingsCard.addView(fieldLabel("Auth Token (SKYMUX_AUTH_TOKEN)"))
        val tokenRow = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
            layoutParams = LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT,
                ViewGroup.LayoutParams.WRAP_CONTENT
            )
        }
        authTokenInput = EditText(this).apply {
            hint = "Paste your secret token"
            setTextColor(Color.WHITE)
            setHintTextColor(Color.parseColor("#64748B"))
            background = pillBg("#090D16", 10, "#24324B")
            setPadding(dp(14), dp(12), dp(14), dp(12))
            textSize = 14f
            isSingleLine = true
            inputType = InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_VARIATION_PASSWORD
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
                importantForAutofill = View.IMPORTANT_FOR_AUTOFILL_NO
            }
            layoutParams = LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f)
        }
        tokenRow.addView(authTokenInput)

        val pasteBtn = Button(this).apply {
            text = "Paste"
            isAllCaps = false
            setTextColor(Color.WHITE)
            background = pillBg("#1E293B", 10, "#334155")
            setPadding(dp(14), dp(10), dp(14), dp(10))
            layoutParams = LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.WRAP_CONTENT,
                ViewGroup.LayoutParams.WRAP_CONTENT
            ).apply { marginStart = dp(8) }
            setOnClickListener { pasteIntoTokenField() }
        }
        tokenRow.addView(pasteBtn)
        settingsCard.addView(tokenRow)

        val saveSimpleBtn = Button(this).apply {
            text = "Save Relay"
            isAllCaps = false
            textSize = 15f
            setTypeface(null, Typeface.BOLD)
            setTextColor(Color.WHITE)
            background = pillBg("#059669", 12)
            layoutParams = LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT,
                dp(48)
            ).apply { topMargin = dp(14) }
            setOnClickListener { saveSimpleRelay() }
        }
        settingsCard.addView(saveSimpleBtn)

        saveFeedback = TextView(this).apply {
            text = if (existingConfig != null) {
                "Relay saved (${relayHostLabel(existingConfig.relay)}). Enter a new token only to update."
            } else {
                ""
            }
            setTextColor(Color.parseColor("#34D399"))
            textSize = 13f
            setPadding(0, dp(10), 0, dp(4))
            visibility = if (existingConfig != null) View.VISIBLE else View.GONE
        }
        settingsCard.addView(saveFeedback)

        // Toggle for JSON / mTLS bundle import
        jsonToggleBtn = TextView(this).apply {
            text = "Or paste JSON pairing bundle ▾"
            setTextColor(Color.parseColor("#60A5FA"))
            textSize = 13f
            setPadding(0, dp(14), 0, dp(8))
            setOnClickListener {
                jsonModeVisible = !jsonModeVisible
                jsonSection.visibility = if (jsonModeVisible) View.VISIBLE else View.GONE
                text = if (jsonModeVisible) "Hide JSON pairing bundle ▴" else "Or paste JSON pairing bundle ▾"
            }
        }
        settingsCard.addView(jsonToggleBtn)

        jsonSection = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            visibility = View.GONE
        }
        jsonInput = EditText(this).apply {
            hint = """{"relay":"wss://skymux.replit.app/mux","auth_token":"..."}"""
            setTextColor(Color.WHITE)
            setHintTextColor(Color.parseColor("#64748B"))
            background = pillBg("#090D16", 10, "#24324B")
            minLines = 3
            maxLines = 5
            textSize = 13f
            setPadding(dp(12), dp(10), dp(12), dp(10))
            inputType = InputType.TYPE_CLASS_TEXT or
                InputType.TYPE_TEXT_FLAG_MULTI_LINE or
                InputType.TYPE_TEXT_FLAG_NO_SUGGESTIONS
        }
        jsonSection.addView(jsonInput)

        val saveJsonBtn = Button(this).apply {
            text = "Import JSON Bundle"
            isAllCaps = false
            setTextColor(Color.WHITE)
            background = pillBg("#1D4ED8", 10)
            layoutParams = LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT,
                dp(44)
            ).apply { topMargin = dp(10) }
            setOnClickListener { importPairingBundle() }
        }
        jsonSection.addView(saveJsonBtn)
        settingsCard.addView(jsonSection)

        // Divider + Options & Diagnostics
        val divider = View(this).apply {
            setBackgroundColor(Color.parseColor("#1E293B"))
            layoutParams = LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT,
                dp(1)
            ).apply {
                topMargin = dp(16)
                bottomMargin = dp(12)
            }
        }
        settingsCard.addView(divider)

        val edgeToggle = CheckBox(this).apply {
            text = "Enable local 1-RTT Edge listener (127.0.0.1:8081)"
            setTextColor(Color.parseColor("#CBD5E1"))
            textSize = 13f
            isChecked = store.isEdgeEnabled()
            setOnCheckedChangeListener { _, checked ->
                store.setEdgeEnabled(checked)
            }
        }
        settingsCard.addView(edgeToggle)

        val diagRow = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            layoutParams = LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT,
                ViewGroup.LayoutParams.WRAP_CONTENT
            ).apply { topMargin = dp(12) }
        }
        val probeBtn = Button(this).apply {
            text = "A/B Speed Test"
            isAllCaps = false
            setTextColor(Color.WHITE)
            background = pillBg("#1E293B", 10, "#334155")
            layoutParams = LinearLayout.LayoutParams(0, dp(42), 1f).apply { marginEnd = dp(6) }
            setOnClickListener { runLiveAbProbe() }
        }
        val shareBtn = Button(this).apply {
            text = "Share Logs"
            isAllCaps = false
            setTextColor(Color.WHITE)
            background = pillBg("#1E293B", 10, "#334155")
            layoutParams = LinearLayout.LayoutParams(0, dp(42), 1f).apply { marginStart = dp(6) }
            setOnClickListener { shareDiagnosticBundle() }
        }
        diagRow.addView(probeBtn)
        diagRow.addView(shareBtn)
        settingsCard.addView(diagRow)

        probeView = TextView(this).apply {
            text = ""
            setTextColor(Color.parseColor("#94A3B8"))
            typeface = Typeface.MONOSPACE
            textSize = 11f
            setPadding(0, dp(10), 0, 0)
            visibility = View.GONE
        }
        settingsCard.addView(probeView)

        root.addView(settingsCard)

        setContentView(ScrollView(this).apply {
            setBackgroundColor(Color.parseColor(COLOR_BG))
            isFillViewport = true
            addView(root)
        })
    }

    private fun sectionLabel(text: String) = TextView(this).apply {
        this.text = text
        setTextColor(Color.parseColor("#F8FAFC"))
        textSize = 16f
        setTypeface(null, Typeface.BOLD)
        setPadding(0, 0, 0, dp(8))
    }

    private fun fieldLabel(text: String) = TextView(this).apply {
        this.text = text
        setTextColor(Color.parseColor("#94A3B8"))
        textSize = 12f
        setPadding(0, dp(10), 0, dp(4))
    }

    override fun onResume() {
        super.onResume()
        mainHandler.post(statusPoller)
    }

    override fun onPause() {
        mainHandler.removeCallbacks(statusPoller)
        super.onPause()
    }

    override fun onDestroy() {
        io.shutdownNow()
        super.onDestroy()
    }

    private fun pasteIntoTokenField() {
        val cm = getSystemService(ClipboardManager::class.java) ?: return
        val clip = cm.primaryClip ?: return
        if (clip.itemCount == 0) return
        val pasted = clip.getItemAt(0).coerceToText(this)?.toString()?.trim().orEmpty()
        if (pasted.isEmpty()) return

        // If the user copied a whole JSON pairing bundle, auto-extract relay + token!
        if (pasted.startsWith("{") && pasted.endsWith("}")) {
            try {
                val obj = JSONObject(pasted)
                val r = obj.optString("relay", "").trim()
                val t = obj.optString("auth_token", "").trim()
                if (r.isNotEmpty()) relayUrlInput.setText(r)
                if (t.isNotEmpty()) authTokenInput.setText(t)
                showFeedback("Extracted relay & token from clipboard JSON — tap Save Relay.", isError = false)
                return
            } catch (_: Throwable) {
            }
        }
        authTokenInput.setText(pasted)
        showFeedback("Token pasted — tap Save Relay.", isError = false)
    }

    private fun showFeedback(msg: String, isError: Boolean) {
        saveFeedback.text = msg
        saveFeedback.setTextColor(Color.parseColor(if (isError) "#F87171" else "#34D399"))
        saveFeedback.visibility = View.VISIBLE
    }

    private fun saveSimpleRelay() {
        val relayRaw = relayUrlInput.text.toString().trim()
        val tokenRaw = authTokenInput.text.toString().trim()
        try {
            val relay = CredentialStore.validateRelay(relayRaw)
            require(relay.lowercase(Locale.US).startsWith("wss://")) {
                "Relay URL must start with wss:// (e.g. wss://skymux.replit.app/mux)"
            }
            val host = URI(relay).host ?: "localhost"
            val saved = store.saveWsPairing(relay, host, tokenRaw, null)
            authTokenInput.text?.clear()
            onRelaySaved(saved.relay)
        } catch (t: Throwable) {
            showFeedback(t.message ?: "Could not save relay", isError = true)
        }
    }

    private fun importPairingBundle() {
        val raw = jsonInput.text.toString().trim()
        if (raw.isEmpty()) {
            showFeedback("Paste the JSON from `skymux pair` first.", isError = true)
            return
        }
        try {
            val obj = JSONObject(raw)
            val relay = CredentialStore.validateRelay(obj.getString("relay"))
            val derivedHost = try {
                URI(relay).host
            } catch (_: Throwable) {
                null
            }
            val serverName = obj.optString("server_name", "").trim()
                .ifBlank { derivedHost ?: "localhost" }
            val authToken = obj.optString("auth_token", "")
            val spkiPin = obj.optString("relay_spki_pin_sha256", "")
                .ifBlank { obj.optString("spki_pin_sha256", "") }
                .ifBlank { null }
            if (relay.lowercase(Locale.US).startsWith("wss://")) {
                val saved = store.saveWsPairing(relay, serverName, authToken, spkiPin)
                jsonInput.text?.clear()
                relayUrlInput.setText(saved.relay)
                onRelaySaved(saved.relay)
            } else {
                val saved = store.saveMtlsPairing(
                    relayRaw = relay,
                    serverNameRaw = serverName,
                    caCertPemRaw = obj.getString("ca_cert_pem"),
                    clientCertPemRaw = obj.getString("client_cert_pem"),
                    clientKeyPemRaw = obj.getString("client_key_pem"),
                )
                jsonInput.text?.clear()
                relayUrlInput.setText(saved.relay)
                onRelaySaved(saved.relay)
            }
        } catch (t: Throwable) {
            showFeedback("Invalid JSON: ${t.message}", isError = true)
        }
    }

    private fun onRelaySaved(relay: String) {
        showFeedback("Saved! Tap the big switch above to connect.", isError = false)
        relayPill.text = relayHostLabel(relay)
        settingsBtn.text = "● Settings"
        settingsBtn.setTextColor(Color.parseColor("#34D399"))
        // Collapse settings card so the WARP toggle is front and center
        settingsVisible = false
        settingsCard.visibility = View.GONE
        renderHeroState(
            title = "Ready",
            subtitle = "Tap the switch to connect to ${relayHostLabel(relay)}",
            accent = COLOR_SLATE,
            isOn = false,
        )
    }

    private fun onWarpToggleClicked() {
        val state = SkyMuxVpnService.currentState
        if (state == SkyMuxVpnService.State.CONNECTED || state == SkyMuxVpnService.State.CONNECTING) {
            stopVpn()
        } else {
            requestAndStartVpn()
        }
    }

    private fun requestAndStartVpn() {
        val config = try {
            store.loadConfig()
        } catch (t: Throwable) {
            settingsVisible = true
            settingsCard.visibility = View.VISIBLE
            showFeedback("Stored credentials error: ${t.message}. Re-save your token.", isError = true)
            return
        }
        if (config == null) {
            settingsVisible = true
            settingsCard.visibility = View.VISIBLE
            showFeedback("Save your Relay URL and Auth Token first.", isError = true)
            return
        }
        try {
            CredentialStore.validateForVpnStart(config)
        } catch (t: Throwable) {
            settingsVisible = true
            settingsCard.visibility = View.VISIBLE
            showFeedback("Invalid relay config: ${t.message}", isError = true)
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
        SkyMuxVpnService.currentState = SkyMuxVpnService.State.CONNECTING
        SkyMuxVpnService.lastServiceError = null
        renderHeroState(
            title = "Connecting...",
            subtitle = "Opening 8 multiplexed carriers...",
            accent = COLOR_AMBER,
            isOn = true,
        )

        val intent = Intent(this, SkyMuxVpnService::class.java).apply {
            action = SkyMuxVpnService.ACTION_START
        }
        try {
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
                startForegroundService(intent)
            } else {
                startService(intent)
            }
        } catch (t: Throwable) {
            SkyMuxVpnService.currentState = SkyMuxVpnService.State.ERROR
            SkyMuxVpnService.lastServiceError = t.message ?: t.javaClass.simpleName
            renderHeroState(
                title = "Error",
                subtitle = SkyMuxVpnService.lastServiceError ?: "Failed to start VPN service",
                accent = COLOR_RED,
                isOn = false,
            )
        }
    }

    private fun stopVpn() {
        SkyMuxVpnService.currentState = SkyMuxVpnService.State.DISCONNECTED
        SkyMuxVpnService.lastServiceError = null
        try {
            SkyMuxBridge.stop()
        } catch (_: Throwable) {
        }
        try {
            stopService(Intent(this, SkyMuxVpnService::class.java))
        } catch (_: Throwable) {
        }
        telemetryCard.visibility = View.GONE
        renderHeroState(
            title = "Disconnected",
            subtitle = "Your cabin Wi-Fi is not accelerated",
            accent = COLOR_SLATE,
            isOn = false,
        )
    }

    private fun renderHeroState(title: String, subtitle: String, accent: String, isOn: Boolean) {
        heroTitle.text = title
        heroSubtitle.text = subtitle
        switchTrackBg.setColor(Color.parseColor(accent))
        val targetX = if (isOn) dp(110).toFloat() else 0f
        switchThumb.animate().translationX(targetX).setDuration(180L).start()
    }

    private fun refreshStatus() {
        val svcState = SkyMuxVpnService.currentState
        val raw = try {
            SkyMuxBridge.statusJson()
        } catch (_: Throwable) {
            null
        }

        if (svcState == SkyMuxVpnService.State.ERROR) {
            telemetryCard.visibility = View.GONE
            val err = SkyMuxVpnService.lastServiceError ?: "Unknown VPN error"
            renderHeroState(
                title = "Connection Failed",
                subtitle = err,
                accent = COLOR_RED,
                isOn = false,
            )
            return
        }

        if (raw == null) {
            if (svcState == SkyMuxVpnService.State.CONNECTING) {
                telemetryCard.visibility = View.VISIBLE
                renderHeroState(
                    title = "Connecting...",
                    subtitle = "Establishing 8 multiplexed carriers...",
                    accent = COLOR_AMBER,
                    isOn = true,
                )
            } else {
                telemetryCard.visibility = View.GONE
                val configured = store.hasRelay()
                renderHeroState(
                    title = "Disconnected",
                    subtitle = if (configured) {
                        "Tap the switch to accelerate cabin Wi-Fi"
                    } else {
                        "Enter your Relay URL and Auth Token below"
                    },
                    accent = COLOR_SLATE,
                    isOn = false,
                )
            }
            return
        }

        try {
            val m = JSONObject(raw)
            val live = m.optInt("live_carriers", 0)
            val healthy = m.optInt("healthy_carriers", 0)
            val target = m.optInt("target_carriers", 8)
            val rtt = m.optDouble("avg_rtt_ms", 0.0)
            val wins = m.optLong("hedged_failovers", 0)
            val txKb = m.optLong("bytes_tx", 0) / 1024
            val rxKb = m.optLong("bytes_rx", 0) / 1024

            telemetryCard.visibility = View.VISIBLE
            for (i in carrierDots.indices) {
                val color = when {
                    i < healthy -> "#10B981"
                    i < live -> "#F59E0B"
                    else -> "#334155"
                }
                (carrierDots[i].background as? GradientDrawable)?.setColor(Color.parseColor(color))
            }

            telemetrySummary.text = String.format(
                Locale.US,
                "%d/%d carriers healthy  ·  %.0f ms RTT\n%d race wins  ·  ↑%d KB / ↓%d KB",
                healthy, target, rtt, wins, txKb, rxKb
            )

            if (healthy > 0) {
                renderHeroState(
                    title = "Connected",
                    subtitle = "Your cabin Wi-Fi is accelerated",
                    accent = COLOR_GREEN,
                    isOn = true,
                )
            } else {
                renderHeroState(
                    title = "Connecting...",
                    subtitle = "Dialing relay ($live/$target carriers up)...",
                    accent = COLOR_AMBER,
                    isOn = true,
                )
            }
        } catch (_: Throwable) {
        }
    }

    private fun runLiveAbProbe() {
        probeView.visibility = View.VISIBLE
        probeView.text = "Running 3x interleaved Direct vs SkyMux probe..."
        io.execute {
            try {
                val body = SkyMuxBridge.runAbProbe(null, 3)
                if (body == null) {
                    val err = try { SkyMuxBridge.lastError() } catch (_: Throwable) { null }
                    val msg = err?.takeIf { it.isNotBlank() } ?: "Connect SkyMux first"
                    mainHandler.post { probeView.text = "Probe failed: $msg" }
                    return@execute
                }
                val d = JSONObject(body)
                val direct = d.getJSONObject("baseline_direct")
                val socks = d.getJSONObject("skymux_socks_e2e")
                val summary = buildString {
                    appendLine("Direct : p50=${direct.optDouble("p50_ms")}ms (${direct.optInt("ok")}/${direct.optInt("total")})")
                    appendLine("SkyMux : p50=${socks.optDouble("p50_ms")}ms (${socks.optInt("ok")}/${socks.optInt("total")}) [${d.opt("socks_vs_direct_speedup")}x]")
                }.trimEnd()
                mainHandler.post { probeView.text = summary }
            } catch (t: Throwable) {
                mainHandler.post { probeView.text = "Probe error: ${t.message}" }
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
            probeView.visibility = View.VISIBLE
            probeView.text = "Connect SkyMux first to export logs."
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
            putExtra(Intent.EXTRA_SUBJECT, "SkyMux Android Logs")
            putExtra(Intent.EXTRA_TEXT, wrapped)
        }
        startActivity(Intent.createChooser(share, "Share SkyMux Logs"))
    }

    private fun relayHostLabel(relay: String): String = try {
        URI(relay).host ?: relay
    } catch (_: Throwable) {
        relay
    }

    companion object {
        private const val DEFAULT_RELAY_URL = "wss://skymux.replit.app/mux"
        private const val COLOR_BG = "#090D16"
        private const val COLOR_SLATE = "#1E293B"
        private const val COLOR_AMBER = "#D97706"
        private const val COLOR_GREEN = "#059669"
        private const val COLOR_RED = "#B91C1C"
    }
}
