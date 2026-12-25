package dev.skymux.state

import android.content.Context
import dev.skymux.engine.SkyMuxBridge
import java.io.File
import org.json.JSONObject

/** What the engine needs to know to use the saved server. */
internal object EngineConfig {
    fun relay(context: Context, config: PairingConfig): JSONObject = JSONObject().apply {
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
        put("direct_sites", DirectSites(context).toJson())
        put("always_relay", AppPrefs(context).alwaysBoost)
        put("saved_pages_dir", SkyMuxBridge.savedPagesDir(context))
        put("lesson_file", SkyMuxBridge.lessonFile(context))
        put("share_learning", AppPrefs(context).shareLearning == true)
    }
}
