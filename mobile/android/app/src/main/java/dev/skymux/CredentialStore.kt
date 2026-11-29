package dev.skymux

import android.content.Context
import android.content.SharedPreferences
import android.security.keystore.KeyGenParameterSpec
import android.security.keystore.KeyProperties
import android.system.Os
import android.system.OsConstants
import java.io.File
import java.io.FileDescriptor
import java.io.FileOutputStream
import java.net.URI
import java.security.KeyStore
import java.util.Base64
import java.util.Locale
import javax.crypto.Cipher
import javax.crypto.KeyGenerator
import javax.crypto.SecretKey
import javax.crypto.spec.GCMParameterSpec

internal interface PosixFileOps {
    fun chmod(path: String, mode: Int)
    fun openWriteOnlyTruncate(path: String, mode: Int): FileOutputStream
    fun rename(oldPath: String, newPath: String)
}

internal object AndroidPosixFileOps : PosixFileOps {
    override fun chmod(path: String, mode: Int) {
        Os.chmod(path, mode)
    }

    override fun openWriteOnlyTruncate(path: String, mode: Int): FileOutputStream {
        val flags = OsConstants.O_WRONLY or OsConstants.O_CREAT or OsConstants.O_TRUNC
        var fd: FileDescriptor? = Os.open(path, flags, mode)
        try {
            Os.chmod(path, mode)
            val openedFd = fd!!
            fd = null
            return FileOutputStream(openedFd)
        } catch (e: Exception) {
            if (fd != null) {
                try {
                    Os.close(fd)
                } catch (_: Exception) {
                }
            }
            throw e
        }
    }

    override fun rename(oldPath: String, newPath: String) {
        Os.rename(oldPath, newPath)
    }
}

data class PairingConfig(
    val relay: String,
    val serverName: String,
    val authToken: String?,
    val pkiDir: File,
    val edgeEnabled: Boolean,
    val relaySpkiPinSha256: String? = null,
) {
    val isWss: Boolean
        get() = relay.lowercase(Locale.US).startsWith("wss://")
}

/**
 * Keystore-backed credential and pairing configuration store.
 *
 * - Relay bearer tokens are encrypted with an Android Keystore AES-256-GCM key before
 *   persistence and never passed via Intent extras.
 * - mTLS private key material is written with owner-only (0600) POSIX permissions inside
 *   an owner-only (0700) directory.
 * - Plaintext `ws://` relay URLs and malformed pairing bundles are rejected before storage
 *   and again before native engine startup.
 */
