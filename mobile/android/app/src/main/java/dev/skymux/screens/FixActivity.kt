package dev.skymux.screens

import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.view.View
import android.view.ViewGroup
import android.view.WindowManager
import android.widget.Button
import android.widget.LinearLayout
import android.widget.ProgressBar
import android.widget.TextView
import dev.skymux.R
import dev.skymux.background.Components
import dev.skymux.engine.SkyMuxBridge
import dev.skymux.engine.VpnState
import dev.skymux.state.AppPrefs
import dev.skymux.state.CredentialStore
import dev.skymux.state.FixResult
import dev.skymux.state.SlowCause
import dev.skymux.state.WifiFix
import java.text.NumberFormat
import kotlin.math.max
import kotlin.math.roundToInt

/** Names what slows the internet down, tries what SkyMux can do about it, and shows whether that helped. */
class FixActivity : Page() {
    private val main = Handler(Looper.getMainLooper())
    private val poll = Runnable { showStep() }
    private var showsNumbers = false

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        setPage(R.layout.activity_fix, R.string.fix)
        if (savedInstanceState == null) WifiFix.forget()
        onTap(R.id.numbers_toggle) { showNumbers(!showsNumbers) }
        showNumbers(savedInstanceState?.getBoolean(KEY_NUMBERS) ?: false)
    }

    override fun onSaveInstanceState(outState: Bundle) {
        super.onSaveInstanceState(outState)
        outState.putBoolean(KEY_NUMBERS, showsNumbers)
    }

    override fun onStart() {
        super.onStart()
        WifiFix.listen(this, ::render)
    }

    override fun onStop() {
        WifiFix.stopListening(this)
        main.removeCallbacks(poll)
        if (!isChangingConfigurations) WifiFix.leave()
        super.onStop()
    }

    private fun render(state: WifiFix.State) {
        val checking = state == WifiFix.State.Checking
        val finished = state as? WifiFix.State.Finished
        findViewById<TextView>(R.id.intro).setTextOrHide(
            when (state) {
                WifiFix.State.Ready -> getString(R.string.fix_intro)
                WifiFix.State.Checking -> getString(R.string.fix_keep_open)
                WifiFix.State.Failed -> getString(R.string.fix_failed)
                WifiFix.State.Left -> getString(R.string.fix_left)
                is WifiFix.State.Finished -> summary(state.result)
            },
        )
        findViewById<View>(R.id.progress).show(checking)
        findViewById<View>(R.id.result).show(finished != null)
        finished?.let { showResult(it.result, it.before) }
        val hasAction = showAction(finished?.result)
        findViewById<Button>(R.id.run).apply {
            setText(
                when {
                    checking -> R.string.fix_stop
                    state == WifiFix.State.Ready -> R.string.fix_start
                    else -> R.string.fix_again
                },
            )
            val quiet = checking || hasAction
            setBackgroundResource(if (quiet) R.drawable.button_quiet else R.drawable.button_main)
            setTextColor(getColor(if (quiet) R.color.sky_ink else R.color.sky_on_accent))
            setOnClickListener { if (checking) WifiFix.stop() else WifiFix.start(this@FixActivity) }
        }
        main.removeCallbacks(poll)
        if (checking) {
            window.addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
            showStep()
        } else {
            window.clearFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
        }
    }

    private fun showStep() {
        // The native library reports 0 until it has begun.
        val step = SkyMuxBridge.fixStep().coerceIn(1, STEPS.size)
        findViewById<TextView>(R.id.step).setTextOrHide(getString(STEPS[step - 1]))
        findViewById<ProgressBar>(R.id.step_bar).apply {
            max = STEPS.size
            progress = step
        }
        main.postDelayed(poll, POLL_MS)
    }

    /** Null when the causes below say it all. */
    private fun summary(result: FixResult): String? = when {
        !result.isComplete -> getString(R.string.fix_incomplete)
        result.causes.isEmpty() -> getString(R.string.fix_fine)
        else -> null
    }

    private fun showResult(result: FixResult, before: FixResult?) {
        findViewById<ViewGroup>(R.id.causes).apply {
            removeAllViews()
            result.causes.forEach { addView(card(it)) }
        }
        showPages(result, before)
        findViewById<ViewGroup>(R.id.numbers).apply {
            removeAllViews()
            addView(row(R.string.fix_wifi_delay, delay(result.wifiMs)))
            addView(row(R.string.fix_internet_delay, delay(result.internetMs)))
            addView(row(R.string.fix_busy_delay, delay(result.busyMs)))
            addView(row(R.string.record_download, speed(result.downloadMbps)))
            addView(row(R.string.record_upload, speed(result.uploadMbps)))
        }
    }

    private fun showNumbers(show: Boolean) {
        showsNumbers = show
        findViewById<Button>(R.id.numbers_toggle)
            .setText(if (show) R.string.fix_hide_numbers else R.string.fix_show_numbers)
        findViewById<View>(R.id.numbers).show(show)
    }

    private fun card(cause: SlowCause): View {
        val view = layoutInflater.inflate(R.layout.fix_cause, findViewById(R.id.causes), false) as LinearLayout
        view.findViewById<TextView>(R.id.title).text = cause.title
        view.findViewById<TextView>(R.id.explanation).text = cause.explanation
        view.findViewById<TextView>(R.id.advice).text = cause.advice
        return view
    }

    private fun showPages(result: FixResult, before: FixResult?) {
        val without = result.pageWithout
        findViewById<View>(R.id.pages).show(without != null)
        if (without == null) return
        val with = result.pageWith
        val tried = getString(if (result.fix == FixResult.Fix.BOOST) R.string.fix_with_boost else R.string.fix_with)
        findViewById<TextView>(R.id.verdict).text = when {
            with == null -> getString(R.string.fix_page_only, seconds(without))
            result.isBetter -> getString(R.string.fix_better, number(without / max(with, SHORTEST)))
            else -> getString(R.string.fix_same)
        }
        val longest = max(without, with ?: 0.0)
        showTime(R.id.without, R.id.without_bar, getString(R.string.fix_without), without, longest)
        showTime(R.id.with, R.id.with_bar, tried, with, longest)
        val previous = before?.pageWithout
        findViewById<TextView>(R.id.note).setTextOrHide(
            when {
                previous != null -> getString(R.string.fix_before, seconds(previous), seconds(without))
                with != null -> getString(R.string.fix_note, LOADS)
                else -> null
            },
        )
    }

    private fun showTime(valueId: Int, barId: Int, label: String, time: Double?, longest: Double) {
        findViewById<View>(valueId).show(time != null)
        val bar = findViewById<ProgressBar>(barId)
        bar.show(time != null)
        if (time == null) return
        findViewById<ValueView>(valueId).set(label, seconds(time))
        bar.progress = (time / max(longest, SHORTEST) * bar.max).roundToInt()
    }

    /** Offers to keep what helped, unless it is on already. */
    private fun showAction(result: FixResult?): Boolean {
        val store = CredentialStore(this)
        val hasBoostOn = VpnState.isOn && store.hasRelay() && store.getMode() == CredentialStore.MODE_RELAY
        val hasFastNames = VpnState.isOn && AppPrefs(this).fastNames
        val fix = result?.fix?.takeIf { result.isBetter }
        val label = when {
            result == null || hasBoostOn -> null
            fix == FixResult.Fix.BOOST -> R.string.turn_on_boost
            fix == FixResult.Fix.FAST_NAMES && !hasFastNames -> R.string.fix_use_fast_names
            fix == FixResult.Fix.SKYMUX && !VpnState.isOn -> R.string.turn_on_skymux
            result.boostMayHelp -> R.string.get_boost
            else -> null
        }
        findViewById<TextView>(R.id.action_note).setTextOrHide(
            when (label) {
                R.string.fix_use_fast_names -> getString(R.string.fast_names_summary)
                R.string.get_boost -> getString(R.string.fix_boost_may_help)
                else -> null
            },
        )
        findViewById<Button>(R.id.action).apply {
            show(label != null)
            label?.let(::setText)
            setOnClickListener { if (fix == null || fix == FixResult.Fix.BOOST) turnOnBoost() else turnOn(fix) }
        }
        return label != null
    }

    private fun turnOn(fix: FixResult.Fix) {
        if (fix == FixResult.Fix.FAST_NAMES) {
            AppPrefs(this).fastNames = true
            // With Boost the server looks websites up, so this only works without it.
            CredentialStore(this).setMode(CredentialStore.MODE_DIRECT)
        }
        startActivity(Components.turnOn(this))
    }

    private fun row(label: Int, value: String) = ValueView(this).apply { set(getString(label), value) }

    private fun delay(ms: Double?) =
        ms?.let { getString(R.string.milliseconds, it.roundToInt()) } ?: getString(R.string.record_unknown)

    private fun speed(mbps: Double?) =
        mbps?.let { getString(R.string.record_mbps, number(it)) } ?: getString(R.string.record_unknown)

    private fun seconds(value: Double) = getString(R.string.seconds, number(value))

    private fun number(value: Double): String =
        NumberFormat.getInstance().apply { maximumFractionDigits = 1 }.format(value)

    private companion object {
        const val KEY_NUMBERS = "numbers"
        const val POLL_MS = 300L
        const val SHORTEST = 0.01

        /** Page loads each way, `TURNS` in the Rust check. */
        const val LOADS = 3

        /** In the order of `Stage` in the Rust check, and trying the fix last. */
        val STEPS = listOf(
            R.string.record_step_connect,
            R.string.fix_step_listen,
            R.string.fix_step_download,
            R.string.record_step_upload,
            R.string.fix_step_try,
        )
    }
}
