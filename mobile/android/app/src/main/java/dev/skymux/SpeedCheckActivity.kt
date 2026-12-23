package dev.skymux

import android.os.Bundle
import android.view.View
import android.widget.Button
import android.widget.ProgressBar
import android.widget.TextView
import org.json.JSONException
import org.json.JSONObject
import java.util.Locale
import kotlin.math.max
import kotlin.math.roundToInt

/** Measured page-load times. Exists only when every load, both ways, really returned a page. */
internal data class SpeedResult(val withoutMs: Double, val withMs: Double, val rounds: Int) {
    /** How many times sooner pages start with SkyMux. */
    val ratio: Double get() = withoutMs / withMs

    val isBetter: Boolean get() = ratio >= WORTH_CLAIMING

    companion object {
        /** Smaller gains are within the noise of a few page loads. */
        private const val WORTH_CLAIMING = 1.1

        fun parse(json: String?): SpeedResult? = try {
            val run = JSONObject(json ?: "")
            val without = time(run.getJSONObject("baseline_direct"))
            val with = time(run.getJSONObject("skymux_socks_e2e"))
            if (without == null || with == null) null else SpeedResult(without, with, run.getInt("rounds"))
        } catch (_: JSONException) {
            null
        }

        /** Null if any load failed or came back empty: a closed connection is fast, but proves nothing. */
        private fun time(stats: JSONObject): Double? {
            val complete = stats.optInt("ok") > 0 && stats.optInt("ok") == stats.optInt("total") && stats.optLong("bytes") > 0
            return stats.optDouble("p50_ms", 0.0).takeIf { complete && it > 0.0 }
        }
    }
}

internal object SpeedCheck : LongTask<SpeedCheck.State>(State.Ready) {
    sealed interface State {
        data object Ready : State
        data object Checking : State
        data object Failed : State
        data class Finished(val result: SpeedResult, val boosted: Boolean) : State
    }

    private const val BOOST_ROUNDS = 3

    // Without Boost, SkyMux keeps a spare connection to a site it has just used, so a second load
    // would look far quicker than a first visit really is.
    private const val DIRECT_ROUNDS = 1

    fun start(boosted: Boolean) {
        if (state == State.Checking) return
        run(during = State.Checking) {
            val json = SkyMuxBridge.runAbProbe(null, if (boosted) BOOST_ROUNDS else DIRECT_ROUNDS)
            if (json == null) AppLogBuffer.log("SPEED", "Check failed: ${SkyMuxBridge.lastError()}")
            val result = SpeedResult.parse(json)
            if (result == null) State.Failed else State.Finished(result, boosted)
        }
    }

    /** An old result says nothing about the Wi-Fi the phone is on now. */
    fun forget() {
        if (state != State.Checking) set(State.Ready)
    }
}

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
        val isOn = FlightAssist.isOn()
        val boosted = CredentialStore(this).getMode() == CredentialStore.MODE_RELAY
        val finished = state is SpeedCheck.State.Finished
        findViewById<View>(R.id.result).show(finished)
        if (state is SpeedCheck.State.Finished) showResult(state)

        if (!isOn && !finished) {
            intro.setTextOrHide(getString(R.string.speed_needs_on))
            button.setText(R.string.turn_on_skymux)
            button.setOnClickListener {
                startActivity(MainActivity.turnOnIntent(this))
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
        button.setOnClickListener { if (FlightAssist.isOn()) SpeedCheck.start(boosted) else SpeedCheck.forget() }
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
