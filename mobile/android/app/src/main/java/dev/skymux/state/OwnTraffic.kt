package dev.skymux.state

/**
 * Notices when something arrives for the person's own apps, which proves more than a page that SkyMux
 * loads for itself, and costs nothing. Used on the main thread only.
 */
internal class OwnTraffic {
    private var counted = UNKNOWN
    private var arrivedAt = NEVER

    /** Call when the engine starts, whose counters then start at 0. */
    fun restart() {
        counted = 0
        arrivedAt = NEVER
    }

    /** What arrived on another network proves nothing about this one. */
    fun forget() {
        arrivedAt = NEVER
    }

    /** Takes the engine's count of received bytes. [isOwn] is false while a check of SkyMux's own adds to it. */
    fun update(now: Long, receivedBytes: Long, isOwn: Boolean) {
        // Nobody knows when the bytes arrived that were there at the first look.
        if (counted == UNKNOWN || !isOwn) counted = receivedBytes
        if (receivedBytes < counted) counted = 0
        if (receivedBytes - counted < LEAST_ANSWER) return
        counted = receivedBytes
        arrivedAt = now
    }

    /** How long ago something arrived, or null if nothing has. */
    fun ageMs(now: Long): Long? = if (arrivedAt == NEVER) null else now - arrivedAt

    fun isFresh(now: Long): Boolean = ageMs(now).let { it != null && it < FRESH_MS }

    companion object {
        private const val UNKNOWN = -1L
        private const val NEVER = -1L

        /** A site's certificate alone is larger. A refusal or a redirect to a sign-in page is smaller. */
        private const val LEAST_ANSWER = 1_500L

        /** As long as the answer of a check counts. */
        const val FRESH_MS = 30_000L
    }
}
