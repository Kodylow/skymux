package dev.skymux.screens

import android.Manifest
import android.os.Bundle
import android.os.SystemClock
import android.view.HapticFeedbackConstants
import android.view.View
import android.view.ViewGroup
import android.view.WindowManager
import android.widget.Button
import android.widget.TextView
import dev.skymux.R
import dev.skymux.state.SpotSession
import dev.skymux.state.SpotState
import dev.skymux.state.WifiScanner
import kotlin.math.abs
import kotlin.math.roundToInt

/**
 * Live Wi-Fi spot and router finder: streams signal, link speed, and router delay, uses a 360-degree
 * body-shield compass + walk memory to point toward stronger Wi-Fi, and surfaces instant radio culprits.
 */
class SpotFinderActivity : Page() {
    private lateinit var session: SpotSession
    private var lastHapticAt = 0L

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        setPage(R.layout.activity_spot_finder, R.string.spot_finder)
        session = SpotSession(this, ::render)
        onTap(R.id.scan_nearby) {
            requestPermissions(arrayOf(Manifest.permission.ACCESS_FINE_LOCATION), REQ_LOCATION)
        }
        onTap(R.id.reset_spot) { session.reset() }
    }

    override fun onStart() {
        super.onStart()
        window.addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
        if (WifiScanner.hasScanPermission(this)) WifiScanner.requestScan(this)
        session.start()
    }

    override fun onStop() {
        session.stop()
        window.clearFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
        super.onStop()
    }

    override fun onRequestPermissionsResult(
        requestCode: Int,
        permissions: Array<out String>,
        grantResults: IntArray,
    ) {
        super.onRequestPermissionsResult(requestCode, permissions, grantResults)
        if (requestCode == REQ_LOCATION && WifiScanner.hasScanPermission(this)) {
            WifiScanner.requestScan(this)
        }
    }

    private fun render(state: SpotState) {
        val dbm = state.smoothedDbm?.roundToInt()
        val headline = findViewById<TextView>(R.id.spot_headline)
        val deltaView = findViewById<TextView>(R.id.spot_delta)

        if (dbm == null) {
            headline.setText(R.string.spot_no_wifi)
            deltaView.setText(R.string.spot_no_wifi_hint)
        } else {
            val quality = when {
                state.score >= 75 -> getString(R.string.spot_strong)
                state.score >= 50 -> getString(R.string.spot_okay)
                else -> getString(R.string.spot_weak)
            }
            headline.text = getString(R.string.spot_score_line, quality, state.score)
            val delta = state.deltaFromStartDb
            val best = state.bestDbm?.roundToInt()
            deltaView.text = when {
                state.isNewBest -> getString(R.string.spot_best_now, dbm)
                delta != null && delta >= 2.0 -> getString(R.string.spot_warmer, delta.roundToInt(), dbm)
                delta != null && delta <= -2.0 -> getString(R.string.spot_colder, abs(delta).roundToInt(), dbm)
                best != null -> getString(R.string.spot_steady, dbm, best)
                else -> getString(R.string.spot_move_hint)
            }
        }

        if (state.isNewBest) {
            val now = SystemClock.elapsedRealtime()
            if (now - lastHapticAt >= HAPTIC_COOLDOWN_MS) {
                lastHapticAt = now
                headline.performHapticFeedback(HapticFeedbackConstants.CLOCK_TICK)
            }
        }

        // Compass dial + guidance
        val arrow = state.relativeArrowDeg()
        val locked = state.routerBearingDeg != null
        findViewById<CompassDialView>(R.id.compass_dial).update(state.scanCoverage, arrow, locked)
        val compassStatus = findViewById<TextView>(R.id.compass_status)
        val compassHint = findViewById<TextView>(R.id.compass_hint)
        val meters = state.snapshot.rttDistanceMeters
        when {
            locked && arrow != null -> {
                val dir = directionWords(arrow)
                compassStatus.text = if (meters != null) {
                    getString(R.string.spot_router_dir_dist, dir, meters)
                } else {
                    getString(R.string.spot_router_dir, dir)
                }
                compassHint.text = getString(R.string.spot_router_spread, state.directionSpreadDb.roundToInt())
            }
            state.usingBestSpotArrow && arrow != null -> {
                compassStatus.text = getString(
                    R.string.spot_best_dir,
                    directionWords(arrow),
                    state.bestSpotSteps,
                )
                compassHint.setText(R.string.spot_spin_hint)
            }
            else -> {
                val pct = (state.scanCoverage * 100f).roundToInt()
                compassStatus.text = if (pct >= 10) {
                    getString(R.string.spot_scanning_pct, pct)
                } else {
                    getString(R.string.spot_spin_title)
                }
                compassHint.setText(R.string.spot_spin_hint)
            }
        }

        // Instant culprits card
        val tips = liveTips(state)
        findViewById<View>(R.id.spot_tips_card).show(tips.isNotEmpty())
        if (tips.isNotEmpty()) {
            findViewById<TextView>(R.id.spot_tips).text = tips.joinToString("\n\n")
        }

        // Metrics card
        val rows = buildMetrics(state)
        val values = findViewById<ViewGroup>(R.id.spot_values)
        while (values.childCount > rows.size) values.removeViewAt(values.childCount - 1)
        while (values.childCount < rows.size) values.addView(ValueView(this))
        rows.forEachIndexed { i, (label, value) ->
            (values.getChildAt(i) as ValueView).set(label, value)
        }

        // Opt-in scan button only when location permission isn't granted yet
        findViewById<Button>(R.id.scan_nearby).show(!state.snapshot.hasScanPermission)
    }

    private fun directionWords(relativeDeg: Float): String = when {
        abs(relativeDeg) <= 25f -> getString(R.string.spot_ahead)
        abs(relativeDeg) >= 155f -> getString(R.string.spot_behind)
        relativeDeg > 0f -> getString(R.string.spot_right)
        else -> getString(R.string.spot_left)
    }

    private fun liveTips(state: SpotState): List<String> = buildList {
        val snap = state.snapshot
        val cur = snap.signalDbm
        if (cur != null && snap.strongerSameSsidDbm != null && snap.strongerSameSsidDbm - cur >= 10) {
            add(getString(R.string.spot_tip_sticky_ap, snap.strongerSameSsidDbm - cur))
        }
        if (snap.frequencyMhz != null && snap.frequencyMhz < 2500 && snap.betterBandMhz != null) {
            val band = if (snap.betterBandMhz >= 5925) "6 GHz" else "5 GHz"
            add(getString(R.string.spot_tip_better_band, band))
        }
        val tx = snap.txMbps
        val rx = snap.rxMbps ?: snap.linkMbps
        if (tx != null && rx != null && tx in 1..30 && rx >= 100 && rx >= tx * 4) {
            add(getString(R.string.spot_tip_asymmetric, rx, tx))
        }
        if (snap.sameChannelAps != null && snap.sameChannelAps >= 4 && snap.channel != null) {
            val rec = snap.recommendedChannel
            add(
                if (rec != null) {
                    getString(R.string.spot_tip_channel_switch, snap.sameChannelAps, snap.channel, rec)
                } else {
                    getString(R.string.spot_tip_channel_busy, snap.sameChannelAps, snap.channel)
                },
            )
        }
        if (snap.frequencyMhz != null && snap.frequencyMhz < 2500 && snap.bluetoothActive) {
            add(getString(R.string.spot_tip_bluetooth))
        }
        if (snap.powerSave) {
            add(getString(R.string.spot_tip_power_save))
        }
    }

    private fun buildMetrics(state: SpotState): List<Pair<String, String>> = buildList {
        val snap = state.snapshot
        snap.signalDbm?.let { add(getString(R.string.spot_metric_signal) to "$it dBm") }
        val bandParts = listOfNotNull(
            snap.bandLabel,
            snap.standardLabel,
            snap.channel?.let { "ch $it" },
            snap.channelWidthMhz?.let { "$it MHz" },
        )
        if (bandParts.isNotEmpty()) {
            add(getString(R.string.spot_metric_band) to bandParts.joinToString(" · "))
        }
        val tx = snap.txMbps
        val rx = snap.rxMbps
        when {
            tx != null && rx != null ->
                add(getString(R.string.spot_metric_link) to "$tx / $rx Mbps")
            snap.linkMbps != null ->
                add(getString(R.string.spot_metric_link) to "${snap.linkMbps} Mbps")
        }
        state.routerDelayMs?.let {
            add(getString(R.string.spot_metric_router) to getString(R.string.milliseconds, it.roundToInt()))
        }
        snap.rttDistanceMeters?.let {
            add(getString(R.string.spot_metric_distance) to getString(R.string.spot_meters, it))
        }
        snap.sameChannelAps?.let {
            add(getString(R.string.spot_metric_neighbors) to "$it")
        }
    }

    private companion object {
        const val REQ_LOCATION = 4102
        const val HAPTIC_COOLDOWN_MS = 1_500L
    }
}
