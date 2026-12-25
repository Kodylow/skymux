package dev.skymux.background

import android.app.Notification
import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.content.IntentFilter
import android.content.pm.ServiceInfo
import android.net.ConnectivityManager
import android.net.LinkProperties
import android.net.Network
import android.net.NetworkCapabilities
import android.net.NetworkRequest
import android.net.ProxyInfo
import android.net.VpnService
import android.os.Build
import android.os.ParcelFileDescriptor
import android.util.Log
import dev.skymux.engine.SkyMuxBridge
import dev.skymux.engine.VpnRoutes
import dev.skymux.engine.VpnState
import dev.skymux.flight.FlightDetector
import dev.skymux.state.AppLogBuffer
import dev.skymux.state.AppPrefs
import dev.skymux.state.CredentialStore
import dev.skymux.state.EngineConfig
import dev.skymux.state.RealNetwork
import java.util.concurrent.Executors
import java.util.concurrent.atomic.AtomicBoolean
import org.json.JSONArray
import org.json.JSONObject

/**
 * Runs the SkyMux engine in this process and sends every other app's traffic through it, without
 * root. Apps reach the engine in two ways, and neither can see inside a site's encryption:
 *
 * - Apps that obey Android's proxy setting use the engine's HTTP proxy on 127.0.0.1:8080, which
 *   saves turning their traffic into packets and back.
 * - The packets of all other apps arrive on the VPN interface, which the engine reads.
 */
class SkyMuxVpnService : VpnService() {
    private val worker = Executors.newSingleThreadExecutor()
    private val stopping = AtomicBoolean(false)
    private lateinit var mobileData: MobileData
    private lateinit var trip: TripRecorder

    /**
     * Keeps the interface in use open until the next one exists. Otherwise the next one can get the
     * same name before Android has noticed that the first is gone. Android then sees no change,
     * sets up no routes, and every app that ignores the proxy is offline until SkyMux restarts.
     */
    private var openInterface: ParcelFileDescriptor? = null

    @Synchronized
    private fun keepOpen(next: ParcelFileDescriptor?) {
        val last = openInterface
        openInterface = next
        last?.close()
    }

    /**
     * Follows the best network beneath the VPN, the real cabin Wi-Fi or cellular link. The app's
     * default network is no help: although the app is excluded from its own VPN, Android names the
     * VPN there while it is up. Callbacks arrive one at a time on a system thread.
     */
    private val networkCallback = object : ConnectivityManager.NetworkCallback() {
        @Volatile
        var current: Network? = null
            private set
        private var wasValidated = false
        private var link: LinkProperties? = null

        /** Also called once the engine runs, because it ignores this before and forgets it after. */
        @Synchronized
        fun chooseNames(link: LinkProperties? = this.link) {
            this.link = link
            try {
                SkyMuxBridge.useFastNames(RealNetwork.wantsFastNames(this@SkyMuxVpnService, link))
            } catch (t: Throwable) {
                Log.w(TAG, "Failed to choose who looks names up", t)
            }
        }

        override fun onLinkPropertiesChanged(network: Network, link: LinkProperties) {
            chooseNames(link)
            nameServers()
        }

        /**
         * Tells the engine who looks names up here, or nobody between two networks: the servers of the last
         * one often answer only there. Also called once the engine has the VPN, because it ignores this before.
         */
        @Synchronized
        fun nameServers() {
            if (current == null) return
            try {
                SkyMuxBridge.useDnsServers(dnsServers(link).toString())
            } catch (t: Throwable) {
                Log.w(TAG, "Failed to name the network's DNS servers", t)
            }
        }

        override fun onAvailable(network: Network) {
            Log.i(TAG, "The phone uses network $network")
            // The first network is the one the engine started on, so only later ones are a move.
            if (current != null && current != network) {
                notifyEngine(SkyMuxBridge.NETWORK_CHANGED)
            }
            if (current != network) {
                wasValidated = false
                current = network
                // Android describes the new one right after this.
                chooseNames(null)
                nameServers()
            }
        }

        override fun onLost(network: Network) {
            if (current != network) return
            chooseNames(null)
            nameServers()
            trip.networkLost()
            KeptWhileOn.networkChanged(this@SkyMuxVpnService, null)
            notifyEngine(SkyMuxBridge.NETWORK_LOST)
        }

        override fun onCapabilitiesChanged(network: Network, caps: NetworkCapabilities) {
            val validated = caps.hasCapability(NetworkCapabilities.NET_CAPABILITY_VALIDATED)
            // Turns true when the cabin login page has been completed.
            if (validated && !wasValidated) {
                trip.networkBack(isWifi = caps.hasTransport(NetworkCapabilities.TRANSPORT_WIFI))
                notifyEngine(SkyMuxBridge.DEVICE_WOKE)
            }
            wasValidated = validated
            KeptWhileOn.networkChanged(this@SkyMuxVpnService, caps)
        }
    }

    private val screenOnReceiver = object : BroadcastReceiver() {
        override fun onReceive(context: Context, intent: Intent) {
            notifyEngine(SkyMuxBridge.DEVICE_WOKE)
        }
    }

    override fun onCreate() {
        super.onCreate()
        trip = TripRecorder(this).apply { attach() }
        try {
            // Unless told otherwise, a request leaves out VPNs. Whatever network the phone uses
            // anyway answers this one, so it keeps no other network awake.
            val beneathVpn = NetworkRequest.Builder()
                .addCapability(NetworkCapabilities.NET_CAPABILITY_INTERNET)
                .build()
            getSystemService(ConnectivityManager::class.java)?.requestNetwork(beneathVpn, networkCallback)
        } catch (t: Throwable) {
            Log.w(TAG, "Network callback unavailable; recovery falls back to heartbeats", t)
        }
        registerReceiver(screenOnReceiver, IntentFilter(Intent.ACTION_SCREEN_ON))
        mobileData = MobileData(this).apply { attach() }
    }

