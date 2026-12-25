package dev.skymux.background

import android.annotation.SuppressLint
import android.content.Context
import android.net.ConnectivityManager
import android.os.SystemClock
import dev.skymux.engine.VpnState
import dev.skymux.state.AppPrefs
import dev.skymux.state.CredentialStore
import dev.skymux.state.Engine
import dev.skymux.state.FlightDay
import dev.skymux.state.HomeInputs
import dev.skymux.state.HomeState
import dev.skymux.state.HomeStateTracker
import dev.skymux.state.Internet
import dev.skymux.state.LongTask
import dev.skymux.state.PageCheck
import dev.skymux.state.Pages

/**
 * Turns SkyMux on, loads a page through it, and leaves SkyMux as it was. Better to find a problem at
 * home than in the air. Used on the main thread only.
 */
@SuppressLint("StaticFieldLeak") // Holds no context; each test uses the application's.
internal object FlightTest : LongTask<FlightTest.State>(State.Idle) {
    sealed interface State {
        data object Idle : State
        data object Testing : State
        data class Works(val withBoost: Boolean) : State

        /** [why] is null when SkyMux was still connecting as time ran out. */
        data class Failed(val why: HomeState?) : State

        companion object {
            private val WORKING = setOf(HomeState.ON, HomeState.SLOW, HomeState.BOOST)

            /** Waiting longer won't change these. */
            private val FINAL = setOf(
                HomeState.PERMISSION, HomeState.TAKEN_OVER, HomeState.SIGN_IN, HomeState.FAILED,
                HomeState.PASS_ENDED, HomeState.REFUSED,
            )

            /** What the test found, or null to keep looking. */
            fun judge(home: HomeState, pages: Pages, isLate: Boolean): State? = when {
                // Someone turned SkyMux off, which says nothing about whether it works.
                home == HomeState.OFF -> Idle
                // Connected is not enough: a page has to arrive.
                home in WORKING && pages == Pages.LOADING -> Works(withBoost = home == HomeState.BOOST)
                home in FINAL -> Failed(home)
                !isLate -> null
                home in WORKING ->
                    Failed(if (pages == Pages.NO_INTERNET) HomeState.NO_INTERNET else HomeState.STUCK)
                home == HomeState.CONNECTING || home == HomeState.RECONNECTING -> Failed(null)
                else -> Failed(home)
            }
        }
    }

    private const val POLL_MS = 500L
    private const val LONGEST_MS = 30_000L

    internal var pageCheck = PageCheck.create()

    /** Needs Android's VPN permission first. */
    fun start(context: Context) {
        if (state == State.Testing) return
        val app = context.applicationContext
        val wasOn = VpnState.isOn
        set(State.Testing)
        if (!wasOn) {
            when (FlightAssist.start(app)) {
                FlightAssist.StartResult.STARTED -> Unit
                FlightAssist.StartResult.WAITING_FOR_SIGN_IN -> return finish(app, wasOn, State.Failed(HomeState.SIGN_IN))
                FlightAssist.StartResult.NEEDS_VPN_PERMISSION ->
                    return finish(app, wasOn, State.Failed(HomeState.PERMISSION))
                FlightAssist.StartResult.NEEDS_APP -> return finish(app, wasOn, State.Failed(HomeState.REFUSED))
            }
        }
        pageCheck.forget()
        look(app, wasOn, HomeStateTracker(), SystemClock.elapsedRealtime())
    }

    /** An old result means nothing to someone who has just opened the screen. */
    fun forgetResult() {
        if (state != State.Testing) set(State.Idle)
    }

    private fun look(app: Context, wasOn: Boolean, tracker: HomeStateTracker, startedAt: Long) {
        Engine.read { engine ->
            val now = SystemClock.elapsedRealtime()
            val networks = app.getSystemService(ConnectivityManager::class.java)
            val boost = CredentialStore(app).getMode() == CredentialStore.MODE_RELAY
            val pages = if (VpnState.current == VpnState.State.CONNECTED) {
                pageCheck.update(now, networks.activeNetwork)
            } else {
                Pages.UNKNOWN
            }
            val home = tracker.next(
                now,
                HomeInputs(
                    service = VpnState.current,
                    internet = Internet.now(networks),
                    boost = boost,
                    engine = engine,
                    pages = pages,
                    takenOver = VpnState.takenOver,
                    passEnded = boost && AppPrefs(app).passEnded(),
                ),
            )
            val result = State.judge(home, pages, isLate = now - startedAt >= LONGEST_MS)
            if (result == null) {
                main.postDelayed({ look(app, wasOn, tracker, startedAt) }, POLL_MS)
            } else {
                finish(app, wasOn, result)
            }
        }
    }

    private fun finish(app: Context, wasOn: Boolean, result: State) {
        if (!wasOn) FlightAssist.stop(app)
        if (result is State.Works) FlightDay(app).saveTest(result.withBoost)
        set(result)
    }
}
