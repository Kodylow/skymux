package dev.skymux.screens

import android.os.Bundle
import android.view.View
import android.widget.Button
import android.widget.ProgressBar
import android.widget.TextView
import dev.skymux.R
import dev.skymux.background.Components
import dev.skymux.engine.VpnState
import dev.skymux.state.CredentialStore
import dev.skymux.state.SpeedCheck
import java.util.Locale
import kotlin.math.max
import kotlin.math.roundToInt

class SpeedCheckActivity : Page() {
    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        setPage(R.layout.activity_speed, R.string.speed_check)
        if (savedInstanceState == null) SpeedCheck.forget()
    }

    override fun onStart() {
        super.onStart()
        SpeedCheck.listen(this, ::render)
    }

    override fun onStop() {
        SpeedCheck.stopListening(this)
        super.onStop()
    }

    private fun render(state: SpeedCheck.State) {
        val button = findViewById<Button>(R.id.run)
        val intro = findViewById<TextView>(R.id.intro)
        val isOn = VpnState.isOn
        val boosted = CredentialStore(this).getMode() == CredentialStore.MODE_RELAY
        val finished = state is SpeedCheck.State.Finished
        findViewById<View>(R.id.result).show(finished)
        if (state is SpeedCheck.State.Finished) showResult(state)

        if (!isOn && !finished) {
            intro.setTextOrHide(getString(R.string.speed_needs_on))
            button.setText(R.string.turn_on_skymux)
            button.setOnClickListener {
                startActivity(Components.turnOn(this))
                finish()
            }
            return
        }
        intro.setTextOrHide(
            when {
                finished -> null
                state == SpeedCheck.State.Failed -> getString(R.string.speed_failed_text)
                else -> getString(R.string.speed_intro)
            },
        )
        button.setText(
            when (state) {
                SpeedCheck.State.Ready -> R.string.speed_start
                SpeedCheck.State.Checking -> R.string.checking
                else -> R.string.speed_again
            },
        )
        button.setBackgroundResource(if (finished) R.drawable.button_quiet else R.drawable.button_main)
        button.setTextColor(getColor(if (finished) R.color.sky_ink else R.color.sky_on_accent))
        button.setOnClickListener { if (VpnState.isOn) SpeedCheck.start(boosted) else SpeedCheck.forget() }
    }

    private fun showResult(finished: SpeedCheck.State.Finished) {
        val result = finished.result
        findViewById<TextView>(R.id.verdict).setTextOrHide(
            when {
                // One load each way shows that both work, but is too little to compare.
                !finished.boosted -> getString(R.string.speed_loaded)
                result.isBetter ->
                    getString(R.string.speed_better, String.format(Locale.getDefault(), "%.1f", result.ratio))
                else -> getString(R.string.speed_same)
            },
        )
        val longest = max(result.withoutMs, result.withMs)
        showTime(R.id.without, R.id.without_bar, R.string.speed_without, result.withoutMs, longest)
        showTime(R.id.with, R.id.with_bar, R.string.speed_with, result.withMs, longest)
        findViewById<TextView>(R.id.note).text =
            if (finished.boosted) getString(R.string.speed_note, result.rounds) else getString(R.string.speed_note_direct)
    }

    private fun showTime(valueId: Int, barId: Int, label: Int, ms: Double, longest: Double) {
        findViewById<ValueView>(valueId).set(getString(label), time(ms))
        val bar = findViewById<ProgressBar>(barId)
        bar.progress = (ms / longest * bar.max).roundToInt()
    }

    private fun time(ms: Double): String =
        if (ms >= 1000) {
            getString(R.string.seconds, String.format(Locale.getDefault(), "%.1f", ms / 1000))
        } else {
            getString(R.string.milliseconds, ms.roundToInt())
        }
}
