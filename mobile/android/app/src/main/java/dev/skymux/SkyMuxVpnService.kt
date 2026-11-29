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
import org.json.JSONObject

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

        val relay = intent?.getStringExtra(EXTRA_RELAY) ?: return START_NOT_STICKY
        val serverName = intent.getStringExtra(EXTRA_SERVER_NAME) ?: "localhost"
        val pkiDir = intent.getStringExtra(EXTRA_PKI_DIR) ?: filesDir.absolutePath + "/pki"
        val authToken = intent.getStringExtra(EXTRA_AUTH_TOKEN)

        startForegroundNotification()

        val isWs = relay.startsWith("ws://") || relay.startsWith("wss://")
        val cfg = JSONObject().apply {
            put("relay", relay)
            put("server_name", serverName)
            if (isWs && !authToken.isNullOrBlank()) {
                put("auth_token", authToken)
            } else {
                put("ca_cert_path", "$pkiDir/ca.crt")
                put("cert_path", "$pkiDir/client.crt")
                put("key_path", "$pkiDir/client.key")
            }
            put("carriers", 8)
            put("socks_listen", "127.0.0.1:1080")
            put("http_listen", "127.0.0.1:8080")
            put("accel_listen", "127.0.0.1:8081")
            put("control_listen", "127.0.0.1:19840")
        }

        val rc = SkyMuxBridge.start(cfg.toString())
        if (rc != 0) {
            stopSelf()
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

        tunInterface = builder.establish()
        return START_STICKY
    }

    private fun stopSkyMux() {
        SkyMuxBridge.stop()
        tunInterface?.close()
        tunInterface = null
        stopForeground(STOP_FOREGROUND_REMOVE)
        stopSelf()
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
        const val ACTION_START = "dev.skymux.START"
        const val ACTION_STOP = "dev.skymux.STOP"
        const val EXTRA_RELAY = "relay"
        const val EXTRA_SERVER_NAME = "server_name"
        const val EXTRA_PKI_DIR = "pki_dir"
        const val EXTRA_AUTH_TOKEN = "auth_token"
    }
}
