package dev.skymux

import android.app.Activity
import android.app.AlertDialog
import android.content.ClipboardManager
import android.content.Intent
import android.graphics.Color
import android.graphics.Typeface
import android.graphics.drawable.GradientDrawable
import android.net.ConnectivityManager
import android.net.NetworkCapabilities
import android.net.Uri
import android.net.VpnService
import android.os.Build
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.text.Editable
import android.text.InputFilter
import android.text.InputType
import android.text.TextWatcher
import android.util.TypedValue
import android.view.Gravity
import android.view.View
import android.view.ViewGroup
import android.widget.Button
import android.widget.CheckBox
import android.widget.EditText
import android.widget.FrameLayout
import android.widget.ImageView
import android.widget.LinearLayout
import android.widget.ScrollView
import android.widget.TextView
import android.widget.Toast
import androidx.activity.result.contract.ActivityResultContracts
import androidx.appcompat.app.AppCompatActivity
import org.json.JSONObject
import java.io.OutputStreamWriter
import java.net.HttpURLConnection
import java.net.URI
import java.net.URL
import java.util.Locale
import java.util.concurrent.Executors
import javax.net.ssl.HttpsURLConnection

class MainActivity : AppCompatActivity() {
    private val store by lazy { CredentialStore(this) }
    private val io = Executors.newSingleThreadExecutor()
    private val mainHandler = Handler(Looper.getMainLooper())

    // WARP-style hero toggle elements
    private lateinit var mainScrollView: ScrollView
    private lateinit var switchTrack: FrameLayout
    private lateinit var switchTrackBg: GradientDrawable
    private lateinit var switchThumb: View
    private lateinit var heroTitle: TextView
    private lateinit var heroSubtitle: TextView
    private lateinit var errorReportBtn: TextView
    private lateinit var relayPill: TextView
    private lateinit var settingsBtn: TextView
    private lateinit var shakeReporter: ShakeBugReporter

    // 2-tab mode switcher: Direct (Free) vs Relay (8x Speed)
    private lateinit var directTabBtn: TextView
    private lateinit var relayTabBtn: TextView

    // Flight / satellite auto-detection banner
    private lateinit var flightBanner: TextView
    private var detectedFlight: FlightContext? = null

    // Live telemetry card (adapts to Direct vs Relay mode)
    private lateinit var telemetryCard: LinearLayout
    private lateinit var carrierDotsRow: LinearLayout
    private val carrierDots = mutableListOf<View>()
    private lateinit var telemetrySummary: TextView
    private lateinit var quickProbeBtn: TextView
    private lateinit var quickProbeOutput: TextView
    private lateinit var upgradeHint: TextView

    // Collapsible setup / settings card
    private lateinit var settingsCard: LinearLayout
    private lateinit var pairCodeInput: EditText
    private lateinit var pairRelayHostInput: EditText
    private lateinit var pairRelayHostRow: LinearLayout
    private lateinit var pairRelayHostLabel: TextView
    private lateinit var pairCodeBtn: Button
    private lateinit var saveFeedback: TextView

    // Advanced manual setup (tucked away)
    private lateinit var advancedToggleBtn: TextView
    private lateinit var advancedSection: LinearLayout
    private lateinit var relayUrlInput: EditText
    private lateinit var authTokenInput: EditText
    private lateinit var jsonInput: EditText
    private lateinit var probeView: TextView

    private var settingsVisible = false
    private var advancedVisible = false
    private var relayHostEditVisible = false
    private var isClaimingCode = false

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
        AppLogBuffer.installCrashHandler(this)
        AppLogBuffer.log("UI", "MainActivity.onCreate sdk=${Build.VERSION.SDK_INT} model=${Build.MODEL}")

        window.statusBarColor = Color.parseColor(COLOR_BG)
        window.navigationBarColor = Color.parseColor(COLOR_BG)

        val existingConfig = try {
            store.loadConfig()
        } catch (_: Throwable) {
            null
        }
        // Zero-setup first launch: Direct Mode works immediately with the big switch!
        settingsVisible = false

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

        val logoView = ImageView(this).apply {
            setImageResource(R.mipmap.ic_launcher)
            layoutParams = LinearLayout.LayoutParams(dp(34), dp(34)).apply {
                marginEnd = dp(10)
            }
        }
        topBar.addView(logoView)

