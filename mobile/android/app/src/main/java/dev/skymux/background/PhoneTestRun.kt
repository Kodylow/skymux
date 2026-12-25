package dev.skymux.background

import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.content.IntentFilter
import android.net.ConnectivityManager
import android.net.NetworkCapabilities
import android.os.BatteryManager
import android.os.Build
import android.os.PowerManager
import android.os.Process
import android.os.SystemClock
import android.provider.Settings
import dev.skymux.BuildConfig
import dev.skymux.R
import dev.skymux.engine.EngineStatus
import dev.skymux.engine.SkyMuxBridge
import dev.skymux.engine.VpnState
import dev.skymux.state.AppLogBuffer
import dev.skymux.state.Background
import dev.skymux.state.CredentialStore
import dev.skymux.state.PageCheck
import dev.skymux.state.PhoneCheck
import dev.skymux.state.PhoneDescription
import dev.skymux.state.PhoneFacts
import dev.skymux.state.PhoneOutcome
import dev.skymux.state.PhoneReport
import dev.skymux.state.PhoneResult
import dev.skymux.state.PhoneResult.Shown
import dev.skymux.state.PhoneResult.Unit.MBPS
import dev.skymux.state.PhoneResult.Unit.MILLISECONDS
import dev.skymux.state.PhoneResult.Unit.PERCENT
import dev.skymux.state.RealNetwork
import dev.skymux.state.WifiFix
import java.io.IOException
import java.net.DatagramPacket
import java.net.DatagramSocket
import java.net.Inet4Address
import java.net.InetAddress
import java.util.concurrent.ConcurrentLinkedQueue
import java.util.concurrent.TimeUnit
import org.json.JSONObject

/** One run of the phone test. [run] blocks for about two minutes. */
internal class PhoneTestRun(private val app: Context, private val screen: PhoneTestScreen) {
    private val results = mutableListOf<PhoneResult>()
    private val startedAt = now()
    private val wasOn = VpnState.isOn
    private val hasBoost = CredentialStore(app).run { hasRelay() && getMode() == CredentialStore.MODE_RELAY }
    private val connectivity = app.getSystemService(ConnectivityManager::class.java)
    private lateinit var network: BestNetwork

    /** Open since before the first move, to see whether it survives them. */
    private var held: HeldConnection? = null
    private var heldThroughMoves: Boolean? = null

    fun run(): PhoneReport {
        var step = PhoneStep.WIFI
        fun at(next: PhoneStep, work: () -> Unit) {
            step = next
            if (next != PhoneStep.BROWSER) screen.ask(next)
            screen.keep(app, report(next.name))
            work()
        }
        try {
            network = BestNetwork(app)
            screen.waitFor(NETWORK_MS) { network.now != null }
            if (wasOn) at(PhoneStep.TURN_OFF, ::turnOff)
            at(PhoneStep.WIFI, ::checkWifi)
            var isOn = false
            at(PhoneStep.TURN_ON) { isOn = turnOn() }
            if (isOn) {
                at(PhoneStep.BROWSER, ::useBrowser)
                at(PhoneStep.PAGES, ::timePages)
                at(PhoneStep.REST, ::rest)
                moveAround(::at)
                at(PhoneStep.SCREEN, ::sleep)
            }
            if (!wasOn && VpnState.isOn) at(PhoneStep.TURN_OFF, ::turnOff)
            return report(null)
        } catch (e: RuntimeException) {
            AppLogBuffer.log("PHONE", "The test failed at $step: ${e.javaClass.simpleName}")
            return report(step.name)
        } finally {
            held?.close()
            if (::network.isInitialized) network.close()
            putBack()
        }
    }

    private fun putBack() {
        if (wasOn && !VpnState.isOn) FlightAssist.start(app)
        if (!wasOn && VpnState.isOn) FlightAssist.stop(app)
    }

    private fun report(step: String?) = PhoneReport(
        describe(),
        results.sortedBy { it.check },
        TimeUnit.MILLISECONDS.toSeconds(now() - startedAt),
        step,
    )

