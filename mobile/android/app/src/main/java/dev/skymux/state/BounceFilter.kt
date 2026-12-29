package dev.skymux.state

import android.view.MotionEvent

/**
 * Tells a finger that bounces from one that taps again. Goes by when the screen was touched, because a busy
 * phone handles two honest taps right after each other.
 */
internal class BounceFilter {
    private var liftedAt = Long.MIN_VALUE / 2
    private var isBounce = false

    /** Whether to leave out this part of a touch. [at] is the time of the event. */
    fun ignores(action: Int, at: Long): Boolean {
        if (action == MotionEvent.ACTION_DOWN) isBounce = at - liftedAt < BOUNCE_MS
        if (action == MotionEvent.ACTION_UP) liftedAt = at
        return isBounce
    }

    private companion object {
        const val BOUNCE_MS = 100L
    }
}
