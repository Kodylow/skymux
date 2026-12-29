package dev.skymux.screens

import android.annotation.SuppressLint
import android.content.Intent
import android.graphics.drawable.Drawable
import android.graphics.drawable.LayerDrawable
import android.net.ConnectivityManager
import android.net.Network
import android.net.NetworkCapabilities
import android.os.Build
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.os.SystemClock
import android.view.Gravity
import android.view.HapticFeedbackConstants
import android.view.View
import android.widget.Button
import android.widget.Switch
import android.widget.TextView
import dev.skymux.BuildConfig
import dev.skymux.R
import dev.skymux.background.Components
import dev.skymux.background.FlightAlarm
import dev.skymux.background.FlightAssist
import dev.skymux.engine.EngineStatus
import dev.skymux.engine.SkyMuxBridge
import dev.skymux.engine.VpnState
import dev.skymux.flight.FlightMemory
import dev.skymux.state.AppLogBuffer
import dev.skymux.state.AppPrefs
import dev.skymux.state.BoostSetup
import dev.skymux.state.BounceFilter
import dev.skymux.state.CredentialStore
import dev.skymux.state.CurrentFlight
import dev.skymux.state.EarlyStart
import dev.skymux.state.Engine
import dev.skymux.state.Express
import dev.skymux.state.HomeInputs
import dev.skymux.state.HomeState
import dev.skymux.state.HomeStateTracker
import dev.skymux.state.Internet
import dev.skymux.state.PageCheck
import dev.skymux.state.Pages
import dev.skymux.state.SavedPages
import dev.skymux.state.SetupLink
import dev.skymux.state.isSkyMuxServer
import dev.skymux.state.savedServerName

/** One switch and one sentence. Everything else is a tap away. */
class MainActivity : Page() {
    private val main = Handler(Looper.getMainLooper())
    private val poll = Runnable { refresh() }
    private val store by lazy { CredentialStore(this) }
    private val prefs by lazy { AppPrefs(this) }

    private lateinit var switch: Switch
    private lateinit var boostSwitch: Switch
    private lateinit var shake: ShakeDetector
    private var visible = false
    private var hasSavedPages = false
    private var shownState: HomeState? = null

    /** True while code, not a finger, is moving a switch. */
    private var rendering = false

    private var preparedOn: Network? = null

    /** The consent screen or Android's own prompt is in front, and the answer is likely yes. */
    private var isAsking = false

    private val internet = object : ConnectivityManager.NetworkCallback() {
        override fun onCapabilitiesChanged(network: Network, caps: NetworkCapabilities) {
            main.post {
                CurrentFlight.lookUp(network) { showPlace() }
                refresh()
                prepareOn(network)
            }
        }

        override fun onLost(network: Network) {
            main.post {
                refresh()
                EarlyStart.networkChanged(SkyMuxBridge.NETWORK_LOST)
            }
        }
    }

    @SuppressLint("ClickableViewAccessibility") // The switch still handles every touch that it is given.
    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        AppLogBuffer.installCrashHandler(this)
        AppLogBuffer.log("UI", "MainActivity.onCreate sdk=${Build.VERSION.SDK_INT} model=${Build.MODEL}")
        setContentView(R.layout.activity_main)
        fitSystemBars()