    private fun describe(): PhoneDescription {
        val link = RealNetwork.link(app)
        val power = app.getSystemService(PowerManager::class.java)
        val facts = PhoneFacts()
            .add("boost", hasBoost)
            .add("charging", app.getSystemService(BatteryManager::class.java).isCharging)
            .add("battery_saver", power.isPowerSaveMode)
            .add("data_saver", connectivity.restrictBackgroundStatus == ConnectivityManager.RESTRICT_BACKGROUND_STATUS_ENABLED)
            .add("flight_mode", Settings.Global.getInt(app.contentResolver, Settings.Global.AIRPLANE_MODE_ON, 0) != 0)
            .add("private_dns", RealNetwork.hasPrivateDns(link))
            .add("ipv4", link?.linkAddresses.orEmpty().any { it.address is Inet4Address })
        return PhoneDescription(
            app = BuildConfig.VERSION_NAME,
            android = "${Build.VERSION.RELEASE} (${Build.VERSION.SDK_INT})",
            model = "${Build.MANUFACTURER} ${Build.MODEL} ${Build.SUPPORTED_ABIS.firstOrNull().orEmpty()}",
            facts = facts,
        )
    }

    // --- Steps ---

    private fun checkWifi() {
        val caps = network.now?.let { connectivity.getNetworkCapabilities(it.network) }
        // The check uses up to 60 MB.
        if (caps?.hasCapability(NetworkCapabilities.NET_CAPABILITY_NOT_METERED) != true) {
            return add(PhoneCheck.WIFI, PhoneOutcome.NOT_TESTED, PhoneFacts().word("because", "data_costs_money"))
        }
        val found = WifiFix.check(app)
        screen.waitFor(0) { true } // Stopping ends that check early, and this then ends the test.
        if (found == null) return add(PhoneCheck.WIFI, PhoneOutcome.NOT_TESTED)
        val facts = PhoneFacts()
            .add("router_ms", found.wifiMs)
            .add("internet_ms", found.internetMs)
            .add("busy_ms", found.busyMs)
            .add("down_mbps", found.downloadMbps)
            .add("up_mbps", found.uploadMbps)
            .add("complete", found.isComplete)
        found.causes.forEach { facts.word("slow", it.name) }
        add(PhoneCheck.WIFI, PhoneOutcome.WORKED, facts, found.downloadMbps?.let { Shown(it, MBPS) })
    }

    private fun turnOn(): Boolean {
        val from = now()
        val started = FlightAssist.start(app)
        val facts = PhoneFacts()
        if (started != FlightAssist.StartResult.STARTED) {
            add(PhoneCheck.TURNS_ON, PhoneOutcome.FAILED, facts.word("because", started.name.lowercase()))
            return false
        }
        val isOn = screen.waitFor(START_MS) {
            VpnState.current == VpnState.State.CONNECTED || VpnState.current == VpnState.State.ERROR
        } && VpnState.current == VpnState.State.CONNECTED
        facts.add("on_ms", now() - from)
        if (!isOn) {
            add(PhoneCheck.TURNS_ON, PhoneOutcome.FAILED, facts)
            return false
        }
        val pageAt = PageLoads(screen, from).use { it.first(PAGES_MS) }
        val took = pageAt?.minus(from)
        facts.add("first_page_ms", took)
        add(PhoneCheck.TURNS_ON, judge(took != null), facts, took.shown())
        if (hasBoost) checkBoost(from)
        return true
    }

    private fun checkBoost(from: Long) {
        val works = screen.waitFor(BOOST_MS) { (status()?.healthy ?: 0) > 0 }
        val status = status()
        val facts = PhoneFacts()
            .add("connections", status?.healthy?.toLong())
            .add("wanted", status?.target?.toLong())
            .add("refused", status?.refused == true)
        val took = (now() - from).takeIf { works }
        add(PhoneCheck.BOOST, judge(works), facts.add("ready_ms", took), took.shown())
    }

