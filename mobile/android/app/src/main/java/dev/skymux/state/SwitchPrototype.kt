package dev.skymux.state

import android.content.Context
import android.content.SharedPreferences

/**
 * Which other way of turning on is being tried, or null for the one people have. Not a setting: a tester
 * sets it once, and the ways that lose are deleted.
 *
 * `adb shell am start -n dev.skymux/.screens.MainActivity --es prototype_switch quiet` in debug builds.
 */
internal enum class SwitchPrototype {
    /** Says less: nothing moves, and there is a sentence only when it helps. */
    QUIET,

    /** The proof is what the person's own apps received, not a page SkyMux loads for itself. */
    PAGES,

    /** Connects while the switch is still off, so that the tap has nothing to wait for. */
    READY,
    ;

    companion object {
        const val KEY = "prototype_switch"

        fun of(context: Context): SwitchPrototype? =
            prefs(context).getString(KEY, null)?.let { chosen -> entries.find { it.name.equals(chosen, ignoreCase = true) } }

        fun choose(context: Context, name: String) = prefs(context).edit().putString(KEY, name).apply()

        private fun prefs(context: Context): SharedPreferences =
            context.applicationContext.getSharedPreferences("skymux_ui", Context.MODE_PRIVATE)
    }
}
