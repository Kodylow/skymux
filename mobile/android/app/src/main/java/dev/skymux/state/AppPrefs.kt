package dev.skymux.state

import android.content.Context
import android.content.SharedPreferences
import dev.skymux.R
import java.util.concurrent.TimeUnit

/** Small choices and facts the screens remember. Secrets belong in [CredentialStore]. */
internal class AppPrefs(context: Context) {
    private val prefs: SharedPreferences =
        context.applicationContext.getSharedPreferences("skymux_ui", Context.MODE_PRIVATE)

    /** True once the person has accepted the notice shown before Android's VPN prompt. */
    var vpnNoticeAccepted: Boolean
        get() = prefs.getBoolean("vpn_notice_accepted", false)
        set(value) = prefs.edit().putBoolean("vpn_notice_accepted", value).apply()

    /** True once the person has read that the server can read Express pages. */
    var expressNoticeAccepted: Boolean
        get() = prefs.getBoolean("express_notice_accepted", false)
        set(value) = prefs.edit().putBoolean("express_notice_accepted", value).apply()

    /** Keep every page that doesn't open for lack of a connection, without a tap each time. */
    var keepsFailedPages: Boolean
        get() = prefs.getBoolean("keeps_failed_pages", false)
        set(value) = prefs.edit().putBoolean("keeps_failed_pages", value).apply()

    /** While an Express page is open, load the stories it links to. The server can read them. */
    var loadsNextPages: Boolean
        get() = prefs.getBoolean("loads_next_pages", false)
        set(value) = prefs.edit().putBoolean("loads_next_pages", value).apply()

    /** Whether this phone may try settings and share how they did, or null until the person chose. */
    var shareLearning: Boolean?
        get() = if (prefs.contains("share_learning")) prefs.getBoolean("share_learning", false) else null
        set(value) = prefs.edit().apply {
            if (value == null) remove("share_learning") else putBoolean("share_learning", value)
        }.apply()

    /** When SkyMux came on, or 0 once it is turned off or fails. Not 0 while it is off: the app ended. */
    var onSince: Long
        get() = prefs.getLong("on_since", 0)
        set(value) = prefs.edit().putLong("on_since", value).apply()

    /** When SkyMux last turned itself on because the app had ended. */
    var revivedAt: Long
        get() = prefs.getLong("revived_at", 0)
        set(value) = prefs.edit().putLong("revived_at", value).apply()

    var shakeToReport: Boolean
        get() = prefs.getBoolean("shake_to_report", false)
        set(value) = prefs.edit().putBoolean("shake_to_report", value).apply()

    /** Without Boost, look websites up at Cloudflare instead of the Wi-Fi's own server. */
    var fastNames: Boolean
        get() = prefs.getBoolean("fast_names", false)
        set(value) = prefs.edit().putBoolean("fast_names", value).apply()

    /**
     * With Boost, send sites that are closer than the server through it too. On by default, because a
     * direct connection can't move from Wi-Fi to mobile data, and phones do that often.
     */
    var alwaysBoost: Boolean
        get() = prefs.getBoolean("always_boost", true)
        set(value) = prefs.edit().putBoolean("always_boost", value).apply()

    /** When the saved pass ends, in seconds since 1970, or 0 when unknown or not a pass. */
    var passEndsAt: Long
        get() = prefs.getLong("pass_ends_at", 0L)
        set(value) = prefs.edit().putLong("pass_ends_at", value).apply()

    fun passEnded(nowMs: Long = System.currentTimeMillis()): Boolean =
        passEndsAt in 1..TimeUnit.MILLISECONDS.toSeconds(nowMs)

    fun passTimeLeft(context: Context, nowMs: Long = System.currentTimeMillis()): String? {
        if (passEndsAt == 0L) return null
        val hours = TimeUnit.SECONDS.toHours(passEndsAt - TimeUnit.MILLISECONDS.toSeconds(nowMs)).toInt()
        return when {
            passEnded(nowMs) -> context.getString(R.string.boost_ended)
            hours < 1 -> context.getString(R.string.under_an_hour_left)
            hours < HOURS_SHOWN_AS_HOURS -> context.resources.getQuantityString(R.plurals.hours_left, hours, hours)
            else -> (hours / HOURS_IN_DAY).let { context.resources.getQuantityString(R.plurals.days_left, it, it) }
        }
    }

    private companion object {
        const val HOURS_IN_DAY = 24
        const val HOURS_SHOWN_AS_HOURS = 48
    }
}
