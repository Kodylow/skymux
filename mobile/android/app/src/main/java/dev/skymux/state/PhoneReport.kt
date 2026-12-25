package dev.skymux.state

import dev.skymux.R

/** What the phone test looks at, in the order of the results on screen. */
internal enum class PhoneCheck(val title: Int) {
    WIFI(R.string.phone_wifi),
    TURNS_ON(R.string.phone_turns_on),
    BOOST(R.string.boost),
    BROWSER(R.string.phone_browser),
    OTHER_APPS(R.string.phone_other_apps),
    CALLS(R.string.phone_calls),
    PAGE_TIME(R.string.phone_page_time),
    PROCESSOR(R.string.phone_processor),
    TO_MOBILE(R.string.phone_to_mobile),
    TO_WIFI(R.string.phone_to_wifi),
    KEEPS_CONNECTIONS(R.string.phone_keeps_connections),
    WAKES(R.string.phone_wakes),
    TURNS_OFF(R.string.phone_turns_off),
}

internal enum class PhoneOutcome {
    WORKED,
    FAILED,

    /** Skipped, or the network failed at the same thing without SkyMux. */
    NOT_TESTED,
}

/** [shown] is what is worth showing on screen. */
internal data class PhoneResult(
    val check: PhoneCheck,
    val outcome: PhoneOutcome,
    val facts: PhoneFacts = PhoneFacts(),
    val shown: Shown? = null,
) {
    enum class Unit { MILLISECONDS, MBPS, PERCENT }

    /** [without] is the same without SkyMux, where the two can be compared. */
    data class Shown(val value: Double, val unit: Unit, val without: Double? = null)
}

/**
 * Numbers for the report. It takes numbers, yes or no, and single words that are written in the code,
 * so no website, address, network name or key can end up in a report that someone pastes elsewhere.
 */
internal class PhoneFacts {
    private val facts = mutableListOf<String>()

    fun add(name: String, value: Long?) = put(name, value?.toString())

    fun add(name: String, value: Double?) = put(name, value?.let { "%.1f".format(java.util.Locale.ROOT, it) })

    fun add(name: String, value: Boolean) = put(name, if (value) "yes" else "no")

    /** Leaves out anything that isn't a plain word, such as a message with an address in it. */
    fun word(name: String, value: String?) = put(name, value?.takeIf(WORD::matches))

    private fun put(name: String, value: String?): PhoneFacts {
        if (value != null) facts += "$name=$value"
        return this
    }

    override fun toString() = facts.joinToString(" ")

    private companion object {
        val WORD = Regex("[a-z_]{1,30}")
    }
}

/** The phone itself, as the first lines of the report say it. */
internal data class PhoneDescription(
    val app: String,
    val android: String,
    val model: String,
    val facts: PhoneFacts,
)

internal data class PhoneReport(
    val phone: PhoneDescription,
    val results: List<PhoneResult>,
    val seconds: Long,
    /** The step it was at when it stopped, or null when it got to the end. */
    val stoppedAt: String? = null,
) {
    val failed: Int get() = count(PhoneOutcome.FAILED)
    val untested: Int get() = count(PhoneOutcome.NOT_TESTED)

    /** Without a browser, nothing has shown yet that other apps are online. */
    val provesApps: Boolean
        get() = results.any { it.check == PhoneCheck.BROWSER && it.outcome == PhoneOutcome.WORKED }

    private fun count(outcome: PhoneOutcome) = results.count { it.outcome == outcome }

    fun text(): String = buildList {
        add("SkyMux phone test")
        add("SkyMux ${phone.app}, Android ${phone.android}, ${phone.model}")
        add(phone.facts.toString())
        add("${count(PhoneOutcome.WORKED)} worked, $failed failed, $untested not tested, $seconds s")
        stoppedAt?.let { add("STOPPED during ${it.lowercase()}") }
        results.forEach { add("${it.outcome.word} ${it.check.name.lowercase()} ${it.facts}".trim()) }
    }.joinToString("\n")

    private val PhoneOutcome.word: String
        get() = when (this) {
            PhoneOutcome.WORKED -> "ok"
            PhoneOutcome.FAILED -> "FAILED"
            PhoneOutcome.NOT_TESTED -> "not_tested"
        }
}
