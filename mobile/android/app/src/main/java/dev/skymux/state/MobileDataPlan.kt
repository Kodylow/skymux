package dev.skymux.state

import android.content.Context
import android.content.SharedPreferences
import java.time.LocalDate
import java.time.YearMonth

/**
 * Whether SkyMux may use mobile data beside Wi-Fi, how much of it a month, and what it used. Only the
 * data that SkyMux adds to Wi-Fi counts here, not what the phone uses without Wi-Fi.
 */
internal class MobileDataPlan(context: Context, private val today: () -> LocalDate = LocalDate::now) {
    private val prefs: SharedPreferences =
        context.applicationContext.getSharedPreferences("skymux_mobile_data", Context.MODE_PRIVATE)

    /** Android keeps only a weak reference to a listener, so this one has to stay somewhere. */
    private var listener: SharedPreferences.OnSharedPreferenceChangeListener? = null

    /** Off until the person turns it on, because mobile data costs money. */
    var isOn: Boolean
        get() = prefs.getBoolean(KEY_ON, false)
        set(value) = prefs.edit().putBoolean(KEY_ON, value).apply()

    /** Most that may be used in a calendar month. */
    var limitBytes: Long
        get() = prefs.getLong(KEY_LIMIT, LIMITS.first())
        set(value) = prefs.edit().putLong(KEY_LIMIT, value).apply()

    val month: YearMonth get() = YearMonth.from(today())

    val usedBytes: Long
        get() = if (prefs.getString(KEY_MONTH, null) == month.toString()) prefs.getLong(KEY_USED, 0L) else 0L

    val leftBytes: Long get() = (limitBytes - usedBytes).coerceAtLeast(0L)

    /** The engine stops up to 1 MB early, because some data is already on its way. */
    val isUsedUp: Boolean get() = leftBytes <= RESERVE_BYTES

    /** When the count starts again. */
    val renewsOn: LocalDate get() = month.plusMonths(1).atDay(1)

    @Synchronized
    fun add(bytes: Long) {
        if (bytes <= 0) return
        prefs.edit().putLong(KEY_USED, usedBytes + bytes).putString(KEY_MONTH, month.toString()).apply()
    }

    /** Calls [action] whenever the person changes the switch or the limit. */
    fun onChoice(action: () -> Unit) {
        listener = SharedPreferences.OnSharedPreferenceChangeListener { _, key ->
            if (key == KEY_ON || key == KEY_LIMIT) action()
        }
        prefs.registerOnSharedPreferenceChangeListener(listener)
    }

    fun ignoreChoices() = prefs.unregisterOnSharedPreferenceChangeListener(listener)

    companion object {
        private const val KEY_ON = "on"
        private const val KEY_LIMIT = "limit_bytes"
        private const val KEY_MONTH = "used_in_month"
        private const val KEY_USED = "used_bytes"
        private const val RESERVE_BYTES = 1_000_000L
        private const val GB = 1_000_000_000L

        /** What the person can choose from. The first is used until they do. */
        val LIMITS = listOf(GB / 2, GB, 2 * GB, 5 * GB, 10 * GB)
    }
}