    private fun useBrowser() {
        val page = app.resources.openRawResource(R.raw.phone_test).use { it.readBytes() }
        val before = status()?.opened ?: 0
        BrowserVisit(page).use { visit ->
            screen.ask(PhoneStep.BROWSER, visit.url)
            screen.waitFor(BROWSER_MS, canSkip = true) { visit.result != null }
            val found = visit.result
            if (found == null) {
                val outcome = if (visit.wasOpened) PhoneOutcome.FAILED else PhoneOutcome.NOT_TESTED
                add(PhoneCheck.BROWSER, outcome, PhoneFacts().add("page_opened", visit.wasOpened))
                return
            }
            val facts = PhoneFacts()
                .add("page_ms", found.proxyMs)
                .add("chrome", found.chrome)
                // Includes other apps. None at all would mean that the browser went around SkyMux.
                .add("opened_in_skymux", status()?.opened?.minus(before))
            add(PhoneCheck.BROWSER, judge(found.proxyMs != null), facts, found.proxyMs.shown())
            add(
                PhoneCheck.OTHER_APPS, judge(found.packetsMs != null),
                PhoneFacts().add("page_ms", found.packetsMs), found.packetsMs.shown(),
            )
            // Some networks block every call, with or without SkyMux.
            val calls = judge(found.callMs != null, without = ::callAnswers)
            add(PhoneCheck.CALLS, calls, PhoneFacts().add("answer_ms", found.callMs), found.callMs.shown())
        }
    }

    private fun timePages() {
        // Without Boost, SkyMux keeps a spare connection to a site it has just used, so a second load
        // would look far quicker than a first visit really is.
        val times = SkyMuxBridge.pageTimes(if (hasBoost) BOOST_LOADS else 1)?.let(::JSONObject)
        val withMs = times?.getDouble("with_ms")
        val withoutMs = times?.getDouble("without_ms")
        screen.waitFor(0) { true }
        val facts = PhoneFacts().add("with_ms", withMs).add("without_ms", withoutMs)
        // Without Boost, one load each way is too little to compare.
        val shown = withMs?.let { Shown(it, MILLISECONDS, withoutMs.takeIf { hasBoost }) }
        add(PhoneCheck.PAGE_TIME, if (times == null) PhoneOutcome.NOT_TESTED else PhoneOutcome.WORKED, facts, shown)
    }

    /**
     * What SkyMux costs while nothing asks for it. Battery use is too small to see in seconds.
     * Other apps load things too, above all just after SkyMux has turned on, so the quietest look counts.
     * Work that never ends shows in every one.
     */
    private fun rest() {
        var percent = Double.MAX_VALUE
        var looks = 0L
        while (looks < REST_LOOKS && percent > RESTING_PERCENT) {
            percent = minOf(percent, percentOfACore())
            looks++
        }
        val outcome = if (percent <= RESTING_PERCENT) PhoneOutcome.WORKED else PhoneOutcome.FAILED
        val facts = PhoneFacts().add("percent_of_a_core", percent).add("looks", looks)
        add(PhoneCheck.PROCESSOR, outcome, facts, Shown(percent, PERCENT))
    }

    private fun percentOfACore(): Double {
        val processor = Process.getElapsedCpuTime()
        val from = now()
        screen.waitFor(REST_MS) { false }
        return (Process.getElapsedCpuTime() - processor) * 100.0 / (now() - from)
    }

    private fun moveAround(at: (PhoneStep, () -> Unit) -> Unit) {
        if (network.now?.isWifi != true) {
            val why = PhoneFacts().word("because", "started_without_wifi")
            add(PhoneCheck.TO_MOBILE, PhoneOutcome.NOT_TESTED, why)
            return add(PhoneCheck.TO_WIFI, PhoneOutcome.NOT_TESTED, why)
        }
        if (hasBoost && (status()?.healthy ?: 0) > 0) held = HeldConnection.open()?.takeIf { it.answers() }
        var left = false
        at(PhoneStep.WIFI_OFF) { left = move(PhoneCheck.TO_MOBILE, toWifi = false) }
        if (left) {
            at(PhoneStep.WIFI_ON) { move(PhoneCheck.TO_WIFI, toWifi = true) }
        } else {
            add(PhoneCheck.TO_WIFI, PhoneOutcome.NOT_TESTED)
        }
        // Without Boost, an app's connections end when the phone moves, as they do without SkyMux.
        if (!hasBoost) return
        val outcome = when (heldThroughMoves) {
            null -> PhoneOutcome.NOT_TESTED
            else -> judge(heldThroughMoves == true)
        }
        add(PhoneCheck.KEEPS_CONNECTIONS, outcome)
    }