        shake = ShakeDetector(this) { open(ReportActivity::class.java) }
        switch = findViewById(R.id.main_switch)
        boostSwitch = findViewById(R.id.boost_switch)
        switch.setOnCheckedChangeListener { _, on -> if (!rendering) if (on) turnOn() else turnOff() }
        // A finger that bounces would undo its own tap.
        val bounce = BounceFilter()
        switch.setOnTouchListener { _, touch -> bounce.ignores(touch.actionMasked, touch.eventTime) }
        boostSwitch.setOnCheckedChangeListener { _, on -> if (!rendering) setBoost(on) }
        onTap(R.id.settings) { open(SettingsActivity::class.java) }
        onTap(R.id.boost_row) { open(BoostActivity::class.java) }
        onTap(R.id.fix_row) { open(FixActivity::class.java) }
        onTap(R.id.express_row) { open(SavedPagesActivity::class.java) }
        onTap(R.id.browse_row) { open(BrowserActivity::class.java) }
        onTap(R.id.crash_report) { open(ReportActivity::class.java) }
        onTap(R.id.crash_dismiss) {
            AppLogBuffer.clearLastCrash(this)
            showCrash()
        }
        onTap(R.id.share_yes) { answerSharing(true) }
        onTap(R.id.share_no) { answerSharing(false) }
        // A rotation or a return from Recents redelivers the old intent, which has been dealt with.
        val fresh = savedInstanceState == null && intent.flags and Intent.FLAG_ACTIVITY_LAUNCHED_FROM_HISTORY == 0
        if (fresh) handle(intent)
    }

    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        setIntent(intent)
        handle(intent)
    }

    private fun handle(intent: Intent) {
        if (intent.action == Components.ACTION_CONNECT) return turnOn()
        val data = intent.data ?: return
        if (data.isOpaque) return
        SetupLink.parse(data.scheme, data.host, data::getQueryParameter)?.let {
            startActivity(BoostActivity.fromLink(this, it))
        }
    }

    override fun onStart() {
        super.onStart()
        visible = true
        hasSavedPages = SavedPages.hasAny(this)
        if (hasSavedPages) SavedPages.load(this) // Also removes the kept ones that are too old.
        getSystemService(ConnectivityManager::class.java).registerDefaultNetworkCallback(internet)
        if (prefs.shakeToReport) shake.start()
        showCrash()
        showPlace()
        FlightAssist.forgetEnded(this)
        // The person is most likely back from the sign-in page.
        if (FlightMemory.isWaitingForSignIn(this)) FlightAlarm.checkNow(this)
        BoostSetup.listen(this) { if (it == BoostSetup.State.Done) boostIsReady() }
        // Someone who paid and then came straight here should not have to find the right screen.
        if (store.hasPendingAnonCode()) BoostSetup.checkPurchase(this, quiet = true)
        if (store.getMode() == CredentialStore.MODE_RELAY && prefs.passEndsAt == 0L) refreshPass()
        pageCheck.onAnswer = ::refresh
        preparedOn = null
        refresh()
    }

    override fun onStop() {
        visible = false
        pageCheck.onAnswer = {}
        if (!isAsking) EarlyStart.stop()
        main.removeCallbacks(poll)
        getSystemService(ConnectivityManager::class.java).unregisterNetworkCallback(internet)
        shake.stop()
        BoostSetup.stopListening(this)
        super.onStop()
    }

    // --- Turning on and off ---

    /** The network under the screen was found or has changed. */
    private fun prepareOn(network: Network) {
        when (preparedOn) {
            network -> return
            null -> if (!EarlyStart.prepare(this)) return
            else -> EarlyStart.networkChanged(SkyMuxBridge.NETWORK_CHANGED)
        }
        preparedOn = network
    }

    private fun turnOn() {
        if (ConsentActivity.isNeeded(this)) {
            isAsking = true
            @Suppress("DEPRECATION") // The replacement needs AndroidX.
            startActivityForResult(Intent(this, ConsentActivity::class.java), REQUEST_CONSENT)
            return
        }
        permissionRefused = false
        stoppingSince = NEVER
        tracker.restart()
        turnedOnAt = SystemClock.elapsedRealtime()
        announceResult = true
        when (FlightAssist.start(this)) {
            FlightAssist.StartResult.STARTED, FlightAssist.StartResult.WAITING_FOR_SIGN_IN -> Unit
            FlightAssist.StartResult.NEEDS_VPN_PERMISSION -> permissionRefused = true
            FlightAssist.StartResult.NEEDS_APP -> startActivity(BoostActivity.choose(this, broken = true))
        }
        refresh()
    }

    private fun turnOff() {
        permissionRefused = false
        FlightAssist.stop(this)
        // The service needs a moment to stop. Say so at once instead of flicking back to On.
        if (VpnState.isOn) stoppingSince = SystemClock.elapsedRealtime()
        refresh()
    }

    private fun setBoost(on: Boolean) {
        store.setMode(if (on) CredentialStore.MODE_RELAY else CredentialStore.MODE_DIRECT)
        // Whoever turns Boost off doesn't want its server to see them any longer.
        if (!on) EarlyStart.stop()
        if (VpnState.isOn) turnOn() else refresh()
    }

    private fun boostIsReady() {
        BoostSetup.reset()
        turnOn()
    }

    @Deprecated("Deprecated in Java")
    override fun onActivityResult(requestCode: Int, resultCode: Int, data: Intent?) {
        if (requestCode != REQUEST_CONSENT) return
        isAsking = false
        if (resultCode == RESULT_OK) {
            turnOn()
        } else {
            permissionRefused = true
            refresh()
        }
    }

    // --- Showing the state ---

    private fun refresh() {
        if (!visible) return
        Engine.read { engine ->
            if (!visible) return@read
            render(engine)
            main.removeCallbacks(poll)
            // The answer the person waits for is worth looking for more often.
            val isAwaited = lastState == HomeState.CONNECTING
            main.postDelayed(poll, if (isAwaited) REFRESH_AWAITED_MS else REFRESH_MS)
        }
    }

    private fun render(engine: EngineStatus?) {
        val boost = store.getMode() == CredentialStore.MODE_RELAY
        var service = VpnState.current
        if (SystemClock.elapsedRealtime() - stoppingSince < STOPPING_MS) {
            if (VpnState.isOn) service = VpnState.State.DISCONNECTED else stoppingSince = NEVER
        }
        val state = tracker.next(
            SystemClock.elapsedRealtime(),
            HomeInputs(
                service = service,
                internet = Internet.now(getSystemService(ConnectivityManager::class.java)),
                boost = boost,
                engine = engine,
                pages = checkPages(service, boostAnswers = boost && (engine?.healthy ?: 0) > 0),
                waitingForSignIn = FlightMemory.isWaitingForSignIn(this),
                permissionRefused = permissionRefused,
                takenOver = VpnState.takenOver,
                passEnded = boost && prefs.passEnded(),
            ),
        )
        show(state, isOn = service.isOn || state == HomeState.SIGN_IN)
        showBoost(state, boost)
        // Asked once, when Boost has just shown what it does.
        findViewById<View>(R.id.share_question).show(state == HomeState.BOOST && prefs.shareLearning == null)
        onChange(state)
    }

    private fun show(state: HomeState, isOn: Boolean) {
        rendering = true
        switch.isChecked = isOn
        rendering = false

        findViewById<TextView>(R.id.state_title).setTextOrHide(getString(state.title))
        findViewById<TextView>(R.id.state_text).setTextOrHide(textFor(state))
        if (state != shownState) {
            shownState = state
            // The thumb is where the person put it. The color comes only once SkyMux works.
            switch.trackTintList = getColorStateList(if (state.isLive) R.color.sky_live else R.color.sky_control_line)
            switch.thumbDrawable = thumb(state)
        }
        showAction(R.id.state_action, state.action, state)
        showAction(R.id.state_second_action, state.secondAction, state)
    }

    /** The switch's thumb, with the state's icon on it, so that nothing below moves when one appears. */
    private fun thumb(state: HomeState): Drawable {
        val thumb = getDrawable(R.drawable.switch_main_thumb)!!.mutate() as LayerDrawable
        if (state.icon == 0) return thumb
        val icon = getDrawable(state.icon)!!.mutate()
        icon.setTint(getColor(state.iconColor))
        thumb.addLayer(icon).let {
            thumb.setLayerGravity(it, Gravity.CENTER)
            thumb.setLayerSize(it, dp(ICON_DP), dp(ICON_DP))
        }
        return thumb
    }

    /** Nothing where the title says it all. */
    private fun textFor(state: HomeState): String? = when {
        state.text != 0 -> getString(state.text)
        state == HomeState.CONNECTING && SystemClock.elapsedRealtime() - turnedOnAt >= NO_ANSWER_MS ->
            getString(R.string.state_connecting_long)
        else -> null
    }

    private fun showAction(id: Int, label: Int, state: HomeState) {
        // Google Play builds can't lead to a purchase, so "Get another" opens the pass code form.
        val button = findViewById<Button>(id)
        val text = if (label == R.string.get_another && BuildConfig.PLAY_STORE) R.string.have_pass_code else label
        button.setTextOrHide(if (text == 0) null else getString(text))
        button.setOnClickListener { act(state, label) }
    }

    private fun act(state: HomeState, label: Int) {
        when {
            label == R.string.get_another || label == R.string.state_refused_action -> startActivity(BoostActivity.choose(this))
            label == R.string.continue_without_boost -> setBoost(false)
            state == HomeState.STUCK -> turnOff()
            state == HomeState.SIGN_IN -> openWeb(SIGN_IN_URL)
            state == HomeState.SLOW -> if (store.hasRelay()) setBoost(true) else open(BoostActivity::class.java)
            else -> turnOn()
        }
    }

    private fun showBoost(state: HomeState, boost: Boolean) {
        val row = findViewById<RowView>(R.id.boost_row)
        val isSetUp = store.hasRelay()
        // One offer at a time: the main message already says "Try Boost".
        row.show(state != HomeState.SLOW)
        row.setTitle(if (isSetUp) R.string.boost else R.string.get_boost)
        row.summary = when {
            store.hasPendingAnonCode() -> getString(R.string.boost_waiting)
            isSetUp -> prefs.passTimeLeft(this) ?: savedServerName(this)
            else -> getString(R.string.boost_for_slow)
        }
        row.opensScreen = !isSetUp
        // Rows that can't work right now would only be in the way.
        findViewById<View>(R.id.express_row).show(
            hasSavedPages || (state == HomeState.BOOST && Express.isAllowed(store.relayAddress())),
        )
        rendering = true
        boostSwitch.show(isSetUp)
        boostSwitch.isChecked = boost
        rendering = false
    }

    /** Reacts once to each change, and only to what the person is waiting for. */
    private fun onChange(state: HomeState) {
        if (state == lastState) return
        lastState = state
        if (state == HomeState.BOOST) Express.askServer(store.relayAddress()) { refresh() }
        val working = state.isLive
        if (state in BOOST_IS_AWAY) refreshPass()
        if (!announceResult || !(working || state.failed)) return
        announceResult = false
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            switch.performHapticFeedback(if (working) HapticFeedbackConstants.CONFIRM else HapticFeedbackConstants.REJECT)
        }
        // Asked here because the notification that turns SkyMux off has just become useful.
        if (working) FlightAssist.askForNotifications(this)
    }

    private fun refreshPass() {
        val address = store.relayAddress() ?: return
        if (isSkyMuxServer(address)) BoostSetup.refreshPass(this) { main.post(::refresh) }
    }

    private fun checkPages(service: VpnState.State, boostAnswers: Boolean): Pages {
        if (boostAnswers || service != VpnState.State.CONNECTED) {
            pageCheck.forget()
            return Pages.UNKNOWN
        }
        // SkyMux's own traffic skips the VPN, so this changes when the Wi-Fi does.
        val network = getSystemService(ConnectivityManager::class.java).activeNetwork
        return pageCheck.update(SystemClock.elapsedRealtime(), network)
    }

    private fun showPlace() {
        val flight = CurrentFlight.flight
        findViewById<TextView>(R.id.place).setTextOrHide(
            when {
                flight == null -> null
                flight.flightLabel() != null -> listOfNotNull(flight.flightLabel(), flight.route).joinToString(" · ")
                flight.isGeoSatellite -> getString(R.string.satellite_wifi)
                else -> null
            },
        )
    }

    private fun answerSharing(share: Boolean) {
        chooseSharing(share)
        findViewById<View>(R.id.share_question).show(false)
    }

    private fun showCrash() =
        findViewById<View>(R.id.crash_message).show(AppLogBuffer.readLastCrash(this) != null)

    private val VpnState.State.isOn: Boolean
        get() = this == VpnState.State.CONNECTED || this == VpnState.State.CONNECTING

    companion object {
        private const val REQUEST_CONSENT = 1
        private const val ICON_DP = 24
        private const val REFRESH_MS = 1_000L
        private const val REFRESH_AWAITED_MS = 100L
        private const val NO_ANSWER_MS = 5_000L
        private const val STOPPING_MS = 3_000L
        private const val NEVER = Long.MIN_VALUE / 2

        // Plain HTTP on purpose: a sign-in page can only take over an unencrypted request.
        private const val SIGN_IN_URL = "http://connectivitycheck.gstatic.com/generate_204"

        private val BOOST_IS_AWAY =
            setOf(HomeState.REFUSED, HomeState.WITHOUT_BOOST, HomeState.RECONNECTING)

        // Kept for the life of the process, so a rotation doesn't restart the timings.
        private val tracker = HomeStateTracker()
        internal var pageCheck = PageCheck.create()
        private var turnedOnAt = NEVER
        private var lastState: HomeState? = null
        private var permissionRefused = false
        private var announceResult = false
        private var stoppingSince = NEVER
    }
}
