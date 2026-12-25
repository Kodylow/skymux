package dev.skymux.background

import android.content.Context
import dev.skymux.R
import dev.skymux.state.PhoneReport

/** What the test is doing, in order. [asks] marks the steps where the person has to do something. */
internal enum class PhoneStep(val title: Int, val asks: Int = 0) {
    WIFI(R.string.phone_step_wifi),
    TURN_ON(R.string.phone_step_turn_on),
    BROWSER(R.string.phone_step_browser),
    PAGES(R.string.phone_step_pages),
    REST(R.string.phone_step_rest),
    WIFI_OFF(R.string.phone_step_wifi_off, asks = R.string.phone_step_wifi_off_text),
    WIFI_ON(R.string.phone_step_wifi_on, asks = R.string.phone_step_wifi_on_text),
    SCREEN(R.string.phone_step_screen, asks = R.string.phone_step_screen_text),
    TURN_OFF(R.string.phone_step_turn_off),
}

/** What a running test needs from whoever shows it. */
internal interface PhoneTestScreen {
    /** The person stopped the test. */
    class Stopped : Exception()

    /** Shows [step], and opens the page at [url] in the browser if there is one. */
    fun ask(step: PhoneStep, url: String? = null)

    /** Keeps the results so far, in case the app doesn't survive the next step. */
    fun keep(context: Context, report: PhoneReport)

    /**
     * Returns true once [done] is, or false after [ms] or when the person skips this. Throws
     * [Stopped] when they stop the test.
     */
    fun waitFor(ms: Long, canSkip: Boolean = false, done: () -> Boolean): Boolean
}