    private fun notifyEngine(event: Int) {
        if (VpnState.current != VpnState.State.CONNECTED) return
        try {
            SkyMuxBridge.networkEvent(event)
        } catch (t: Throwable) {
            Log.w(TAG, "Failed to pass network event $event to the engine", t)
        }
    }

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        if (intent?.action == Components.ACTION_STOP) {
            stopSkyMux(clearError = true)
            return START_NOT_STICKY
        }

        stopping.set(false)
        VpnState.current = VpnState.State.CONNECTING
        VpnState.lastError = null
        VpnState.takenOver = false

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
                put("saved_pages_dir", SkyMuxBridge.savedPagesDir(this@SkyMuxVpnService))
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

            EngineConfig.relay(this, config)
        }

        // Starting again replaces an engine that is already running, and its numbers with it.
        trip.engineStopping()
        mobileData.engineStopping()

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
        // The person may have answered while the engine started with the old answer.
        SkyMuxBridge.shareLearning(AppPrefs(this).shareLearning == true)
        networkCallback.chooseNames()
        KeptWhileOn.chooseNextPages(this)

        if (stopping.get()) {
            stopSkyMux(clearError = true)
            return
        }

        val established = try {
            val builder = Builder()
                .setSession("SkyMux")
                .setMtu(VPN_MTU)
                .addAddress("10.88.0.2", 32)
                .addDnsServer(VPN_DNS_SERVER)
                // The engine's own connections must stay outside the VPN, or they would come
                // straight back to it. If this fails, the VPN must not start.
                .addDisallowedApplication(packageName)
            // No IPv6 address or route: Android then blocks IPv6, and apps use IPv4.
            VpnRoutes.INTERNET.forEach { builder.addRoute(it.address, it.prefixLength) }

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

        val attached = try {
            keepOpen(established.dup())
            // The engine closes its own handle when it stops or restarts.
            SkyMuxBridge.attachTun(established.detachFd(), tunOptions())
        } catch (t: Throwable) {
            Log.e(TAG, "Could not hand the VPN interface to the engine", t)
            // Does nothing if the engine has it already.
            established.close()
            failAndStop("Native engine error: ${t.message ?: t.javaClass.simpleName}")
            return
        }
        if (attached != 0) {
            val nativeErr = SkyMuxBridge.lastError()
            AppLogBuffer.log("VPN", "SkyMuxBridge.attachTun rc=$attached err=$nativeErr")
            failAndStop(nativeErr?.takeIf { it.isNotBlank() } ?: "Engine failed to start (code $attached)")
            return
        }
        // The network may have changed since tunOptions().
        networkCallback.nameServers()

        AppPrefs(this).onSince = System.currentTimeMillis()
        FlightAlarm.reviveWhenGone(this)
        // Checked after the two lines above, so that a stop at the same moment also undoes them.
        if (stopping.get()) {
            stopSkyMux(clearError = true)
            return
        }

        trip.engineStarted()
        VpnState.current = VpnState.State.CONNECTED
        VpnState.lastError = null
        // Without a relay, nothing could put the two networks together.
        if (!isDirectMode) mobileData.engineStarted()
    }

    private fun tunOptions(): String {
        val connectivity = getSystemService(ConnectivityManager::class.java)
        // While the VPN is up, the active network is the VPN, and its server is this engine.
        val link = connectivity?.run { getLinkProperties(networkCallback.current) ?: getLinkProperties(activeNetwork) }
        return JSONObject().apply {
            put("mtu", VPN_MTU)
            put("dns_servers", dnsServers(link))
        }.toString()
    }

    /** Without link-local ones, which need an interface name that the engine doesn't take. */
    private fun dnsServers(link: LinkProperties?) =
        JSONArray(link?.dnsServers.orEmpty().filterNot { it.isLinkLocalAddress }.map { it.hostAddress })

    private fun failAndStop(reason: String) {
        AppLogBuffer.log("VPN", "ERROR: $reason")
        VpnState.lastError = reason
        VpnState.current = VpnState.State.ERROR
        stopSkyMux(clearError = false)
    }

    private fun stopSkyMux(clearError: Boolean) {
        stopping.set(true)
        AppPrefs(this).onSince = 0
        FlightAlarm.stopReviving(this)
        trip.stop()
        mobileData.engineStopping()
        try {
            SkyMuxBridge.stop()
        } catch (t: Throwable) {
            Log.w(TAG, "Failed to stop native SkyMux engine cleanly", t)
        }
        // The VPN lasts as long as any handle to its interface.
        keepOpen(null)
        if (clearError) {
            VpnState.current = VpnState.State.DISCONNECTED
            VpnState.lastError = null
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
        VpnState.takenOver = true
        FlightNotifications.showTakenOver(this)
        stopSkyMux(clearError = true)
        super.onRevoke()
    }

    override fun onDestroy() {
        FlightMonitor.detach(this)
        stopSkyMux(clearError = VpnState.current != VpnState.State.ERROR)
        try {
            getSystemService(ConnectivityManager::class.java)?.unregisterNetworkCallback(networkCallback)
        } catch (_: IllegalArgumentException) {
            // Registration failed in onCreate.
        }
        unregisterReceiver(screenOnReceiver)
        mobileData.detach()
        trip.detach()
        KeptWhileOn.ended(this)
        PackJobs.finishLater(this)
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
        private const val VPN_MTU = 1500

        /** Where the engine answers DNS queries. It must match `DNS_SERVER` in skymux-tun. */
        private const val VPN_DNS_SERVER = "198.18.0.1"
    }
}
