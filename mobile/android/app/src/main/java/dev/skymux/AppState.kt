package dev.skymux

import android.content.Context
import android.content.SharedPreferences
import android.os.Handler
import android.os.Looper
import java.util.concurrent.Executor
import java.util.concurrent.Executors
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

    var shakeToReport: Boolean
        get() = prefs.getBoolean("shake_to_report", false)
        set(value) = prefs.edit().putBoolean("shake_to_report", value).apply()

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

/**
 * Work that must outlive a rotation, such as redeeming a one-time code. The screen on show listens;
 * whichever screen comes next picks up the latest [state].
 */
internal abstract class LongTask<S : Any>(initial: S) {
    protected val main = Handler(Looper.getMainLooper())
    private var screen: Any? = null
    private var listener: ((S) -> Unit)? = null

    /** Only touched on the main thread. */
    var state: S = initial
        private set

    fun listen(on: Any, onChange: (S) -> Unit) {
        screen = on
        listener = onChange
        onChange(state)
    }

    /** Android stops a screen only after the next one has started, which may be listening by now. */
    fun stopListening(on: Any) {
        if (on !== screen) return
        screen = null
        listener = null
    }

    protected fun set(next: S) {
        state = next
        listener?.invoke(next)
    }

    /** Runs [work] away from the main thread, then shows what it returns. */
    protected fun run(during: S, work: () -> S) {
        set(during)
        Background.execute {
            val result = work()
            main.post { set(result) }
        }
    }
}

/** Shared worker threads, so a slow flight lookup never holds up a pass check. */
internal object Background : Executor {
    private val pool = Executors.newCachedThreadPool { task -> Thread(task, "skymux-ui").apply { isDaemon = true } }

    override fun execute(task: Runnable) = pool.execute(task)
}
