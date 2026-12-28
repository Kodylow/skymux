package dev.skymux.screens

import android.animation.ObjectAnimator
import android.animation.ValueAnimator
import android.content.Intent
import android.net.ConnectivityManager
import android.net.Network
import android.net.NetworkCapabilities
import android.os.Build
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.os.SystemClock
import android.view.HapticFeedbackConstants
import android.view.View
import android.view.animation.AccelerateDecelerateInterpolator
import android.widget.Button
import android.widget.ImageView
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
import dev.skymux.state.CredentialStore
import dev.skymux.state.CurrentFlight
import dev.skymux.state.EarlyStart
import dev.skymux.state.Engine
import dev.skymux.state.Express
import dev.skymux.state.HomeInputs
import dev.skymux.state.HomeState
import dev.skymux.state.HomeStateTracker
import dev.skymux.state.Internet
import dev.skymux.state.OwnTraffic
import dev.skymux.state.PageCheck
import dev.skymux.state.Pages
import dev.skymux.state.SavedPages
import dev.skymux.state.SetupLink
import dev.skymux.state.SwitchPrototype
import dev.skymux.state.isSkyMuxServer
import dev.skymux.state.savedServerName
import java.util.concurrent.TimeUnit

/** One switch and one sentence. Everything else is a tap away. */
class MainActivity : Page() {
    private val main = Handler(Looper.getMainLooper())
    private val poll = Runnable { refresh() }
    private val store by lazy { CredentialStore(this) }
    private val prefs by lazy { AppPrefs(this) }

    private lateinit var switch: Switch
    private lateinit var boostSwitch: Switch
    private lateinit var shake: ShakeDetector
    private var pulse: ObjectAnimator? = null
    private var visible = false
    private var hasSavedPages = false

    /** True while code, not a finger, is moving a switch. */
    private var rendering = false

    private var prototype: SwitchPrototype? = null
    private var preparedOn: Network? = null
    private var tappedAt = NEVER

    /** The consent screen or Android's own prompt is in front, and the answer is likely yes. */
    private var isAsking = false

    private val internet = object : ConnectivityManager.NetworkCallback() {
        override fun onCapabilitiesChanged(network: Network, caps: NetworkCapabilities) {
            main.post {
                CurrentFlight.lookUp(network) { showPlace() }
                refresh()
                if (prototype == SwitchPrototype.READY) prepareOn(network)
            }
        }

        override fun onLost(network: Network) {
            main.post {
                refresh()
                EarlyStart.networkChanged(SkyMuxBridge.NETWORK_LOST)
            }
        }
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        AppLogBuffer.installCrashHandler(this)
        AppLogBuffer.log("UI", "MainActivity.onCreate sdk=${Build.VERSION.SDK_INT} model=${Build.MODEL}")
        if (BuildConfig.DEBUG) intent.getStringExtra(SwitchPrototype.KEY)?.let { SwitchPrototype.choose(this, it) }
        prototype = SwitchPrototype.of(this)
        setContentView(R.layout.activity_main)
        fitSystemBars()

        shake = ShakeDetector(this) { open(ReportActivity::class.java) }
        switch = findViewById(R.id.main_switch)
        boostSwitch = findViewById(R.id.boost_switch)
        switch.setOnCheckedChangeListener { _, on -> if (!rendering && !isSecondTap(on)) if (on) turnOn() else turnOff() }
        boostSwitch.setOnCheckedChangeListener { _, on -> if (!rendering) setBoost(on) }
        onTap(R.id.settings) { open(SettingsActivity::class.java) }
        onTap(R.id.boost_row) { open(BoostActivity::class.java) }
        onTap(R.id.fix_row) { open(FixActivity::class.java) }
        onTap(R.id.record_row) { open(RecordActivity::class.java) }
        onTap(R.id.express_row) { open(SavedPagesActivity::class.java) }
        onTap(R.id.browse_row) { open(BrowserActivity::class.java) }
        onTap(R.id.details_row) { open(DetailsActivity::class.java) }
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
        if (prototype != null) pageCheck.onAnswer = ::refresh
        pageCheck.compareAfterMs = if (prototype == SwitchPrototype.PAGES) COMPARE_AFTER_MS else null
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
        setPulse(false)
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

    /** A finger that bounces on the switch would undo its own tap. */
    private fun isSecondTap(on: Boolean): Boolean {
        val now = SystemClock.elapsedRealtime()
        if (prototype == null || now - tappedAt >= BOUNCE_MS) {
            tappedAt = now
            return false
        }
        rendering = true
        switch.isChecked = !on
        rendering = false
        return true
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
        traffic.restart()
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
            val isAwaited = prototype != null && lastState == HomeState.CONNECTING
            main.postDelayed(poll, if (isAwaited) REFRESH_AWAITED_MS else REFRESH_MS)
        }
    }

