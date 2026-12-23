package dev.skymux

import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.content.IntentFilter
import android.content.pm.ServiceInfo
import android.net.ConnectivityManager
import android.net.Network
import android.net.NetworkCapabilities
import android.net.ProxyInfo
import android.net.VpnService
import android.os.Build
import android.os.ParcelFileDescriptor
import android.util.Log
import org.json.JSONObject
import java.io.File
import java.util.concurrent.Executors
import java.util.concurrent.atomic.AtomicBoolean

/**
 * Zero-root Android VpnService that runs the embedded Rust SkyMux engine in-process
 * and routes all other Android apps through its local HTTP CONNECT proxy (127.0.0.1:8080)
 * using Android 10+ VpnService.Builder.setHttpProxy() — preserving 100% end-to-end website TLS
 * without needing a user-space TCP/IP stack (tun2socks).
 */
class SkyMuxVpnService : VpnService() {
    enum class State {
        DISCONNECTED,
        CONNECTING,
        CONNECTED,
        ERROR,
    }

    private val worker = Executors.newSingleThreadExecutor()
    private val stopping = AtomicBoolean(false)

    @Volatile
    private var tunInterface: ParcelFileDescriptor? = null

    /**
     * This app is excluded from its own VPN, so its default network is the real cabin Wi-Fi or
     * cellular link. Callbacks arrive one at a time on a system thread.
     */
    private val networkCallback = object : ConnectivityManager.NetworkCallback() {
        private var current: Network? = null
        private var wasValidated = false

        override fun onAvailable(network: Network) {
            // The first network is the one the engine started on, so only later ones are a move.
            if (current != null && current != network) {
                notifyEngine(SkyMuxBridge.NETWORK_CHANGED)
            }
            if (current != network) wasValidated = false
            current = network
        }

        override fun onLost(network: Network) {
            if (current == network) notifyEngine(SkyMuxBridge.NETWORK_LOST)
        }

        override fun onCapabilitiesChanged(network: Network, caps: NetworkCapabilities) {
            val validated = caps.hasCapability(NetworkCapabilities.NET_CAPABILITY_VALIDATED)
            // Turns true when the cabin login page has been completed.
            if (validated && !wasValidated) notifyEngine(SkyMuxBridge.DEVICE_WOKE)
            wasValidated = validated
        }
    }

    private val screenOnReceiver = object : BroadcastReceiver() {
        override fun onReceive(context: Context, intent: Intent) {
            notifyEngine(SkyMuxBridge.DEVICE_WOKE)
        }
    }

    override fun onCreate() {
        super.onCreate()
        try {
            getSystemService(ConnectivityManager::class.java)?.registerDefaultNetworkCallback(networkCallback)
        } catch (t: Throwable) {
            Log.w(TAG, "Network callback unavailable; recovery falls back to heartbeats", t)
        }
        registerReceiver(screenOnReceiver, IntentFilter(Intent.ACTION_SCREEN_ON))
    }

    private fun notifyEngine(event: Int) {
        if (currentState != State.CONNECTED) return
        try {
            SkyMuxBridge.networkEvent(event)
        } catch (t: Throwable) {
            Log.w(TAG, "Failed to pass network event $event to the engine", t)
        }
    }

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        if (intent?.action == ACTION_STOP) {
            stopSkyMux(clearError = true)
            return START_NOT_STICKY
        }

        stopping.set(false)
        currentState = State.CONNECTING
        lastServiceError = null
        takenOver = false

        try {
            startForegroundNotification()
        } catch (t: Throwable) {
            Log.e(TAG, "Failed to start foreground notification", t)
            failAndStop("Notification startup failed: ${t.message ?: t.javaClass.simpleName}")
            return START_NOT_STICKY
        }

        FlightMonitor.attach(this)
        worker.execute {
            startTunnelOnWorker()
        }

