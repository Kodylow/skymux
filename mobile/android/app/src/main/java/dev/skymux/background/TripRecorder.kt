package dev.skymux.background

import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.content.IntentFilter
import android.os.Handler
import android.os.Looper
import android.os.PowerManager
import android.os.SystemClock
import dev.skymux.engine.EngineStatus
import dev.skymux.engine.SkyMuxBridge
import dev.skymux.engine.canReachServer
import dev.skymux.flight.FlightContext
import dev.skymux.flight.FlightMemory
import dev.skymux.state.Background
import dev.skymux.state.EngineCounts
import dev.skymux.state.FlightName
import dev.skymux.state.SiteCheck
import dev.skymux.state.TripMeter
import dev.skymux.state.TripStore
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicBoolean

/**
 * Counts what SkyMux does while it is on, for the recap after a flight. With Boost and the screen on,
 * it also asks a well-known site for an answer with and without SkyMux now and then, because only
 * that tells how much SkyMux really helps on this Wi-Fi.
 */
internal class TripRecorder(context: Context) {
    private val app = context.applicationContext
    private val store = TripStore(app)
    private val main = Handler(Looper.getMainLooper())
    private val minute = Runnable { everyMinute() }
    private val siteCheck = SiteCheck.create()
    private val checking = AtomicBoolean(false)

    @Volatile
    private var meter: TripMeter? = null

    /** Goes up with each engine, so that a check which outlives its engine doesn't count. */
    @Volatile
    private var engine = 0

    @Volatile
    private var screenOn = false
    private var nextCheckAt = 0L
    private var lostAt: Long? = null

    private val screen = object : BroadcastReceiver() {
        override fun onReceive(context: Context, intent: Intent) {
            // What happened until now belongs to the screen as it was.
            val before = screenOn
            screenOn = intent.action == Intent.ACTION_SCREEN_ON
            Background.execute { count(before) }
        }
    }

    fun attach() {
        screenOn = app.getSystemService(PowerManager::class.java).isInteractive
        app.registerReceiver(
            screen,
            IntentFilter(Intent.ACTION_SCREEN_ON).apply { addAction(Intent.ACTION_SCREEN_OFF) },
        )
    }

    fun detach() = app.unregisterReceiver(screen)

    @Synchronized
    fun engineStarted() {
        engine++
        val meter = meter ?: TripMeter(store.begin()).also { meter = it }
        meter.engineStarts(System.currentTimeMillis())
        main.post {
            nextCheckAt = SystemClock.elapsedRealtime() + FIRST_CHECK_MS
            main.removeCallbacks(minute)
            main.postDelayed(minute, MINUTE_MS)
        }
    }

    /** Call before an engine stops or is replaced, while it still has its numbers. */
    @Synchronized
    fun engineStopping() {
        engine++
        count(screenOn)
        meter?.let { store.save(it.trip()) }
    }

    /** SkyMux is off. */
    @Synchronized
    fun stop() {
        engineStopping()
        meter = null
        main.removeCallbacks(minute)
    }

    fun networkLost() {
        if (lostAt == null) lostAt = System.currentTimeMillis()
    }

    /** The internet works again. Mobile data in its place means that somebody walked away from the Wi-Fi. */
    fun networkBack(isWifi: Boolean) {
        val since = lostAt ?: return
        lostAt = null
        if (isWifi) meter?.roughPatch(since)
    }

    private fun everyMinute() {
        if (meter == null) return
        main.postDelayed(minute, MINUTE_MS)
        val now = SystemClock.elapsedRealtime()
        val isDue = screenOn && now >= nextCheckAt
        if (isDue) nextCheckAt = now + CHECK_EVERY_MS
        Background.execute {
            FlightMemory.currentFlight(app)?.let { meter?.onFlight(System.currentTimeMillis(), it.name()) }
            val status = count(screenOn)
            meter?.let { store.save(it.trip()) }
            if (isDue && status.canReachServer) check()
        }
    }

    /** One at a time, so no engine's numbers are added after the next one has started. */
    @Synchronized
    private fun count(screenWasOn: Boolean): EngineStatus? {
        val meter = meter ?: return null
        val status = EngineStatus.parse(SkyMuxBridge.statusJson())
        val counts = status?.let {
            EngineCounts(boosted = !it.direct, it.receivedBytes, it.stuckReplaced, it.pagesOpened)
        }
        meter.update(System.currentTimeMillis(), counts, screenWasOn)
        return status
    }

    private fun check() {
        val on = engine
        if (!checking.compareAndSet(false, true)) return
        try {
            val sooner = siteCheck.soonerMs()
            if (on == engine) meter?.checked(sooner)
        } finally {
            checking.set(false)
        }
    }

    private fun FlightContext.name() = FlightName(airline?.takeIf { it.isNotBlank() }, route?.takeIf { it.isNotBlank() })

    private companion object {
        val MINUTE_MS = TimeUnit.MINUTES.toMillis(1)
        val FIRST_CHECK_MS = TimeUnit.MINUTES.toMillis(2)

        /** A check loads three certificates and little else, so this is about 100 KB an hour. */
        val CHECK_EVERY_MS = TimeUnit.MINUTES.toMillis(10)
    }
}