class CredentialStore internal constructor(
    private val prefs: SharedPreferences,
    val pkiDir: File,
    private val secretKeyProvider: () -> SecretKey,
    private val posixFileOps: PosixFileOps,
) {
    constructor(context: Context) : this(
        prefs = context.applicationContext.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE),
        pkiDir = File(context.applicationContext.filesDir, PKI_DIR_NAME),
        secretKeyProvider = ::getOrCreateAndroidKeystoreSecretKey,
        posixFileOps = AndroidPosixFileOps,
    )

    fun hasRelay(): Boolean = !prefs.getString(KEY_RELAY, null).isNullOrBlank()

    fun getMode(): String {
        val saved = prefs.getString(KEY_MODE, null)
        return when {
            saved == MODE_RELAY && hasRelay() -> MODE_RELAY
            saved == MODE_DIRECT -> MODE_DIRECT
            hasRelay() -> MODE_RELAY
            else -> MODE_DIRECT
        }
    }

    fun setMode(mode: String) {
        val normalized = if (mode == MODE_RELAY) MODE_RELAY else MODE_DIRECT
        prefs.edit().putString(KEY_MODE, normalized).apply()
    }

    fun isEdgeEnabled(): Boolean = prefs.getBoolean(KEY_EDGE_ENABLED, false)

    fun setEdgeEnabled(enabled: Boolean) {
        prefs.edit().putBoolean(KEY_EDGE_ENABLED, enabled).apply()
    }

    /**
     * Generates or reuses a local 128-bit Mullvad-style anonymous code (`SKYMUX-XXXX-...`) so the
     * Android app can open `/pricing#code=...` and auto-activate in `onResume()` without copy-paste.
     */
    fun getOrCreatePendingAnonCode(): String {
        val existing = getPendingAnonCode()
        if (existing != null) return existing
        val bytes = ByteArray(16)
        java.security.SecureRandom().nextBytes(bytes)
        val hex = bytes.joinToString("") { "%02X".format(it) }
        val grouped = hex.chunked(4).joinToString("-")
        val code = "SKYMUX-$grouped"
        prefs.edit().putString(KEY_PENDING_ANON_CODE, code).apply()
        return code
    }

    fun getPendingAnonCode(): String? =
        prefs.getString(KEY_PENDING_ANON_CODE, null)?.trim()?.takeIf { it.startsWith("SKYMUX-") }

    fun clearPendingAnonCode() {
        prefs.edit().remove(KEY_PENDING_ANON_CODE).apply()
    }

    fun saveWsPairing(
        relayRaw: String,
        serverNameRaw: String,
        authTokenRaw: String,
        relaySpkiPinSha256Raw: String? = null,
    ): PairingConfig {
        val relay = validateRelay(relayRaw)
        require(relay.lowercase(Locale.US).startsWith("wss://")) {
            "WebSocket pairing requires a wss:// relay URL"
        }
        val serverName = validateServerName(serverNameRaw)
        val authToken = validateAuthToken(authTokenRaw)
        val spkiPin = validateSpkiPin(relaySpkiPinSha256Raw)
        val encryptedToken = encryptToken(authToken)

        val editor = prefs.edit()
            .putString(KEY_RELAY, relay)
            .putString(KEY_SERVER_NAME, serverName)
            .putString(KEY_AUTH_TOKEN_ENC, encryptedToken)
            .putString(KEY_MODE, MODE_RELAY)
            .remove(KEY_LEGACY_AUTH_TOKEN)
        if (spkiPin != null) {
            editor.putString(KEY_SPKI_PIN, spkiPin)
        } else {
            editor.remove(KEY_SPKI_PIN)
        }
        editor.apply()

        clearMtlsKeyMaterial()
        return PairingConfig(
            relay = relay,
            serverName = serverName,
            authToken = authToken,
            pkiDir = pkiDir,
            edgeEnabled = isEdgeEnabled(),
            relaySpkiPinSha256 = spkiPin,
        )
    }

    fun saveMtlsPairing(
        relayRaw: String,
        serverNameRaw: String,
        caCertPemRaw: String,
        clientCertPemRaw: String,
        clientKeyPemRaw: String,
    ): PairingConfig {
        val relay = validateRelay(relayRaw)
        require(!relay.lowercase(Locale.US).startsWith("wss://")) {
            "mTLS pairing requires a host:port relay address, not a WebSocket URL"
        }
        val serverName = validateServerName(serverNameRaw)
        val caCertPem = validatePemCert(caCertPemRaw, "ca_cert_pem")
        val clientCertPem = validatePemCert(clientCertPemRaw, "client_cert_pem")
        val clientKeyPem = validatePemPrivateKey(clientKeyPemRaw)

        ensurePrivatePkiDir(pkiDir, posixFileOps)
        writeOwnerOnlyFile(File(pkiDir, FILE_CA_CERT), caCertPem, posixFileOps)
        writeOwnerOnlyFile(File(pkiDir, FILE_CLIENT_CERT), clientCertPem, posixFileOps)
        writeOwnerOnlyFile(File(pkiDir, FILE_CLIENT_KEY), clientKeyPem, posixFileOps)

        prefs.edit()
            .putString(KEY_RELAY, relay)
            .putString(KEY_SERVER_NAME, serverName)
            .putString(KEY_MODE, MODE_RELAY)
            .remove(KEY_AUTH_TOKEN_ENC)
            .remove(KEY_LEGACY_AUTH_TOKEN)
            .remove(KEY_SPKI_PIN)
            .apply()

        return PairingConfig(
            relay = relay,
            serverName = serverName,
            authToken = null,
            pkiDir = pkiDir,
            edgeEnabled = isEdgeEnabled(),
            relaySpkiPinSha256 = null,
        )
    }

    fun loadConfig(): PairingConfig? {
        val relay = prefs.getString(KEY_RELAY, null)?.trim()
        if (relay.isNullOrEmpty()) return null
        val serverName = prefs.getString(KEY_SERVER_NAME, DEFAULT_SERVER_NAME)?.trim()
            .takeUnless { it.isNullOrEmpty() } ?: DEFAULT_SERVER_NAME
        val spkiPin = prefs.getString(KEY_SPKI_PIN, null)?.trim().takeUnless { it.isNullOrEmpty() }

        val encrypted = prefs.getString(KEY_AUTH_TOKEN_ENC, null)
        val legacyPlaintext = prefs.getString(KEY_LEGACY_AUTH_TOKEN, null)
        val authToken = when {
            !encrypted.isNullOrBlank() -> {
                if (legacyPlaintext != null) {
                    prefs.edit().remove(KEY_LEGACY_AUTH_TOKEN).apply()
                }
                decryptToken(encrypted)
            }
            !legacyPlaintext.isNullOrBlank() -> {
                // Migrate any pre-existing plaintext token into Keystore-encrypted storage immediately.
                val migrated = encryptToken(legacyPlaintext)
                prefs.edit()
                    .putString(KEY_AUTH_TOKEN_ENC, migrated)
                    .remove(KEY_LEGACY_AUTH_TOKEN)
                    .apply()
                legacyPlaintext
            }
            else -> null
        }

        return PairingConfig(
            relay = relay,
            serverName = serverName,
            authToken = authToken,
            pkiDir = pkiDir,
            edgeEnabled = isEdgeEnabled(),
            relaySpkiPinSha256 = spkiPin,
        )
    }

    private fun clearMtlsKeyMaterial() {
        File(pkiDir, FILE_CLIENT_KEY).delete()
        File(pkiDir, FILE_CLIENT_CERT).delete()
        File(pkiDir, FILE_CA_CERT).delete()
    }

    private fun encryptToken(plaintext: String): String {
        val cipher = Cipher.getInstance(AES_GCM_TRANSFORMATION)
        cipher.init(Cipher.ENCRYPT_MODE, secretKeyProvider())
        val iv = cipher.iv
        val ciphertext = cipher.doFinal(plaintext.toByteArray(Charsets.UTF_8))
        val ivB64 = Base64.getEncoder().encodeToString(iv)
        val ctB64 = Base64.getEncoder().encodeToString(ciphertext)
        return "$ivB64:$ctB64"
    }

    private fun decryptToken(encoded: String): String {
        val parts = encoded.split(":", limit = 2)
        require(parts.size == 2) { "Corrupted encrypted auth token" }
        val iv = Base64.getDecoder().decode(parts[0])
        val ciphertext = Base64.getDecoder().decode(parts[1])
        val cipher = Cipher.getInstance(AES_GCM_TRANSFORMATION)
        cipher.init(Cipher.DECRYPT_MODE, secretKeyProvider(), GCMParameterSpec(GCM_TAG_BITS, iv))
        return String(cipher.doFinal(ciphertext), Charsets.UTF_8)
    }

    companion object {
        private const val PREFS_NAME = "skymux_prefs"
        internal const val KEY_RELAY = "relay"
        internal const val KEY_SERVER_NAME = "server_name"
        internal const val KEY_AUTH_TOKEN_ENC = "auth_token_enc"
        internal const val KEY_LEGACY_AUTH_TOKEN = "auth_token"
        internal const val KEY_SPKI_PIN = "relay_spki_pin_sha256"
        internal const val KEY_EDGE_ENABLED = "edge_enabled"
        internal const val KEY_MODE = "connection_mode"
        internal const val KEY_PENDING_ANON_CODE = "pending_anon_code"
        const val MODE_DIRECT = "direct"
        const val MODE_RELAY = "relay"
        private const val DEFAULT_SERVER_NAME = "localhost"

        private const val PKI_DIR_NAME = "pki"
        const val FILE_CA_CERT = "ca.crt"
        const val FILE_CLIENT_CERT = "client.crt"
        const val FILE_CLIENT_KEY = "client.key"

        private const val ANDROID_KEYSTORE = "AndroidKeyStore"
        private const val KEYSTORE_ALIAS = "skymux_auth_token_aes_gcm_v1"
        private const val AES_GCM_TRANSFORMATION = "AES/GCM/NoPadding"
        private const val GCM_TAG_BITS = 128

        internal const val MODE_DIR_OWNER_ONLY = 448 // 0700
        internal const val MODE_FILE_OWNER_ONLY = 384 // 0600

        private fun getOrCreateAndroidKeystoreSecretKey(): SecretKey {
            val keyStore = KeyStore.getInstance(ANDROID_KEYSTORE).apply { load(null) }
            val existing = keyStore.getKey(KEYSTORE_ALIAS, null) as? SecretKey
            if (existing != null) return existing

            val keyGenerator = KeyGenerator.getInstance(KeyProperties.KEY_ALGORITHM_AES, ANDROID_KEYSTORE)
            val spec = KeyGenParameterSpec.Builder(
                KEYSTORE_ALIAS,
                KeyProperties.PURPOSE_ENCRYPT or KeyProperties.PURPOSE_DECRYPT,
            )
                .setBlockModes(KeyProperties.BLOCK_MODE_GCM)
                .setEncryptionPaddings(KeyProperties.ENCRYPTION_PADDING_NONE)
                .setKeySize(256)
                .setRandomizedEncryptionRequired(true)
                .build()
            keyGenerator.init(spec)
            return keyGenerator.generateKey()
        }

        private fun containsControlChar(value: String): Boolean =
            value.any { it.code < 0x20 || it.code == 0x7F }

        private fun containsControlOrWhitespace(value: String): Boolean =
            value.any { it.isWhitespace() || it.code < 0x20 || it.code == 0x7F }

        fun validateRelay(relayRaw: String): String {
            require(!containsControlChar(relayRaw)) {
                "relay contains invalid whitespace or control characters"
            }
            val relay = relayRaw.trim()
            require(relay.isNotEmpty()) { "relay is required" }
            require(!containsControlOrWhitespace(relay)) {
                "relay contains invalid whitespace or control characters"
            }

            val lower = relay.lowercase(Locale.US)
            if (lower.startsWith("ws://")) {
                throw IllegalArgumentException(
                    "Plaintext ws:// relays are not allowed; use wss:// so bearer tokens are encrypted in transit."
                )
            }
            if (lower.startsWith("wss://")) {
                val uri = try {
                    URI(relay)
                } catch (e: Exception) {
                    throw IllegalArgumentException("Invalid wss:// relay URL: ${e.message}", e)
                }
                require(uri.scheme.equals("wss", ignoreCase = true)) {
                    "Unsupported relay scheme; use wss:// or host:port"
                }
                require(!uri.host.isNullOrBlank()) { "wss:// relay URL must include a valid host" }
                require(uri.port == -1 || uri.port in 1..65535) {
                    "wss:// relay port must be between 1 and 65535"
                }
                return relay
            }
            if (relay.contains("://")) {
                throw IllegalArgumentException(
                    "Unsupported relay URL scheme; use wss:// or host:port for mTLS"
                )
            }

            // mTLS relay address: host:port or [ipv6]:port
            if (relay.startsWith("[")) {
                val closeIdx = relay.indexOf("]:")
                require(closeIdx > 1) { "Invalid IPv6 relay address; expected [host]:port" }
                val host = relay.substring(1, closeIdx)
                val port = relay.substring(closeIdx + 2).toIntOrNull()
                require(host.isNotBlank()) { "Relay host must not be empty" }
                require(port != null && port in 1..65535) { "Relay port must be between 1 and 65535" }
            } else {
                val colonIdx = relay.lastIndexOf(':')
                require(colonIdx > 0 && colonIdx < relay.length - 1) {
                    "Invalid mTLS relay address; expected host:port"
                }
                val host = relay.substring(0, colonIdx)
                val port = relay.substring(colonIdx + 1).toIntOrNull()
                require(host.isNotBlank() && !host.contains(':')) {
                    "Invalid mTLS relay host; wrap IPv6 addresses in brackets"
                }
                require(port != null && port in 1..65535) { "Relay port must be between 1 and 65535" }
            }
            return relay
        }

        fun validateServerName(raw: String): String {
            require(!containsControlChar(raw)) {
                "server_name contains invalid whitespace or control characters"
            }
            val name = raw.trim()
            require(name.isNotEmpty()) { "server_name is required" }
            require(!containsControlOrWhitespace(name)) {
                "server_name contains invalid whitespace or control characters"
            }
            return name
        }

        fun validateAuthToken(raw: String): String {
            require(!containsControlChar(raw)) {
                "auth_token contains invalid whitespace or control characters"
            }
            val token = raw.trim()
            require(token.isNotEmpty()) { "auth_token is required for wss:// relays" }
            require(!containsControlOrWhitespace(token)) {
                "auth_token contains invalid whitespace or control characters"
            }
            return token
        }

        fun validatePemCert(raw: String, fieldName: String): String {
            val pem = raw.trim()
            require(
                pem.contains("-----BEGIN CERTIFICATE-----") &&
                    pem.contains("-----END CERTIFICATE-----")
            ) {
                "$fieldName must be a valid PEM certificate"
            }
            return pem
        }

        fun validatePemPrivateKey(raw: String): String {
            val pem = raw.trim()
            require(
                pem.contains("-----BEGIN ") &&
                    pem.contains("PRIVATE KEY-----") &&
                    pem.contains("-----END ")
            ) {
                "client_key_pem must be a valid PEM private key"
            }
            return pem
        }

        fun validateSpkiPin(raw: String?): String? {
            if (raw != null) {
                require(!containsControlChar(raw)) {
                    "relay_spki_pin_sha256 contains invalid whitespace or control characters"
                }
            }
            val trimmed = raw?.trim().orEmpty()
            if (trimmed.isEmpty()) return null
            require(!containsControlOrWhitespace(trimmed)) {
                "relay_spki_pin_sha256 contains invalid whitespace or control characters"
            }
            val lower = trimmed.lowercase(Locale.US)
            val b64 = when {
                lower.startsWith("sha256/") -> trimmed.substring(7)
                lower.startsWith("sha256:") -> trimmed.substring(7)
                trimmed.contains("/") && lower.startsWith("sha") ->
                    throw IllegalArgumentException("Unsupported SPKI pin algorithm; expected sha256/")
                else -> trimmed
            }
            val decoded = try {
                Base64.getDecoder().decode(b64)
            } catch (e: IllegalArgumentException) {
                throw IllegalArgumentException("Invalid base64 in relay_spki_pin_sha256", e)
            }
            require(decoded.size == 32) {
                "relay_spki_pin_sha256 must decode to 32 bytes (SHA-256), got ${decoded.size}"
            }
            return "sha256/${Base64.getEncoder().encodeToString(decoded)}"
        }

        fun validateForVpnStart(config: PairingConfig) {
            validateForVpnStart(config, AndroidPosixFileOps)
        }

        internal fun validateForVpnStart(config: PairingConfig, posixFileOps: PosixFileOps) {
            val relay = validateRelay(config.relay)
            validateServerName(config.serverName)
            if (relay.lowercase(Locale.US).startsWith("wss://")) {
                validateAuthToken(config.authToken.orEmpty())
                validateSpkiPin(config.relaySpkiPinSha256)
            } else {
                val caFile = File(config.pkiDir, FILE_CA_CERT)
                val certFile = File(config.pkiDir, FILE_CLIENT_CERT)
                val keyFile = File(config.pkiDir, FILE_CLIENT_KEY)
                require(caFile.isFile && caFile.length() > 0L) { "Missing mTLS CA certificate" }
                require(certFile.isFile && certFile.length() > 0L) { "Missing mTLS client certificate" }
                require(keyFile.isFile && keyFile.length() > 0L) { "Missing mTLS client private key" }
                ensurePrivatePkiDir(config.pkiDir, posixFileOps)
                enforceOwnerOnlyFilePermissions(keyFile, posixFileOps)
            }
        }

        private fun ensurePrivatePkiDir(dir: File, posixFileOps: PosixFileOps) {
            if (!dir.exists() && !dir.mkdirs()) {
                throw IllegalStateException("Failed to create PKI directory")
            }
            posixFileOps.chmod(dir.absolutePath, MODE_DIR_OWNER_ONLY)
        }

        private fun enforceOwnerOnlyFilePermissions(file: File, posixFileOps: PosixFileOps) {
            posixFileOps.chmod(file.absolutePath, MODE_FILE_OWNER_ONLY)
            file.setReadable(false, false)
            file.setReadable(true, true)
            file.setWritable(false, false)
            file.setWritable(true, true)
            file.setExecutable(false, false)
        }

        private fun writeOwnerOnlyFile(target: File, content: String, posixFileOps: PosixFileOps) {
            val tmpFile = File(target.parentFile, "${target.name}.tmp")
            try {
                posixFileOps.openWriteOnlyTruncate(tmpFile.absolutePath, MODE_FILE_OWNER_ONLY).use { out ->
                    out.write(content.toByteArray(Charsets.UTF_8))
                    out.fd.sync()
                }
                posixFileOps.rename(tmpFile.absolutePath, target.absolutePath)
                enforceOwnerOnlyFilePermissions(target, posixFileOps)
            } catch (e: Exception) {
                tmpFile.delete()
                throw e
            }
        }
    }
}
