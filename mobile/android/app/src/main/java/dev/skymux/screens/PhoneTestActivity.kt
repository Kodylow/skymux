package dev.skymux.screens

import android.content.ActivityNotFoundException
import android.content.Intent
import android.net.Uri
import android.net.VpnService
import android.os.Bundle
import android.provider.Settings
import android.view.View
import android.view.ViewGroup
import android.view.WindowManager
import android.widget.Button
import android.widget.ProgressBar
import android.widget.TextView
import android.widget.Toast
import dev.skymux.R
import dev.skymux.background.Components
import dev.skymux.background.PhoneStep
import dev.skymux.background.PhoneTest
import dev.skymux.engine.VpnState
import dev.skymux.state.PhoneOutcome
import dev.skymux.state.PhoneReport
import dev.skymux.state.PhoneResult
import java.text.NumberFormat
import kotlin.math.roundToInt

/** Tests SkyMux on this phone and ends in a report that the person can paste anywhere. */
class PhoneTestActivity : Page() {
    /** The browser covers this screen, which has to come back once it is done. */
    private var isBrowserOpen = false
    private var isVisible = false

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        setPage(R.layout.activity_phone_test, R.string.phone_test)
        isBrowserOpen = savedInstanceState?.getBoolean(BROWSER) ?: false
        if (savedInstanceState == null) PhoneTest.findInterrupted(this)
        onTap(R.id.skip) { PhoneTest.skip() }
        onTap(R.id.open_wifi) { openWifi() }
        PhoneTest.listen(this, ::render)
    }

    override fun onSaveInstanceState(outState: Bundle) {
        super.onSaveInstanceState(outState)
        outState.putBoolean(BROWSER, isBrowserOpen)
    }

    override fun onStart() {
        super.onStart()
        isVisible = true
        render(PhoneTest.state)
    }

    override fun onStop() {
        isVisible = false
        super.onStop()
    }

    /** Listens behind the browser too, so this can't end in onStop like on the other screens. */
    override fun onDestroy() {
        PhoneTest.stopListening(this)
        super.onDestroy()
    }

    private fun render(state: PhoneTest.State) {
        val step = (state as? PhoneTest.State.Running)?.step
        val finished = (state as? PhoneTest.State.Finished)?.report
        val text = finished?.text() ?: (state as? PhoneTest.State.Interrupted)?.text
        val canStart = VpnState.isOn || VpnService.prepare(this) == null

        findViewById<TextView>(R.id.intro).setTextOrHide(
            when {
                state != PhoneTest.State.Ready -> null
                canStart -> getString(R.string.phone_intro)
                else -> getString(R.string.phone_needs_skymux)
            },
        )
        findViewById<View>(R.id.progress).show(step != null)
        step?.let(::showStep)
        findViewById<View>(R.id.result).show(text != null)
        text?.let { showResult(finished, it) }
        findViewById<Button>(R.id.run).apply {
            setText(
                when {
                    step != null -> R.string.fix_stop
                    !canStart -> R.string.turn_on_skymux
                    text != null -> R.string.phone_again
                    else -> R.string.phone_start
                },
            )
            val quiet = step != null || text != null
            setBackgroundResource(if (quiet) R.drawable.button_quiet else R.drawable.button_main)
            setTextColor(getColor(if (quiet) R.color.sky_ink else R.color.sky_on_accent))
            setOnClickListener {
                when {
                    step != null -> PhoneTest.stop()
                    canStart -> PhoneTest.start(this@PhoneTestActivity)
                    else -> startActivity(Components.turnOn(this@PhoneTestActivity))
                }
            }
        }
        if (step != null) {
            window.addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
        } else {
            window.clearFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
        }
        followBrowser(step)
    }

    private fun showStep(step: PhoneStep) {
        findViewById<TextView>(R.id.step).setTextOrHide(getString(step.title))
        findViewById<TextView>(R.id.ask).setTextOrHide(if (step.asks == 0) null else getString(step.asks))
        findViewById<ProgressBar>(R.id.step_bar).apply {
            max = PhoneStep.entries.size
            progress = step.ordinal + 1
        }
        findViewById<View>(R.id.open_wifi).show(step == PhoneStep.WIFI_OFF || step == PhoneStep.WIFI_ON)
        findViewById<View>(R.id.skip).show(step.asks != 0)
    }

    private fun followBrowser(step: PhoneStep?) {
        // Android opens nothing for a screen that nobody sees.
        if (isVisible) PhoneTest.takePage()?.let(::openBrowser)
        if (!isBrowserOpen || step == PhoneStep.BROWSER) return
        isBrowserOpen = false
        // Closes the browser's page, which opened on top of this screen.
        startActivity(
            Intent(this, javaClass).addFlags(Intent.FLAG_ACTIVITY_CLEAR_TOP or Intent.FLAG_ACTIVITY_SINGLE_TOP),
        )
    }

    private fun openBrowser(url: String) {
        // This extra asks browsers for a page on top of this app instead of a new tab. Those that don't
        // know it open a tab, and the page then tells the person to come back.
        val session = Bundle().apply { putBinder(CUSTOM_TAB, null) }
        try {
            startActivity(Intent(Intent.ACTION_VIEW, Uri.parse(url)).putExtras(session))
            isBrowserOpen = true
        } catch (_: ActivityNotFoundException) {
            PhoneTest.skip()
        }
    }

    private fun openWifi() = try {
        startActivity(Intent(Settings.Panel.ACTION_WIFI))
    } catch (_: ActivityNotFoundException) {
        startActivity(Intent(Settings.ACTION_WIFI_SETTINGS))
    }

    /** [report] is null when only the text of a test that ended early is left. */
    private fun showResult(report: PhoneReport?, text: String) {
        findViewById<TextView>(R.id.verdict).setTextOrHide(
            when {
                report == null || report.stoppedAt != null -> getString(R.string.phone_ended_early)
                report.failed > 0 -> resources.getQuantityString(R.plurals.phone_failed, report.failed, report.failed)
                !report.provesApps -> getString(R.string.phone_unfinished)
                else -> getString(R.string.phone_all_work)
            },
        )
        findViewById<TextView>(R.id.untested).setTextOrHide(
            when {
                report == null -> getString(R.string.phone_interrupted)
                report.untested > 0 ->
                    resources.getQuantityString(R.plurals.phone_untested, report.untested, report.untested)
                else -> null
            },
        )
        findViewById<ViewGroup>(R.id.checks).apply {
            show(report != null)
            removeAllViews()
            report?.results?.forEach { addView(ValueView(context).apply { set(getString(it.check.title), value(it)) }) }
        }
        findViewById<TextView>(R.id.report).setTextOrHide(text)
        onTap(R.id.copy) {
            copy(text)
            Toast.makeText(this, R.string.phone_copied, Toast.LENGTH_SHORT).show()
        }
    }

    private fun value(result: PhoneResult): String = when (result.outcome) {
        PhoneOutcome.FAILED -> getString(R.string.phone_result_failed)
        PhoneOutcome.NOT_TESTED -> getString(R.string.phone_result_not_tested)
        PhoneOutcome.WORKED -> result.shown?.let(::number) ?: getString(R.string.phone_result_worked)
    }

    private fun number(shown: PhoneResult.Shown): String {
        val value = number(shown.value, shown.unit)
        val without = shown.without ?: return value
        return getString(R.string.phone_compared, value, number(without, shown.unit))
    }

    private fun number(value: Double, unit: PhoneResult.Unit): String = when (unit) {
        PhoneResult.Unit.MBPS -> getString(R.string.record_mbps, short(value))
        PhoneResult.Unit.PERCENT -> getString(R.string.phone_percent, short(value))
        PhoneResult.Unit.MILLISECONDS ->
            if (value >= 1000) {
                getString(R.string.seconds, short(value / 1000))
            } else {
                getString(R.string.milliseconds, value.roundToInt())
            }
    }

    private fun short(value: Double): String =
        NumberFormat.getInstance().apply { maximumFractionDigits = 1 }.format(value)

    private companion object {
        const val BROWSER = "browser"
        const val CUSTOM_TAB = "android.support.customtabs.extra.SESSION"
    }
}
