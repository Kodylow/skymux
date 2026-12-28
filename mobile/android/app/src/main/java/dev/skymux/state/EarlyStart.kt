package dev.skymux.state

import android.content.Context
import android.net.ConnectivityManager
import android.os.Handler
import android.os.Looper
import android.util.Log
import dev.skymux.engine.SkyMuxBridge
import dev.skymux.engine.VpnState
import java.util.concurrent.Executors

/**
 * Connects to the Boost server while the screen with the switch is open, so that turning it on has nothing
 * to wait for. No app uses these connections before that, and they end when the person leaves.
 */
internal object EarlyStart {
    /** Someone who looks this long without a tap may not want it on, and pays for the connections. */
    const val LIMIT_MS = 120_000L

    private val main = Handler(Looper.getMainLooper())
    private val engine = Executors.newSingleThreadExecutor { task -> Thread(task, "skymux-early").apply { isDaemon = true } }
    private val giveUp = Runnable { stop() }

    @Volatile
    private var isWaiting = false

    /** Call while the main screen is open. Returns false if this isn't the moment, such as before a sign-in. */
    fun prepare(context: Context): Boolean {
        if (isWaiting) return true
        if (VpnState.isOn || !isLikely(context)) return false
        isWaiting = true
        main.postDelayed(giveUp, LIMIT_MS)
        val app = context.applicationContext
        engine.execute {
            // Exactly what the VPN service starts with, or the engine begins again.
            val config = try {
                CredentialStore(app).loadConfig()?.also(CredentialStore::validateForVpnStart)
            } catch (e: Exception) {
                Log.w("SkyMux", "The saved server can't be used yet", e)
                null
            }
            if (config != null && isWaiting && !VpnState.isOn) call { prepare(EngineConfig.relay(app, config).toString()) }
        }
        return true
    }

    fun stop() {
        if (!isWaiting) return
        isWaiting = false
        main.removeCallbacks(giveUp)
        // Does nothing once SkyMux is on.
        engine.execute { if (!VpnState.isOn) call { stopPreparing() } }
    }

    fun networkChanged(event: Int) {
        if (isWaiting && !VpnState.isOn) engine.execute { call { networkEvent(event) } }
    }

    private fun isLikely(context: Context): Boolean {
        val store = CredentialStore(context)
        val internet = Internet.now(context.getSystemService(ConnectivityManager::class.java))
        return store.getMode() == CredentialStore.MODE_RELAY && store.hasRelay() && internet == Internet.WORKING &&
            !AppPrefs(context).passEnded() && AppPrefs(context).vpnNoticeAccepted
    }

    private fun call(work: SkyMuxBridge.() -> Unit) = try {
        SkyMuxBridge.work()
    } catch (e: LinkageError) {
        Log.e("SkyMux", "Native engine is missing", e)
        Unit
    }
}
