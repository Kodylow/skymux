package dev.skymux

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.content.Intent
import android.content.pm.ServiceInfo
import android.net.ProxyInfo
import android.net.VpnService
import android.os.Build
import android.os.ParcelFileDescriptor
import android.util.Log
import org.json.JSONObject
import java.io.File

/**
 * Zero-root Android VpnService that runs the embedded Rust SkyMux engine in-process
 * and routes all other Android apps through its local HTTP CONNECT proxy (127.0.0.1:8080)
 * using Android 10+ VpnService.Builder.setHttpProxy() — preserving 100% end-to-end website TLS
 * without needing a user-space TCP/IP stack (tun2socks).
 */
class SkyMuxVpnService : VpnService() {
    private var tunInterface: ParcelFileDescriptor? = null

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        if (intent?.action == ACTION_STOP) {
            stopSkyMux()
            return START_NOT_STICKY
        }

        startForegroundNotification()

        val config = try {
            val loaded = CredentialStore(this).loadConfig()
                ?: throw IllegalStateException("No SkyMux pairing configuration saved")
            CredentialStore.validateForVpnStart(loaded)
            loaded
        } catch (e: Exception) {
            Log.e(TAG, "Invalid SkyMux configuration; refusing to start VPN", e)
            stopSkyMux()
            return START_NOT_STICKY
        }

        val cfg = JSONObject().apply {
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

        tunInterface?.close()
        tunInterface = null

        val rc = SkyMuxBridge.start(cfg.toString())
        if (rc != 0) {
            Log.e(TAG, "SkyMux native engine failed to start (rc=$rc)")
            stopSkyMux()
            return START_NOT_STICKY
        }

        val builder = Builder()
            .setSession("SkyMux Flight Accelerator")
            .setMtu(1280)
            .addAddress("10.88.0.2", 32)
            // Exclude our own app so SkyMux's 8 mTLS 1.3 carriers go straight over cabin Wi-Fi
            .addDisallowedApplication(packageName)

        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
            val bypass = listOf(
                "localhost",
                "127.0.0.1",
                "*.gogoinflight.com",
                "*.viasat.com",
                "*.panasonic.aero",
                "connectivitycheck.gstatic.com"
            )
            builder.setHttpProxy(ProxyInfo.buildDirectProxy("127.0.0.1", 8080, bypass))
        }

        val established = builder.establish()
        if (established == null) {
            Log.e(TAG, "VpnService.Builder.establish() returned null; stopping native engine")
            stopSkyMux()
            return START_NOT_STICKY
        }
        tunInterface = established
        return START_STICKY
    }

    private fun stopSkyMux() {
        try {
            SkyMuxBridge.stop()
        } catch (t: Throwable) {
            Log.w(TAG, "Failed to stop native SkyMux engine cleanly", t)
        }
        tunInterface?.close()
        tunInterface = null
        stopForeground(STOP_FOREGROUND_REMOVE)
        stopSelf()
    }

    override fun onRevoke() {
        stopSkyMux()
        super.onRevoke()
    }

    override fun onDestroy() {
        stopSkyMux()
        super.onDestroy()
    }

    private fun startForegroundNotification() {
        val channelId = "skymux_vpn"
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
            val ch = NotificationChannel(channelId, "SkyMux Accelerator", NotificationManager.IMPORTANCE_LOW)
            getSystemService(NotificationManager::class.java).createNotificationChannel(ch)
        }
        val notif = Notification.Builder(this, channelId)
            .setContentTitle("SkyMux Active")
            .setContentText("mTLS 1.3 dual-carrier racing enabled")
            .setSmallIcon(android.R.drawable.ic_menu_compass)
            .build()
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.UPSIDE_DOWN_CAKE) {
            startForeground(1, notif, ServiceInfo.FOREGROUND_SERVICE_TYPE_SPECIAL_USE)
        } else {
            startForeground(1, notif)
        }
    }

    companion object {
        private const val TAG = "SkyMuxVpnService"
        const val ACTION_START = "dev.skymux.START"
        const val ACTION_STOP = "dev.skymux.STOP"
    }
}