    private fun render(engine: EngineStatus?) {
        val boost = store.getMode() == CredentialStore.MODE_RELAY
        var service = VpnState.current
        if (SystemClock.elapsedRealtime() - stoppingSince < STOPPING_MS) {
            if (VpnState.isOn) service = VpnState.State.DISCONNECTED else stoppingSince = NEVER
        }
        if (prototype == SwitchPrototype.PAGES && engine != null) {
            traffic.update(SystemClock.elapsedRealtime(), engine.receivedBytes, isOwn = !pageCheck.isChecking)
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
        setPulse(state.moving && prototype != SwitchPrototype.QUIET)

        findViewById<TextView>(R.id.state_title).setTextOrHide(getString(state.title))
        findViewById<TextView>(R.id.state_text).setTextOrHide(textFor(state))
        findViewById<ImageView>(R.id.state_icon).apply {
            show(state.icon != 0)
            if (state.icon != 0) setImageResource(state.icon)
            setColorFilter(getColor(if (state.failed) R.color.sky_danger else R.color.sky_caution))
        }
        showAction(R.id.state_action, state.action, state)
        showAction(R.id.state_second_action, state.secondAction, state)
    }

    private fun textFor(state: HomeState): String? {
        val now = SystemClock.elapsedRealtime()
        return when (prototype) {
            SwitchPrototype.QUIET -> when (state) {
                HomeState.OFF, HomeState.ON, HomeState.BOOST -> null
                HomeState.CONNECTING ->
                    if (now - turnedOnAt < NO_ANSWER_MS) null else getString(R.string.state_connecting_long)
                else -> getString(state.text)
            }
            SwitchPrototype.PAGES -> when (state) {
                HomeState.ON, HomeState.BOOST -> lastArrival(now)
                HomeState.CONNECTING -> null
                else -> getString(state.text)
            }
            else -> getString(state.text)
        }
    }

    /** Nothing once it is long ago: a phone that lies still receives nothing, and that is no fault. */
    private fun lastArrival(now: Long): String? {
        val age = traffic.ageMs(now) ?: return null
        val minutes = TimeUnit.MILLISECONDS.toMinutes(age).toInt()
        return when {
            minutes < 1 -> getString(R.string.arrived_now)
            minutes < ARRIVAL_SHOWN_MINUTES -> resources.getQuantityString(R.plurals.arrived_minutes, minutes, minutes)
            else -> null
        }
    }

    private fun showAction(id: Int, label: Int, state: HomeState) {
        // Google Play builds can't lead to a purchase, so "Get another" opens the pass code form.
        val button = findViewById<Button>(id)
        val text = if (label == R.string.get_another && BuildConfig.PLAY_STORE) R.string.use_pass_code else label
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
        if (lastState != null && prototype != SwitchPrototype.QUIET) fadeInState()
        lastState = state
        if (state == HomeState.BOOST) Express.askServer(store.relayAddress()) { refresh() }
        val working = state in WORKING
        if (state in BOOST_IS_AWAY) refreshPass()
        if (!announceResult || !(working || state.failed)) return
        announceResult = false
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            switch.performHapticFeedback(if (working) HapticFeedbackConstants.CONFIRM else HapticFeedbackConstants.REJECT)
        }
        // Asked here because the notification that turns SkyMux off has just become useful.
        if (working) FlightAssist.askForNotifications(this)
    }

    /** Shows that the words changed. The switch above them never moves. */
    private fun fadeInState() {
        for (id in STATE_VIEWS) {
            findViewById<View>(id).apply {
                alpha = 0f
                animate().alpha(1f).setDuration(STATE_FADE_MS)
            }
        }
    }

    private fun refreshPass() {
        val address = store.relayAddress() ?: return
        if (isSkyMuxServer(address)) BoostSetup.refreshPass(this) { main.post(::refresh) }
    }

    private fun setPulse(on: Boolean) {
        if (!on) {
            pulse?.cancel()
            pulse = null
            switch.alpha = 1f
        } else if (pulse == null && ValueAnimator.areAnimatorsEnabled()) {
            pulse = ObjectAnimator.ofFloat(switch, View.ALPHA, 1f, PULSE_ALPHA).apply {
                duration = PULSE_MS / 2
                repeatMode = ValueAnimator.REVERSE
                repeatCount = ValueAnimator.INFINITE
                interpolator = AccelerateDecelerateInterpolator()
                start()
            }
        }
    }

    private fun checkPages(service: VpnState.State, boostAnswers: Boolean): Pages {
        if (boostAnswers || service != VpnState.State.CONNECTED) {
            pageCheck.forget()
            return Pages.UNKNOWN
        }
        // SkyMux's own traffic skips the VPN, so this changes when the Wi-Fi does.
        val network = getSystemService(ConnectivityManager::class.java).activeNetwork
        if (prototype == SwitchPrototype.PAGES) {
            if (network != trafficOn) traffic.forget()
            trafficOn = network
            if (traffic.isFresh(SystemClock.elapsedRealtime())) return Pages.LOADING
        }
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
        private const val REFRESH_MS = 1_000L
        private const val REFRESH_AWAITED_MS = 100L
        private const val BOUNCE_MS = 200L
        private const val NO_ANSWER_MS = 5_000L
        private const val COMPARE_AFTER_MS = 2_000L
        private const val ARRIVAL_SHOWN_MINUTES = 10
        private const val STOPPING_MS = 3_000L
        private const val STATE_FADE_MS = 200L
        private const val PULSE_MS = 1_600L
        private const val PULSE_ALPHA = 0.55f
        private const val NEVER = Long.MIN_VALUE / 2

        // Plain HTTP on purpose: a sign-in page can only take over an unencrypted request.
        private const val SIGN_IN_URL = "http://connectivitycheck.gstatic.com/generate_204"

        private val STATE_VIEWS =
            intArrayOf(R.id.state_icon, R.id.state_title, R.id.state_text, R.id.state_action, R.id.state_second_action)
        private val WORKING =
            setOf(HomeState.ON, HomeState.BOOST, HomeState.WITHOUT_BOOST, HomeState.SLOW)
        private val BOOST_IS_AWAY =
            setOf(HomeState.REFUSED, HomeState.WITHOUT_BOOST, HomeState.RECONNECTING)

        // Kept for the life of the process, so a rotation doesn't restart the timings.
        private val tracker = HomeStateTracker()
        internal var pageCheck = PageCheck.create()
        private val traffic = OwnTraffic()
        private var trafficOn: Network? = null
        private var turnedOnAt = NEVER
        private var lastState: HomeState? = null
        private var permissionRefused = false
        private var announceResult = false
        private var stoppingSince = NEVER
    }
}