        val brand = TextView(this).apply {
            text = "SkyMux"
            setTextColor(Color.parseColor("#F8FAFC"))
            textSize = 24f
            setTypeface(null, Typeface.BOLD)
            layoutParams = LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f)
        }
        topBar.addView(brand)

        val bugBtn = TextView(this).apply {
            text = "🐛"
            textSize = 15f
            background = pillBg("#131C2E", 20, "#24324B")
            setPadding(dp(11), dp(7), dp(11), dp(7))
            layoutParams = LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.WRAP_CONTENT,
                ViewGroup.LayoutParams.WRAP_CONTENT
            ).apply { marginEnd = dp(8) }
            setOnClickListener { shakeReporter.showReportDialog(triggeredByShake = false) }
        }
        topBar.addView(bugBtn)

        settingsBtn = TextView(this).apply {
            text = if (existingConfig != null) "● Relay Paired" else "+ Pair Relay"
            setTextColor(Color.parseColor(if (existingConfig != null) "#34D399" else "#60A5FA"))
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

        // --- Auto-Detected Flight / Satellite Provider Banner ---
        flightBanner = TextView(this).apply {
            text = "Detecting cabin Wi-Fi & satellite provider..."
            setTextColor(Color.parseColor("#93C5FD"))
            textSize = 12f
            gravity = Gravity.CENTER
            background = pillBg("#0F1A2E", 12, "#1E3A5F")
            setPadding(dp(12), dp(8), dp(12), dp(8))
            layoutParams = LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT,
                ViewGroup.LayoutParams.WRAP_CONTENT
            ).apply { topMargin = dp(12) }
            setOnClickListener { runFlightDetection() }
        }
        root.addView(flightBanner)

        // --- WARP-Style Center Hero ---
        val heroContainer = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            gravity = Gravity.CENTER_HORIZONTAL
            setPadding(0, dp(34), 0, dp(22))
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
            text = "Tap the switch to accelerate cabin Wi-Fi"
            setTextColor(Color.parseColor("#94A3B8"))
            textSize = 14f
            gravity = Gravity.CENTER
            setPadding(dp(12), 0, dp(12), dp(10))
        }
        heroContainer.addView(heroSubtitle)

        errorReportBtn = TextView(this).apply {
            text = "🐛 Send Anonymized Bug Report (or shake phone)"
            setTextColor(Color.parseColor("#FCA5A5"))
            textSize = 12f
            setTypeface(null, Typeface.BOLD)
            gravity = Gravity.CENTER
            background = pillBg("#2B1117", 12, "#7F1D1D")
            setPadding(dp(14), dp(8), dp(14), dp(8))
            visibility = View.GONE
            layoutParams = LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.WRAP_CONTENT,
                ViewGroup.LayoutParams.WRAP_CONTENT
            ).apply { bottomMargin = dp(12) }
            setOnClickListener { shakeReporter.showReportDialog(triggeredByShake = false) }
        }
        heroContainer.addView(errorReportBtn)

        // --- 2-Tab Mode Switcher: Direct (Free) vs Relay (8x Speed) ---
        val modeBar = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            background = pillBg("#0F172A", 24, "#1E293B")
            setPadding(dp(4), dp(4), dp(4), dp(4))
            layoutParams = LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.WRAP_CONTENT,
                ViewGroup.LayoutParams.WRAP_CONTENT
            ).apply { bottomMargin = dp(10) }
        }

        directTabBtn = TextView(this).apply {
            text = "Direct (No Server)"
            textSize = 13f
            setTypeface(null, Typeface.BOLD)
            setPadding(dp(16), dp(8), dp(16), dp(8))
            setOnClickListener { selectMode(CredentialStore.MODE_DIRECT) }
        }
        relayTabBtn = TextView(this).apply {
            text = "⚡ 8× Turbo Boost"
            textSize = 13f
            setTypeface(null, Typeface.BOLD)
            setPadding(dp(16), dp(8), dp(16), dp(8))
            setOnClickListener { selectMode(CredentialStore.MODE_RELAY) }
        }
        modeBar.addView(directTabBtn)
        modeBar.addView(relayTabBtn)
        heroContainer.addView(modeBar)

        relayPill = TextView(this).apply {
            text = ""
            setTextColor(Color.parseColor("#64748B"))
            textSize = 12f
            typeface = Typeface.MONOSPACE
            gravity = Gravity.CENTER
            setPadding(dp(12), dp(4), dp(12), dp(4))
        }
        heroContainer.addView(relayPill)
        root.addView(heroContainer)

        // --- Live Telemetry Card ---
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
            text = "Starting accelerator..."
            setTextColor(Color.parseColor("#CBD5E1"))
            typeface = Typeface.MONOSPACE
            textSize = 12f
            gravity = Gravity.CENTER
        }
        telemetryCard.addView(telemetrySummary)

        quickProbeBtn = TextView(this).apply {
            text = "⚡ Run Live A/B Speed Test (Direct vs Relay)"
            setTextColor(Color.parseColor("#F8FAFC"))
            textSize = 13f
            setTypeface(null, Typeface.BOLD)
            gravity = Gravity.CENTER
            background = pillBg("#1E293B", 10, "#334155")
            setPadding(dp(12), dp(9), dp(12), dp(9))
            visibility = View.GONE
            layoutParams = LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT,
                ViewGroup.LayoutParams.WRAP_CONTENT
            ).apply { topMargin = dp(12) }
            setOnClickListener { runLiveAbProbe() }
        }
        telemetryCard.addView(quickProbeBtn)

        quickProbeOutput = TextView(this).apply {
            text = ""
            setTextColor(Color.parseColor("#93C5FD"))
            typeface = Typeface.MONOSPACE
            textSize = 11f
            gravity = Gravity.CENTER
            setPadding(0, dp(8), 0, 0)
            visibility = View.GONE
        }
        telemetryCard.addView(quickProbeOutput)

        upgradeHint = TextView(this).apply {
            text = "Want 8-carrier satellite racing? Pair a self-hosted or Pro relay →"
            setTextColor(Color.parseColor("#60A5FA"))
            textSize = 12f
            gravity = Gravity.CENTER
            setPadding(0, dp(10), 0, 0)
            visibility = View.GONE
            setOnClickListener {
                settingsVisible = true
                settingsCard.visibility = View.VISIBLE
            }
        }
        telemetryCard.addView(upgradeHint)
        root.addView(telemetryCard)

        // --- Collapsible Relay Pairing / Settings Card ---
        settingsCard = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            background = pillBg("#111A2E", 16, "#1E2D4A")
            setPadding(dp(18), dp(18), dp(18), dp(18))
            visibility = View.GONE
            layoutParams = LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT,
                ViewGroup.LayoutParams.WRAP_CONTENT
            )
        }

        settingsCard.addView(sectionLabel("Choose Your 8× Speed Relay"))

        // Phantom-style 2-card segmented picker: Managed Default Relay vs Free Bring-Your-Own Relay
        val sourcePickerRow = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            layoutParams = LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT,
                ViewGroup.LayoutParams.WRAP_CONTENT
            ).apply { bottomMargin = dp(14) }
        }
        lateinit var managedSourceTab: TextView
        lateinit var byoSourceTab: TextView
        val managedPanel = LinearLayout(this).apply { orientation = LinearLayout.VERTICAL }
        val byoPanel = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            visibility = View.GONE
        }

        fun selectRelaySource(managed: Boolean) {
            managedPanel.visibility = if (managed) View.VISIBLE else View.GONE
            byoPanel.visibility = if (managed) View.GONE else View.VISIBLE
            managedSourceTab.background = if (managed) pillBg("#1E3A8A", 12, "#3B82F6") else pillBg("#090D16", 12, "#24324B")
            managedSourceTab.setTextColor(if (managed) Color.WHITE else Color.parseColor("#94A3B8"))
            byoSourceTab.background = if (!managed) pillBg("#065F46", 12, "#34D399") else pillBg("#090D16", 12, "#24324B")
            byoSourceTab.setTextColor(if (!managed) Color.WHITE else Color.parseColor("#94A3B8"))
        }

        managedSourceTab = TextView(this).apply {
            text = "⚡ Managed Relay\n$4.99 · Zero-PII"
            textSize = 12.5f
            setTypeface(null, Typeface.BOLD)
            gravity = Gravity.CENTER
            setPadding(dp(10), dp(12), dp(10), dp(12))
            layoutParams = LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f).apply {
                marginEnd = dp(6)
            }
            setOnClickListener { selectRelaySource(true) }
        }
        byoSourceTab = TextView(this).apply {
            text = "🛠 Bring Your Own\nFree Forever"
            textSize = 12.5f
            setTypeface(null, Typeface.BOLD)
            gravity = Gravity.CENTER
            setPadding(dp(10), dp(12), dp(10), dp(12))
            layoutParams = LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f).apply {
                marginStart = dp(6)
            }
            setOnClickListener { selectRelaySource(false) }
        }
        sourcePickerRow.addView(managedSourceTab)
        sourcePickerRow.addView(byoSourceTab)
        settingsCard.addView(sourcePickerRow)

        // --- Panel 1: Managed Default Relay (Paid · Zero-PII) ---
        managedPanel.addView(TextView(this).apply {
            text = "Instant 8-carrier relay on $DEFAULT_RELAY_HOST with zero email or account. Pay anonymously on Stripe, then tap Open in SkyMux App."
            setTextColor(Color.parseColor("#94A3B8"))
            textSize = 13f
            setPadding(0, 0, 0, dp(12))
        })

        val getPassBtn = Button(this).apply {
            text = "Get 24h Flight Pass ($4.99) →"
            isAllCaps = false
            textSize = 15f
            setTypeface(null, Typeface.BOLD)
            setTextColor(Color.WHITE)
            background = pillBg("#2563EB", 12)
            layoutParams = LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT,
                dp(48)
            ).apply { bottomMargin = dp(12) }
            setOnClickListener {
                try {
                    // Generate/reuse local 128-bit anonymous code and pass via URL fragment (#code=...)
                    // so it NEVER touches server HTTP logs and auto-activates when returning to the app!
                    val pendingCode = store.getOrCreatePendingAnonCode()
                    val encoded = Uri.encode(pendingCode)
                    val uri = Uri.parse("https://$DEFAULT_RELAY_HOST/pricing#code=$encoded")
                    showFeedback("Complete checkout in browser — switch back here to auto-connect!", isError = false)
                    startActivity(Intent(Intent.ACTION_VIEW, uri))
                } catch (_: Throwable) {
                    Toast.makeText(this@MainActivity, "Open https://$DEFAULT_RELAY_HOST/pricing", Toast.LENGTH_LONG).show()
                }
            }
        }
        managedPanel.addView(getPassBtn)

        managedPanel.addView(TextView(this).apply {
            text = "Already have an anonymous code?"
            setTextColor(Color.parseColor("#CBD5E1"))
            textSize = 12f
            setTypeface(null, Typeface.BOLD)
            setPadding(0, dp(2), 0, dp(6))
        })

        val anonInputRow = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
        }
        val anonCodeInput = EditText(this).apply {
            hint = "SKYMUX-XXXX-XXXX-..."
            setTextColor(Color.WHITE)
            setHintTextColor(Color.parseColor("#475569"))
            background = pillBg("#090D16", 12, "#2A3954")
            typeface = Typeface.MONOSPACE
            textSize = 13f
            setPadding(dp(12), dp(12), dp(12), dp(12))
            isSingleLine = true
            layoutParams = LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f).apply {
                marginEnd = dp(8)
            }
        }
        val pasteAnonBtn = TextView(this).apply {
            text = "📋 Paste"
            setTextColor(Color.parseColor("#93C5FD"))
            textSize = 13f
            setTypeface(null, Typeface.BOLD)
            background = pillBg("#1E293B", 10, "#334155")
            setPadding(dp(12), dp(12), dp(12), dp(12))
            setOnClickListener {
                val cm = getSystemService(CLIPBOARD_SERVICE) as? ClipboardManager
                val clip = cm?.primaryClip?.getItemAt(0)?.coerceToText(this@MainActivity)?.toString()?.trim()
                if (!clip.isNullOrEmpty()) {
                    anonCodeInput.setText(clip)
                    if (clip.uppercase(Locale.US).startsWith("SKYMUX-")) {
                        activateAnonymousCode(clip)
                    }
                } else {
                    Toast.makeText(this@MainActivity, "Clipboard is empty", Toast.LENGTH_SHORT).show()
                }
            }
        }
        anonInputRow.addView(anonCodeInput)
        anonInputRow.addView(pasteAnonBtn)
        managedPanel.addView(anonInputRow)

        val activatePassBtn = Button(this).apply {
            text = "Activate & Connect Default Relay"
            isAllCaps = false
            textSize = 14f
            setTypeface(null, Typeface.BOLD)
            setTextColor(Color.WHITE)
            background = pillBg("#059669", 12)
            layoutParams = LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT,
                dp(46)
            ).apply { topMargin = dp(10) }
            setOnClickListener {
                activateAnonymousCode(anonCodeInput.text?.toString().orEmpty().trim())
            }
        }
        managedPanel.addView(activatePassBtn)
        settingsCard.addView(managedPanel)

        // --- Panel 2: Bring Your Own Relay (Free Forever) ---
        byoPanel.addView(TextView(this).apply {
            text = "Self-host `skymux relay-ws` on your own VPS or server for free. Run `skymux pair-code` and enter the 6 digits below."
            setTextColor(Color.parseColor("#94A3B8"))
            textSize = 13f
            setPadding(0, 0, 0, dp(12))
        })

        pairCodeInput = EditText(this).apply {
            hint = "482-917"
            setTextColor(Color.WHITE)
            setHintTextColor(Color.parseColor("#475569"))
            background = pillBg("#090D16", 12, "#2A3954")
            typeface = Typeface.MONOSPACE
            textSize = 26f
            gravity = Gravity.CENTER
            letterSpacing = 0.2f
            setPadding(dp(16), dp(14), dp(16), dp(14))
            isSingleLine = true
            inputType = InputType.TYPE_CLASS_NUMBER
            filters = arrayOf(InputFilter.LengthFilter(7))
            addTextChangedListener(object : TextWatcher {
                override fun beforeTextChanged(s: CharSequence?, start: Int, count: Int, after: Int) {}
                override fun onTextChanged(s: CharSequence?, start: Int, before: Int, count: Int) {}
                override fun afterTextChanged(s: Editable?) {
                    val digits = s?.toString().orEmpty().filter { it.isDigit() }
                    if (digits.length == 6 && !isClaimingCode) {
                        claimPairingCode(currentRelayHost(), digits)
                    }
                }
            })
        }
        byoPanel.addView(pairCodeInput)

        val defaultHost = existingConfig?.let { relayHostLabel(it.relay) } ?: DEFAULT_RELAY_HOST
        pairRelayHostLabel = TextView(this).apply {
            text = "Relay: $defaultHost  ·  Change"
            setTextColor(Color.parseColor("#64748B"))
            textSize = 12f
            gravity = Gravity.CENTER
            setPadding(0, dp(10), 0, dp(4))
            setOnClickListener {
                relayHostEditVisible = !relayHostEditVisible
                pairRelayHostRow.visibility = if (relayHostEditVisible) View.VISIBLE else View.GONE
            }
        }
        byoPanel.addView(pairRelayHostLabel)

        pairRelayHostRow = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            visibility = View.GONE
            setPadding(0, dp(4), 0, dp(6))
        }
        pairRelayHostInput = EditText(this).apply {
            setText(defaultHost)
            hint = DEFAULT_RELAY_HOST
            setTextColor(Color.WHITE)
            setHintTextColor(Color.parseColor("#64748B"))
            background = pillBg("#090D16", 10, "#24324B")
            setPadding(dp(12), dp(10), dp(12), dp(10))
            textSize = 14f
            isSingleLine = true
            inputType = InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_VARIATION_URI
        }
        pairRelayHostRow.addView(pairRelayHostInput)
        byoPanel.addView(pairRelayHostRow)

        pairCodeBtn = Button(this).apply {
            text = "Pair & Connect"
            isAllCaps = false
            textSize = 16f
            setTypeface(null, Typeface.BOLD)
            setTextColor(Color.WHITE)
            background = pillBg("#059669", 12)
            layoutParams = LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT,
                dp(50)
            ).apply { topMargin = dp(10) }
            setOnClickListener {
                val digits = pairCodeInput.text.toString().filter { it.isDigit() }
                if (digits.length != 6) {
                    showFeedback("Enter all 6 digits from `skymux pair-code`.", isError = true)
                } else {
                    claimPairingCode(currentRelayHost(), digits)
                }
            }
        }
        byoPanel.addView(pairCodeBtn)
        settingsCard.addView(byoPanel)
        selectRelaySource(true)

        saveFeedback = TextView(this).apply {
            text = ""
            setTextColor(Color.parseColor("#34D399"))
            textSize = 13f
            gravity = Gravity.CENTER
            setPadding(0, dp(10), 0, dp(4))
            visibility = View.GONE
        }
        settingsCard.addView(saveFeedback)

        // --- Advanced Manual / JSON / Diagnostics (collapsed by default) ---
        advancedToggleBtn = TextView(this).apply {
            text = "Advanced setup & diagnostics ▾"
            setTextColor(Color.parseColor("#60A5FA"))
            textSize = 13f
            gravity = Gravity.CENTER
            setPadding(0, dp(16), 0, dp(4))
            setOnClickListener {
                advancedVisible = !advancedVisible
                advancedSection.visibility = if (advancedVisible) View.VISIBLE else View.GONE
                text = if (advancedVisible) "Hide advanced setup & diagnostics ▴" else "Advanced setup & diagnostics ▾"
            }
        }
        settingsCard.addView(advancedToggleBtn)

        advancedSection = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            visibility = View.GONE
            setPadding(0, dp(10), 0, 0)
        }

        advancedSection.addView(fieldLabel("Manual Relay URL"))
        relayUrlInput = EditText(this).apply {
            setText(existingConfig?.relay ?: DEFAULT_RELAY_URL)
            hint = DEFAULT_RELAY_URL
            setTextColor(Color.WHITE)
            setHintTextColor(Color.parseColor("#64748B"))
            background = pillBg("#090D16", 10, "#24324B")
            setPadding(dp(12), dp(10), dp(12), dp(10))
            textSize = 13f
            isSingleLine = true
            inputType = InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_VARIATION_URI
        }
        advancedSection.addView(relayUrlInput)

        advancedSection.addView(fieldLabel("Manual Auth Token"))
        val tokenRow = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
        }
        authTokenInput = EditText(this).apply {
            hint = "Paste secret token"
            setTextColor(Color.WHITE)
            setHintTextColor(Color.parseColor("#64748B"))
            background = pillBg("#090D16", 10, "#24324B")
            setPadding(dp(12), dp(10), dp(12), dp(10))
            textSize = 13f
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
            setPadding(dp(12), dp(8), dp(12), dp(8))
            layoutParams = LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.WRAP_CONTENT,
                ViewGroup.LayoutParams.WRAP_CONTENT
            ).apply { marginStart = dp(8) }
            setOnClickListener { pasteIntoTokenField() }
        }
        tokenRow.addView(pasteBtn)
        advancedSection.addView(tokenRow)

        val saveSimpleBtn = Button(this).apply {
            text = "Save Manual Relay"
            isAllCaps = false
            setTextColor(Color.WHITE)
            background = pillBg("#1D4ED8", 10)
            layoutParams = LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT,
                dp(42)
            ).apply { topMargin = dp(10) }
            setOnClickListener { saveSimpleRelay() }
        }
        advancedSection.addView(saveSimpleBtn)

        advancedSection.addView(fieldLabel("Or Paste JSON / mTLS Bundle"))
        jsonInput = EditText(this).apply {
            hint = """{"relay":"wss://skymux.replit.app/mux","auth_token":"..."}"""
            setTextColor(Color.WHITE)
            setHintTextColor(Color.parseColor("#64748B"))
            background = pillBg("#090D16", 10, "#24324B")
            minLines = 2
            maxLines = 4
            textSize = 12f
            setPadding(dp(12), dp(10), dp(12), dp(10))
            inputType = InputType.TYPE_CLASS_TEXT or
                InputType.TYPE_TEXT_FLAG_MULTI_LINE or
                InputType.TYPE_TEXT_FLAG_NO_SUGGESTIONS
        }
        advancedSection.addView(jsonInput)

        val saveJsonBtn = Button(this).apply {
            text = "Import JSON Bundle"
            isAllCaps = false
            setTextColor(Color.WHITE)
            background = pillBg("#1E293B", 10, "#334155")
            layoutParams = LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT,
                dp(40)
            ).apply { topMargin = dp(8) }
            setOnClickListener { importPairingBundle() }
        }
        advancedSection.addView(saveJsonBtn)

        val edgeToggle = CheckBox(this).apply {
            text = "Enable local 1-RTT Edge listener (127.0.0.1:8081)"
            setTextColor(Color.parseColor("#CBD5E1"))
            textSize = 13f
            isChecked = store.isEdgeEnabled()
            setPadding(0, dp(12), 0, 0)
            setOnCheckedChangeListener { _, checked ->
                store.setEdgeEnabled(checked)
            }
        }
        advancedSection.addView(edgeToggle)

        val diagRow = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            layoutParams = LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT,
                ViewGroup.LayoutParams.WRAP_CONTENT
            ).apply { topMargin = dp(10) }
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
        advancedSection.addView(diagRow)

        probeView = TextView(this).apply {
            text = ""
            setTextColor(Color.parseColor("#94A3B8"))
            typeface = Typeface.MONOSPACE
            textSize = 11f
            setPadding(0, dp(10), 0, 0)
            visibility = View.GONE
        }
        advancedSection.addView(probeView)
        settingsCard.addView(advancedSection)

        root.addView(settingsCard)

        mainScrollView = ScrollView(this).apply {
            setBackgroundColor(Color.parseColor(COLOR_BG))
            isFillViewport = true
            addView(root)
        }
        setContentView(mainScrollView)

        shakeReporter = ShakeBugReporter(
            activity = this,
            io = io,
            relayHostProvider = { currentRelayHost() },
            payloadProvider = { note ->
                AppLogBuffer.collectAnonymizedReport(
                    context = this,
                    appVersion = APP_VERSION,
                    mode = store.getMode(),
                    hasRelay = store.hasRelay(),
                    vpnState = SkyMuxVpnService.currentState.name,
                    lastError = SkyMuxVpnService.lastServiceError,
                    flightContext = detectedFlight,
                    userNote = note,
                )
            },
        )

        renderModeTabs()
        handleDeepLinkIntent(intent)
        runFlightDetection()

        if (AppLogBuffer.readLastCrash(this) != null) {
            AppLogBuffer.log("UI", "Previous crash trace found on startup")
            mainHandler.postDelayed({ shakeReporter.showReportDialog(triggeredByShake = false) }, 600L)
        }
    }

    private fun runFlightDetection() {
        flightBanner.text = "Detecting cabin Wi-Fi & satellite provider..."
        io.execute {
            val ctx = try {
                FlightDetector.detect()
            } catch (_: Throwable) {
                FlightContext()
            }
            detectedFlight = ctx
            mainHandler.post {
                val badge = ctx.summaryBadge()
                val rec = ctx.recommendation()
                flightBanner.text = if (rec.isNotEmpty()) "$badge\n$rec" else "$badge  ·  ↻"
                flightBanner.setTextColor(
                    Color.parseColor(if (ctx.isGeoSatellite || ctx.airline != null) "#34D399" else "#93C5FD")
                )
            }
        }
    }

    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        setIntent(intent)
        handleDeepLinkIntent(intent)
    }

    private fun selectMode(mode: String) {
        if (mode == CredentialStore.MODE_RELAY && !store.hasRelay()) {
            settingsVisible = true
            settingsCard.visibility = View.VISIBLE
            showFeedback("Choose Managed Relay ($4.99 · Zero-PII) or Bring Your Own Relay (Free) below.", isError = false)
            mainScrollView.post { mainScrollView.smoothScrollTo(0, settingsCard.top) }
            return
        }
        val prevMode = store.getMode()
        store.setMode(mode)
        renderModeTabs()

        // If VPN is currently running and mode changed, smoothly restart in the new mode!
        val st = SkyMuxVpnService.currentState
        if (prevMode != mode && (st == SkyMuxVpnService.State.CONNECTED || st == SkyMuxVpnService.State.CONNECTING)) {
            requestAndStartVpn()
        }
    }

    private fun renderModeTabs() {
        val isDirect = store.getMode() == CredentialStore.MODE_DIRECT || !store.hasRelay()
        if (isDirect) {
            directTabBtn.background = pillBg("#1E293B", 20, "#334155")
            directTabBtn.setTextColor(Color.WHITE)
            relayTabBtn.background = null
            relayTabBtn.setTextColor(Color.parseColor("#64748B"))
            relayPill.text = "No relay needed · DNS cache + hedged TCP retry"
        } else {
            relayTabBtn.background = pillBg("#065F46", 20, "#10B981")
            relayTabBtn.setTextColor(Color.WHITE)
            directTabBtn.background = null
            directTabBtn.setTextColor(Color.parseColor("#64748B"))
            val host = try {
                store.loadConfig()?.let { relayHostLabel(it.relay) }
            } catch (_: Throwable) {
                null
            }
            relayPill.text = host?.let { "Relay: $it · 8 racing carriers" } ?: "Relay Mode"
        }
    }

    private fun activateAnonymousCode(code: String, silentIfInactive: Boolean = false) {
        if (!code.uppercase(Locale.US).startsWith("SKYMUX-") || code.length < 16) {
            if (!silentIfInactive) {
                Toast.makeText(this, "Enter a valid SKYMUX-... anonymous code", Toast.LENGTH_SHORT).show()
            }
            return
        }
        if (!silentIfInactive) {
            Toast.makeText(this, "Verifying anonymous pass...", Toast.LENGTH_SHORT).show()
        }
        io.execute {
            try {
                val url = URL("https://$DEFAULT_RELAY_HOST/api/billing/status")
                val conn = (url.openConnection() as HttpURLConnection).apply {
                    requestMethod = "GET"
                    connectTimeout = 10_000
                    readTimeout = 10_000
                    setRequestProperty("X-SkyMux-Account", code)
                }
                val respCode = conn.responseCode
                val body = (if (respCode in 200..299) conn.inputStream else conn.errorStream)
                    ?.bufferedReader(Charsets.UTF_8)?.use { it.readText() }.orEmpty()
                conn.disconnect()
                val json = JSONObject(body)
                val active = json.optBoolean("active", false)
                val tier = json.optString("plan_tier", "free")
                if (!active) {
                    if (!silentIfInactive) {
                        runOnUiThread {
                            Toast.makeText(
                                this,
                                "Code recognized ($tier) — complete payment on /pricing to activate",
                                Toast.LENGTH_LONG
                            ).show()
                        }
                    }
                    return@execute
                }
                store.clearPendingAnonCode()
                val saved = store.saveWsPairing(
                    "wss://$DEFAULT_RELAY_HOST/mux",
                    DEFAULT_RELAY_HOST,
                    code,
                    null
                )
                runOnUiThread {
                    Toast.makeText(this, "Default Relay activated ($tier)!", Toast.LENGTH_SHORT).show()
                    onRelaySaved(saved.relay, autoConnect = true)
                    settingsBtn.text = "● Default Relay"
                    settingsBtn.setTextColor(Color.parseColor("#34D399"))
                }
            } catch (t: Throwable) {
                AppLogBuffer.log("BILLING", "activateAnonymousCode error: ${t.message}")
                if (!silentIfInactive) {
                    runOnUiThread {
                        Toast.makeText(this, "Verification failed: ${t.message}", Toast.LENGTH_LONG).show()
                    }
                }
            }
        }
    }

    private fun handleDeepLinkIntent(intent: Intent?) {
        val data: Uri = intent?.data ?: return
        if (!data.scheme.equals("skymux", ignoreCase = true)) return

        if (data.host.equals("activate", ignoreCase = true)) {
            val code = data.getQueryParameter("code")?.trim().orEmpty()
            if (code.isNotEmpty()) {
                confirmDeepLink(
                    title = "Use this SkyMux pass?",
                    message = "A link wants to replace the relay on this phone with a pass on $DEFAULT_RELAY_HOST.",
                    action = "Use Pass",
                ) { activateAnonymousCode(code) }
            }
            return
        }

        if (!data.host.equals("pair", ignoreCase = true)) return

        val code = data.getQueryParameter("code")?.filter { it.isDigit() }.orEmpty()
        val relayParam = data.getQueryParameter("relay")?.trim().orEmpty()
        val host = if (relayParam.isNotEmpty()) normalizeRelayHost(relayParam) else currentRelayHost()
        if (host.isEmpty()) return
        confirmDeepLink(
            title = "Pair with $host?",
            message = "This phone's traffic will go through $host, which can see the sites you visit. " +
                "Continue only if you or someone you trust runs this relay.",
            action = "Pair",
        ) {
            pairRelayHostInput.setText(host)
            pairRelayHostLabel.text = "Relay: $host  ·  Change"
            if (code.length == 6) {
                settingsVisible = true
                settingsCard.visibility = View.VISIBLE
                pairCodeInput.setText(code)
                claimPairingCode(host, code)
            }
        }
    }

    /**
     * Any web page or app can open a `skymux://` link, and acting on one reroutes all traffic.
     * Nothing from a link may take effect until the person has seen where it leads and agreed.
     */
    private fun confirmDeepLink(title: String, message: String, action: String, onConfirm: () -> Unit) {
        AlertDialog.Builder(this)
            .setTitle(title)
            .setMessage(message)
            .setPositiveButton(action) { _, _ -> onConfirm() }
            .setNegativeButton("Cancel", null)
            .show()
    }

    private fun currentRelayHost(): String {
        val typed = pairRelayHostInput.text.toString().trim()
        return normalizeRelayHost(typed.ifEmpty { DEFAULT_RELAY_HOST })
    }

    private fun normalizeRelayHost(raw: String): String {
        val trimmed = raw.trim()
        if (trimmed.contains("://")) {
            return try {
                val u = URI(trimmed)
                val h = u.host ?: trimmed
                if (u.port > 0) "$h:${u.port}" else h
            } catch (_: Throwable) {
                trimmed
            }
        }
        return trimmed.substringBefore("/")
    }

    private fun claimPairingCode(relayHost: String, digits: String) {
        if (isClaimingCode) return
        val host = normalizeRelayHost(relayHost)
        if (host.isBlank()) {
            showFeedback("Relay host is required.", isError = true)
            return
        }
        isClaimingCode = true
        pairCodeBtn.isEnabled = false
        pairCodeBtn.text = "Pairing..."
        showFeedback("Exchanging code with $host...", isError = false)

        io.execute {
            try {
                val endpoint = URL("https://$host/pair/claim")
                val conn = (endpoint.openConnection() as HttpURLConnection).apply {
                    requestMethod = "POST"
                    connectTimeout = 10_000
                    readTimeout = 10_000
                    doOutput = true
                    setRequestProperty("Content-Type", "application/json")
                    if (this is HttpsURLConnection) {
                        // Uses system HTTPS verification for the relay host
                    }
                }
                val reqBody = JSONObject().put("code", digits).toString()
                OutputStreamWriter(conn.outputStream, Charsets.UTF_8).use { it.write(reqBody) }

                val status = conn.responseCode
                val stream = if (status in 200..299) conn.inputStream else conn.errorStream
                val respText = stream?.bufferedReader(Charsets.UTF_8)?.use { it.readText() }.orEmpty()
                conn.disconnect()

                if (status !in 200..299) {
                    val errMsg = try {
                        JSONObject(respText).optString("error", "Pairing failed (HTTP $status)")
                    } catch (_: Throwable) {
                        "Pairing failed (HTTP $status)"
                    }
                    throw IllegalStateException(errMsg)
                }

                val resp = JSONObject(respText)
                val token = resp.getString("auth_token")
                val wsPath = resp.optString("ws_path", "/mux").ifBlank { "/mux" }
                val wssUrl = "wss://$host$wsPath"
                val sniHost = host.substringBefore(":")
                val saved = store.saveWsPairing(wssUrl, sniHost, token, null)

                mainHandler.post {
                    isClaimingCode = false
                    pairCodeBtn.isEnabled = true
                    pairCodeBtn.text = "Pair & Connect"
                    pairCodeInput.text?.clear()
                    relayUrlInput.setText(saved.relay)
                    onRelaySaved(saved.relay, autoConnect = true)
                }
            } catch (t: Throwable) {
                mainHandler.post {
                    isClaimingCode = false
                    pairCodeBtn.isEnabled = true
                    pairCodeBtn.text = "Pair & Connect"
                    showFeedback(t.message ?: "Could not claim pairing code", isError = true)
                }
            }
        }
    }

    private fun sectionLabel(text: String) = TextView(this).apply {
        this.text = text
        setTextColor(Color.parseColor("#F8FAFC"))
        textSize = 16f
        setTypeface(null, Typeface.BOLD)
        setPadding(0, 0, 0, dp(6))
    }

    private fun fieldLabel(text: String) = TextView(this).apply {
        this.text = text
        setTextColor(Color.parseColor("#94A3B8"))
        textSize = 12f
        setPadding(0, dp(10), 0, dp(4))
    }

    override fun onResume() {
        super.onResume()
        renderModeTabs()
        shakeReporter.register()
        mainHandler.post(statusPoller)
        // Zero-copy-paste auto-activation: if user just returned from Stripe Checkout, check pending code!
        val pending = store.getPendingAnonCode()
        if (pending != null) {
            activateAnonymousCode(pending, silentIfInactive = true)
        }
    }

    override fun onPause() {
        shakeReporter.unregister()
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

        if (pasted.startsWith("{") && pasted.endsWith("}")) {
            try {
                val obj = JSONObject(pasted)
                val r = obj.optString("relay", "").trim()
                val t = obj.optString("auth_token", "").trim()
                if (r.isNotEmpty()) relayUrlInput.setText(r)
                if (t.isNotEmpty()) authTokenInput.setText(t)
                showFeedback("Extracted relay & token from clipboard JSON.", isError = false)
                return
            } catch (_: Throwable) {
            }
        }
        authTokenInput.setText(pasted)
        showFeedback("Token pasted.", isError = false)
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
                "Relay URL must start with wss://"
            }
            val host = URI(relay).host ?: "localhost"
            val saved = store.saveWsPairing(relay, host, tokenRaw, null)
            authTokenInput.text?.clear()
            onRelaySaved(saved.relay, autoConnect = true)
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
                onRelaySaved(saved.relay, autoConnect = true)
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
                onRelaySaved(saved.relay, autoConnect = true)
            }
        } catch (t: Throwable) {
            showFeedback("Invalid JSON: ${t.message}", isError = true)
        }
    }

    private fun onRelaySaved(relay: String, autoConnect: Boolean) {
        val host = relayHostLabel(relay)
        pairRelayHostLabel.text = "Relay: $host  ·  Change"
        settingsBtn.text = "● Relay Paired"
        settingsBtn.setTextColor(Color.parseColor("#34D399"))
        settingsVisible = false
        settingsCard.visibility = View.GONE
        saveFeedback.visibility = View.GONE
        renderModeTabs()

        if (autoConnect) {
            requestAndStartVpn()
        }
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
        val isDirect = store.getMode() == CredentialStore.MODE_DIRECT || !store.hasRelay()
        if (!isDirect) {
            val config = try {
                store.loadConfig()
            } catch (t: Throwable) {
                settingsVisible = true
                settingsCard.visibility = View.VISIBLE
                showFeedback("Stored credentials error: ${t.message}. Re-pair with a 6-digit code.", isError = true)
                return
            }
            if (config == null) {
                settingsVisible = true
                settingsCard.visibility = View.VISIBLE
                showFeedback("Enter a 6-digit pairing code to connect to a relay.", isError = true)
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
        }

        val prep = VpnService.prepare(this)
        if (prep != null) {
            vpnLauncher.launch(prep)
        } else {
            startVpnServiceNow()
        }
    }

    private fun startVpnServiceNow() {
        val isDirect = store.getMode() == CredentialStore.MODE_DIRECT || !store.hasRelay()
        SkyMuxVpnService.currentState = SkyMuxVpnService.State.CONNECTING
        SkyMuxVpnService.lastServiceError = null
        renderHeroState(
            title = "Connecting...",
            subtitle = if (isDirect) "Starting local DNS cache & hedged dialer..." else "Opening 8 multiplexed carriers...",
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
            errorReportBtn.visibility = View.VISIBLE
            val err = SkyMuxVpnService.lastServiceError ?: "Unknown VPN error"
            renderHeroState(
                title = "Connection Failed",
                subtitle = err,
                accent = COLOR_RED,
                isOn = false,
            )
            return
        }
        errorReportBtn.visibility = View.GONE

        if (raw == null) {
            if (svcState == SkyMuxVpnService.State.CONNECTING) {
                telemetryCard.visibility = View.VISIBLE
                renderHeroState(
                    title = "Connecting...",
                    subtitle = "Starting accelerator...",
                    accent = COLOR_AMBER,
                    isOn = true,
                )
            } else {
                telemetryCard.visibility = View.GONE
                val isDirect = store.getMode() == CredentialStore.MODE_DIRECT || !store.hasRelay()
                renderHeroState(
                    title = "Disconnected",
                    subtitle = if (isDirect) {
                        "Tap the switch for instant Direct acceleration"
                    } else {
                        "Tap the switch to connect 8 relay carriers"
                    },
                    accent = COLOR_SLATE,
                    isOn = false,
                )
            }
            return
        }

        try {
            val m = JSONObject(raw)
            val mode = m.optString("mode", "relay")
            val rtt = m.optDouble("avg_rtt_ms", 0.0)
            val wins = m.optLong("hedged_failovers", 0)
            val txKb = m.optLong("bytes_tx", 0) / 1024
            val rxKb = m.optLong("bytes_rx", 0) / 1024

            telemetryCard.visibility = View.VISIBLE
            if (mode == "direct") {
                val dnsHits = m.optLong("dns_cache_hits", 0)
                val streams = m.optLong("total_streams_opened", 0)
                carrierDotsRow.visibility = View.GONE
                quickProbeBtn.visibility = View.GONE
                val struggling = rtt >= 350.0 || wins >= 3L
                if (!store.hasRelay() && struggling) {
                    upgradeHint.text = String.format(
                        Locale.US,
                        "🛰 Satellite lag detected (%.0f ms RTT · %d stalls) — Tap to enable ⚡ 8× Turbo Boost",
                        rtt, wins
                    )
                    upgradeHint.setTextColor(Color.parseColor("#FBBF24"))
                    upgradeHint.visibility = View.VISIBLE
                } else if (!store.hasRelay()) {
                    upgradeHint.text = "Direct Mode works with no server · Need 8× speed? Tap ⚡ 8× Turbo Boost"
                    upgradeHint.setTextColor(Color.parseColor("#93C5FD"))
                    upgradeHint.visibility = View.VISIBLE
                } else {
                    upgradeHint.visibility = View.GONE
                }
                telemetrySummary.text = String.format(
                    Locale.US,
                    "Direct Mode  ·  %d DNS hits  ·  %d hedged saves\n%d connections  ·  %.0f ms connect  ·  ↑%d KB / ↓%d KB",
                    dnsHits, wins, streams, rtt, txKb, rxKb
                )
                renderHeroState(
                    title = "Connected (Direct)",
                    subtitle = "Standalone acceleration active · No server required",
                    accent = COLOR_BLUE,
                    isOn = true,
                )
                return
            }

            // Relay Mode (8 multiplexed carriers)
            carrierDotsRow.visibility = View.VISIBLE
            quickProbeBtn.visibility = View.VISIBLE
            upgradeHint.visibility = View.GONE
            val live = m.optInt("live_carriers", 0)
            val healthy = m.optInt("healthy_carriers", 0)
            val target = m.optInt("target_carriers", 8)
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
                    title = "Connected (8× Relay)",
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
        val runningText = "Running 3x interleaved Direct vs SkyMux probe..."
        probeView.visibility = View.VISIBLE
        probeView.text = runningText
        quickProbeOutput.visibility = View.VISIBLE
        quickProbeOutput.text = runningText
        io.execute {
            try {
                val body = SkyMuxBridge.runAbProbe(null, 3)
                if (body == null) {
                    val err = try { SkyMuxBridge.lastError() } catch (_: Throwable) { null }
                    val msg = err?.takeIf { it.isNotBlank() } ?: "Connect in Relay Mode first"
                    mainHandler.post {
                        probeView.text = "Probe failed: $msg"
                        quickProbeOutput.text = "Probe failed: $msg"
                    }
                    return@execute
                }
                val d = JSONObject(body)
                val direct = d.getJSONObject("baseline_direct")
                val socks = d.getJSONObject("skymux_socks_e2e")
                val flightTag = detectedFlight?.summaryBadge()?.takeIf { it.isNotBlank() }
                val summary = buildString {
                    if (flightTag != null) appendLine(flightTag)
                    appendLine("Direct : p50=${direct.optDouble("p50_ms")}ms (${direct.optInt("ok")}/${direct.optInt("total")})")
                    appendLine("SkyMux : p50=${socks.optDouble("p50_ms")}ms (${socks.optInt("ok")}/${socks.optInt("total")}) [${d.opt("socks_vs_direct_speedup")}x]")
                }.trimEnd()
                mainHandler.post {
                    probeView.text = summary
                    quickProbeOutput.text = summary
                }
            } catch (t: Throwable) {
                mainHandler.post {
                    probeView.text = "Probe error: ${t.message}"
                    quickProbeOutput.text = "Probe error: ${t.message}"
                }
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
            put("flight_context", detectedFlight?.toJson() ?: JSONObject.NULL)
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
        private const val APP_VERSION = "0.6.7"
        private const val DEFAULT_RELAY_HOST = "skymux.replit.app"
        private const val DEFAULT_RELAY_URL = "wss://skymux.replit.app/mux"
        private const val COLOR_BG = "#090D16"
        private const val COLOR_SLATE = "#1E293B"
        private const val COLOR_AMBER = "#D97706"
        private const val COLOR_BLUE = "#2563EB"
        private const val COLOR_GREEN = "#059669"
        private const val COLOR_RED = "#B91C1C"
    }
}
