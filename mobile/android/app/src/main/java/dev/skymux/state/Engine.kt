package dev.skymux.state

import android.os.Handler
import android.os.Looper
import android.util.Log
import dev.skymux.engine.EngineStatus
import dev.skymux.engine.SkyMuxBridge
import dev.skymux.engine.VpnState
import java.util.concurrent.atomic.AtomicBoolean

/** Reads the engine's status without blocking the main thread, which it can do while starting. */
internal object Engine {
    private val main = Handler(Looper.getMainLooper())
    private val reading = AtomicBoolean(false)
    private var last: EngineStatus? = null

    /** Calls [onResult] on the main thread, with null while SkyMux is off or has no status yet. */
    fun read(onResult: (EngineStatus?) -> Unit) {
        // The native library is large, so it isn't loaded just to learn that nothing is running.
        if (!VpnState.isOn) {
            last = null
            return onResult(null)
        }
        // A slow read must not pile up threads behind it. The next poll will catch up.
        if (!reading.compareAndSet(false, true)) return onResult(last)
        Background.execute {
            val status = try {
                EngineStatus.parse(SkyMuxBridge.statusJson())
            } catch (e: LinkageError) {
                Log.e("SkyMux", "Native engine is missing", e)
                null
            }
            reading.set(false)
            main.post {
                last = status
                onResult(status)
            }
        }
    }
}