    /** Waits for the person to switch, and returns whether the phone left the network it was on. */
    private fun move(check: PhoneCheck, toWifi: Boolean): Boolean {
        val before = network.now?.network
        val hasLeft = { network.now.let { it == null || it.network != before && it.isWifi == toWifi } }
        val isThere = { network.now.let { it != null && it.isWifi == toWifi } }
        val asked = now()
        val left = screen.waitFor(PERSON_MS, canSkip = true) { if (toWifi) isThere() else hasLeft() }
        if (!left) {
            add(check, PhoneOutcome.NOT_TESTED, PhoneFacts().word("because", "skipped"))
            return false
        }
        if (!screen.waitFor(OTHER_NETWORK_MS, canSkip = true, done = isThere)) {
            add(check, PhoneOutcome.NOT_TESTED, PhoneFacts().word("because", "no_other_network"))
            return true
        }
        val moved = network.now ?: return true
        val pageAt = PageLoads(screen, moved.since).use { it.first(PAGES_MS) }
        val took = pageAt?.minus(moved.since)
        val facts = PhoneFacts()
            .add("first_page_ms", took)
            // Between losing the old network and having the new one, which no app can change.
            .add("phone_offline_ms", network.lostAt.takeIf { it > asked }?.let { (moved.since - it).coerceAtLeast(0) } ?: 0)
        val connection = held
        if (connection != null && took != null) {
            val from = now()
            val survived = connection.answers()
            facts.add("connection_survived", survived)
            facts.add("connection_ms", (now() - from).takeIf { survived })
            heldThroughMoves = heldThroughMoves != false && survived
            if (!survived) held = null
        }
        add(check, judge(took != null), facts, took.shown())
        return true
    }

    private fun sleep() {
        val times = ScreenTimes(app)
        try {
            val slept = screen.waitFor(PERSON_MS, canSkip = true) { times.offAt != null } &&
                screen.waitFor(ASLEEP_MS) { times.onAt != null }
            val off = times.offAt
            val on = times.onAt
            if (!slept || off == null || on == null) {
                return add(PhoneCheck.WAKES, PhoneOutcome.NOT_TESTED, PhoneFacts().word("because", "skipped"))
            }
            val took = PageLoads(screen, on.elapsed).use { it.first(PAGES_MS) }?.minus(on.elapsed)
            val facts = PhoneFacts()
                .add("first_page_ms", took)
                .add("screen_off_ms", on.elapsed - off.elapsed)
                // This clock stands still while the processor sleeps.
                .add("asleep_ms", on.elapsed - off.elapsed - (on.awake - off.awake))
                .add("processor_ms", on.processor - off.processor)
            add(PhoneCheck.WAKES, judge(took != null), facts, took.shown())
        } finally {
            times.close()
        }
    }

    private fun turnOff() {
        val from = now()
        FlightAssist.stop(app)
        val isOff = screen.waitFor(START_MS) { !VpnState.isOn && !hasVpn() }
        val loads = isOff && screen.waitFor(PAGES_MS) { PageCheck.load(throughSkyMux = false) }
        val took = (now() - from).takeIf { loads }
        val facts = PhoneFacts().add("vpn_gone", isOff).add("first_page_ms", took)
        val outcome = when {
            loads -> PhoneOutcome.WORKED
            // The network may have gone meanwhile, which says nothing about SkyMux.
            isOff && network.now == null -> PhoneOutcome.NOT_TESTED
            else -> PhoneOutcome.FAILED
        }
        add(PhoneCheck.TURNS_OFF, outcome, facts, took.shown())
    }

    // --- Tools ---

    private fun add(
        check: PhoneCheck,
        outcome: PhoneOutcome,
        facts: PhoneFacts = PhoneFacts(),
        shown: Shown? = null,
    ) {
        results += PhoneResult(check, outcome, facts, shown)
    }