        return START_STICKY
    }

    private fun startTunnelOnWorker() {
        if (stopping.get()) return

        val store = CredentialStore(this)
        val isDirectMode = store.getMode() == CredentialStore.MODE_DIRECT || !store.hasRelay()
        AppLogBuffer.log("VPN", "startTunnelOnWorker mode=${if (isDirectMode) "direct" else "relay"} hasRelay=${store.hasRelay()}")

        val cfg = if (isDirectMode) {
            JSONObject().apply {
                put("mode", "direct")
                put("socks_listen", "127.0.0.1:1080")
                put("http_listen", "127.0.0.1:8080")
            }
        } else {
            val config = try {
                val loaded = store.loadConfig()
                    ?: throw IllegalStateException("No relay saved yet. Pair a relay or switch to Direct Mode.")
                CredentialStore.validateForVpnStart(loaded)
                loaded
            } catch (t: Throwable) {
                Log.e(TAG, "Invalid SkyMux configuration; refusing to start VPN", t)
                failAndStop(t.message ?: "Invalid SkyMux configuration")
                return
            }

            JSONObject().apply {
                put("mode", "relay")
                put("relay", config.relay)
                put("server_name", config.serverName)
                if (config.isWss) {
                    put("auth_token", config.authToken)
                    if (!config.relaySpkiPinSha256.isNullOrBlank()) {
                        put("relay_spki_pin_sha256", config.relaySpkiPinSha256)
                    }
                } else {
                    put("ca_cert_path", File(config.pkiDir, CredentialStore.FILE_CA_CERT).absolutePath)
                    put("cert_path", File(config.pkiDir, CredentialStore.FILE_CLIENT_CERT).absolutePath)
                    put("key_path", File(config.pkiDir, CredentialStore.FILE_CLIENT_KEY).absolutePath)
                }
                put("carriers", 8)
                put("socks_listen", "127.0.0.1:1080")
                put("http_listen", "127.0.0.1:8080")
                if (config.edgeEnabled) {
                    put("accel_listen", "127.0.0.1:8081")
                }
            }
        }

        cfg.put("saved_pages_dir", SkyMuxBridge.savedPagesDir(this))

        try {
            tunInterface?.close()
        } catch (_: Throwable) {
        }
        tunInterface = null

        val rc = try {
            SkyMuxBridge.start(cfg.toString())
        } catch (t: Throwable) {
            Log.e(TAG, "Native SkyMux engine failed to load or start", t)
            AppLogBuffer.log("VPN", "SkyMuxBridge.start threw: ${t.javaClass.simpleName}: ${t.message}")
            failAndStop("Native engine error: ${t.message ?: t.javaClass.simpleName}")
            return
        }
        if (rc != 0) {
            val nativeErr = try {
                SkyMuxBridge.lastError()
            } catch (_: Throwable) {
                null
            }
            Log.e(TAG, "SkyMux native engine failed to start (rc=$rc): $nativeErr")
            AppLogBuffer.log("VPN", "SkyMuxBridge.start rc=$rc err=$nativeErr")
            failAndStop(nativeErr?.takeIf { it.isNotBlank() } ?: "Engine failed to start (code $rc)")
            return
        }
        AppLogBuffer.log("VPN", "SkyMuxBridge.start succeeded (rc=0)")

        if (stopping.get()) {
            stopSkyMux(clearError = true)
            return
        }

        val established = try {
            val builder = Builder()
                .setSession("SkyMux")
                .setMtu(1280)
                .addAddress("10.88.0.2", 32)
            try {
                // Exclude our own app so SkyMux's 8 carriers go straight over cabin Wi-Fi
                builder.addDisallowedApplication(packageName)
            } catch (t: Throwable) {
                Log.w(TAG, "addDisallowedApplication failed; continuing", t)
            }

            val bypass = listOf("localhost", "127.0.0.1") + FlightDetector.PORTAL_BYPASS_HOSTS
            builder.setHttpProxy(ProxyInfo.buildDirectProxy("127.0.0.1", 8080, bypass))

            builder.establish()
        } catch (t: Throwable) {
            Log.e(TAG, "VpnService.Builder.establish() threw", t)
            failAndStop("VPN interface error: ${t.message ?: t.javaClass.simpleName}")
            return
        }

        if (established == null) {
            Log.e(TAG, "VpnService.Builder.establish() returned null; stopping native engine")
            failAndStop("Android declined to establish VPN interface (check VPN permission or active VPN).")
            return
        }

        tunInterface = established
        currentState = State.CONNECTED
        lastServiceError = null
    }

    private fun failAndStop(reason: String) {
        AppLogBuffer.log("VPN", "ERROR: $reason")
        lastServiceError = reason
        currentState = State.ERROR
        stopSkyMux(clearError = false)
    }

    private fun stopSkyMux(clearError: Boolean) {
        stopping.set(true)
        try {
            SkyMuxBridge.stop()
        } catch (t: Throwable) {
            Log.w(TAG, "Failed to stop native SkyMux engine cleanly", t)
        }
        try {
            tunInterface?.close()
        } catch (_: Throwable) {
        }
        tunInterface = null
        if (clearError) {
            currentState = State.DISCONNECTED
            lastServiceError = null
        }
        try {
            stopForeground(STOP_FOREGROUND_REMOVE)
        } catch (_: Throwable) {
        }
        stopSelf()
    }

    /** Android calls this when another VPN starts, or when SkyMux is switched off in Android's settings. */
    override fun onRevoke() {
        AppLogBuffer.log("VPN", "Android ended the VPN")
        takenOver = true
        FlightNotifications.showTakenOver(this)
        stopSkyMux(clearError = true)
        super.onRevoke()
    }

    override fun onDestroy() {
        FlightMonitor.detach(this)
        stopSkyMux(clearError = currentState != State.ERROR)
        try {
            getSystemService(ConnectivityManager::class.java)?.unregisterNetworkCallback(networkCallback)
        } catch (_: IllegalArgumentException) {
            // Registration failed in onCreate.
        }
        unregisterReceiver(screenOnReceiver)
        worker.shutdownNow()
        super.onDestroy()
    }

    private fun startForegroundNotification() {
        val notif = FlightNotifications.ongoing(this)
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.UPSIDE_DOWN_CAKE) {
            startForeground(FlightNotifications.ID_ONGOING, notif, ServiceInfo.FOREGROUND_SERVICE_TYPE_SYSTEM_EXEMPTED)
        } else {
            startForeground(FlightNotifications.ID_ONGOING, notif)
        }
    }

    companion object {
        private const val TAG = "SkyMuxVpnService"
        const val ACTION_START = "dev.skymux.START"
        const val ACTION_STOP = "dev.skymux.STOP"

        @Volatile
        var currentState: State = State.DISCONNECTED

        @Volatile
        var lastServiceError: String? = null

        /** True from when Android ends the VPN until SkyMux is turned on again. */
        @Volatile
        var takenOver = false
    }
}