    /** A failure counts against SkyMux only if the same thing works [without] it. */
    private fun judge(
        worked: Boolean,
        without: () -> Boolean = { PageCheck.load(throughSkyMux = false) },
    ) = when {
        worked -> PhoneOutcome.WORKED
        without() -> PhoneOutcome.FAILED
        else -> PhoneOutcome.NOT_TESTED
    }

    private fun Long?.shown() = this?.let { Shown(it.toDouble(), MILLISECONDS) }

    private fun status(): EngineStatus? = EngineStatus.parse(SkyMuxBridge.statusJson())

    @Suppress("DEPRECATION")
    private fun hasVpn() = connectivity.allNetworks.any {
        connectivity.getNetworkCapabilities(it)?.hasTransport(NetworkCapabilities.TRANSPORT_VPN) == true
    }

    /** Asks the server that the browser asks, but around the VPN. */
    private fun callAnswers(): Boolean = try {
        DatagramSocket().use { socket ->
            socket.soTimeout = CALL_MS
            val ask = STUN_ASK + ByteArray(12) { it.toByte() }
            socket.send(DatagramPacket(ask, ask.size, InetAddress.getByName("stun.l.google.com"), 19302))
            socket.receive(DatagramPacket(ByteArray(512), 512))
            true
        }
    } catch (_: IOException) {
        false
    }

    /** Opens a page through SkyMux every half second until one loads, so no single slow try hides the answer. */
    private class PageLoads(private val screen: PhoneTestScreen, private val after: Long) : AutoCloseable {
        private val loaded = ConcurrentLinkedQueue<Long>()

        @Volatile
        private var closed = false

        /** When the first page had loaded, or null if none did in time. */
        fun first(ms: Long): Long? {
            var nextAt = after
            screen.waitFor(ms) {
                if (now() >= nextAt) {
                    nextAt = now() + LOAD_EVERY_MS
                    Background.execute { if (!closed && PageCheck.load(throughSkyMux = true)) loaded += now() }
                }
                loaded.isNotEmpty()
            }
            return loaded.minOrNull()
        }

        override fun close() {
            closed = true
        }
    }

    /** Notes when the screen went off and on. */
    private class ScreenTimes(private val app: Context) : BroadcastReceiver() {
        class Moment {
            val elapsed = now()
            val awake = SystemClock.uptimeMillis()
            val processor = Process.getElapsedCpuTime()
        }

        @Volatile
        var offAt: Moment? = null
            private set

        @Volatile
        var onAt: Moment? = null
            private set

        init {
            val changes = IntentFilter(Intent.ACTION_SCREEN_OFF).apply { addAction(Intent.ACTION_SCREEN_ON) }
            app.registerReceiver(this, changes)
        }

        override fun onReceive(context: Context, intent: Intent) {
            when (intent.action) {
                Intent.ACTION_SCREEN_OFF -> offAt = offAt ?: Moment()
                Intent.ACTION_SCREEN_ON -> if (offAt != null) onAt = onAt ?: Moment()
            }
        }

        fun close() = app.unregisterReceiver(this)
    }

    private companion object {
        const val NETWORK_MS = 5_000L
        const val START_MS = 15_000L
        const val BOOST_MS = 15_000L
        const val PAGES_MS = 30_000L
        const val BROWSER_MS = 45_000L
        const val REST_MS = 8_000L
        const val REST_LOOKS = 4
        const val PERSON_MS = 90_000L
        const val OTHER_NETWORK_MS = 20_000L
        const val ASLEEP_MS = 180_000L
        const val BOOST_LOADS = 3
        const val LOAD_EVERY_MS = 500L
        const val CALL_MS = 3_000

        /** More than this while nothing happens would show in a day's battery. */
        const val RESTING_PERCENT = 5.0

        /** A STUN request, without its random part. */
        val STUN_ASK = byteArrayOf(0, 1, 0, 0, 0x21, 0x12, 0xA4.toByte(), 0x42)

        fun now() = SystemClock.elapsedRealtime()
    }
}
