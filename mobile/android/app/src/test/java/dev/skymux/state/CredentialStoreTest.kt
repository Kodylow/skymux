package dev.skymux.state

import android.content.SharedPreferences
import java.io.File
import java.io.FileOutputStream
import java.io.IOException
import java.nio.file.Files
import java.nio.file.Paths
import java.nio.file.StandardCopyOption
import java.nio.file.attribute.PosixFilePermission
import java.nio.file.attribute.PosixFilePermissions
import java.security.GeneralSecurityException
import java.util.Base64
import javax.crypto.KeyGenerator
import javax.crypto.SecretKey
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotEquals
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Rule
import org.junit.Test
import org.junit.rules.TemporaryFolder

class CredentialStoreTest {
    @get:Rule
    val tempFolder = TemporaryFolder()

    companion object {
        private const val TEST_CA_PEM =
            "-----BEGIN CERTIFICATE-----\nMIIB+TCCAWSgAwIBAgIUCA==\n-----END CERTIFICATE-----"
        private const val TEST_CLIENT_CERT_PEM =
            "-----BEGIN CERTIFICATE-----\nMIIB+TCCAWSgAwIBAgIUCLIENT==\n-----END CERTIFICATE-----"
        private const val TEST_CLIENT_KEY_PEM =
            "-----BEGIN PRIVATE KEY-----\nMC4CAQAwBQYDK2VwBCIEKEY1\n-----END PRIVATE KEY-----"
        private const val TEST_CLIENT_KEY_PEM_V2 =
            "-----BEGIN PRIVATE KEY-----\nMC4CAQAwBQYDK2VwBCIEKEY2\n-----END PRIVATE KEY-----"
        private val TEST_SPKI_PIN_B64: String =
            Base64.getEncoder().encodeToString(ByteArray(32) { i -> (i + 1).toByte() })
    }

    // --- validateRelay: valid cases ---

    @Test
    fun validateRelay_acceptsWssUrls() {
        assertEquals(
            "wss://relay.example.com",
            CredentialStore.validateRelay("wss://relay.example.com")
        )
        assertEquals(
            "wss://relay.example.com:443/ws",
            CredentialStore.validateRelay("  wss://relay.example.com:443/ws  ")
        )
        assertEquals(
            "wss://relay.example.com:8443/skymux?v=1",
            CredentialStore.validateRelay("wss://relay.example.com:8443/skymux?v=1")
        )
        assertEquals(
            "WSS://relay.example.com:443",
            CredentialStore.validateRelay("WSS://relay.example.com:443")
        )
        assertEquals(
            "wss://[::1]:8443/ws",
            CredentialStore.validateRelay("wss://[::1]:8443/ws")
        )
    }

    @Test
    fun validateRelay_acceptsMtlsHostPort() {
        assertEquals(
            "relay.example.com:4433",
            CredentialStore.validateRelay("relay.example.com:4433")
        )
        assertEquals(
            "203.0.113.10:4433",
            CredentialStore.validateRelay("  203.0.113.10:4433  ")
        )
        assertEquals(
            "[2001:db8::1]:4433",
            CredentialStore.validateRelay("[2001:db8::1]:4433")
        )
        assertEquals(
            "relay.example.com:1",
            CredentialStore.validateRelay("relay.example.com:1")
        )
        assertEquals(
            "relay.example.com:65535",
            CredentialStore.validateRelay("relay.example.com:65535")
        )
    }

    // --- validateRelay: rejected cases ---

    @Test
    fun validateRelay_rejectsPlaintextWsAndOtherSchemes() {
        val rejected = listOf(
            "ws://relay.example.com",
            "ws://relay.example.com:8080/ws",
            "WS://relay.example.com/ws",
            "http://relay.example.com",
            "https://relay.example.com",
            "tcp://relay.example.com:4433",
            "ftp://relay.example.com:21",
        )
        for (candidate in rejected) {
            assertThrowsIllegalArgument("Expected rejection for $candidate") {
                CredentialStore.validateRelay(candidate)
            }
        }
    }

    @Test
    fun validateRelay_rejectsEmptyAndBlank() {
        for (candidate in listOf("", "   ", "\t\n")) {
            assertThrowsIllegalArgument("Expected rejection for blank relay") {
                CredentialStore.validateRelay(candidate)
            }
        }
    }

    @Test
    fun validateRelay_rejectsInvalidPortsAndMalformedAddresses() {
        val rejected = listOf(
            "relay.example.com",
            "relay.example.com:",
            ":4433",
            "relay.example.com:0",
            "relay.example.com:65536",
            "relay.example.com:99999",
            "relay.example.com:-1",
            "relay.example.com:abc",
            "2001:db8::1:4433",
            "[2001:db8::1:4433",
            "[2001:db8::1]4433",
            "[]:4433",
            "[::1]:0",
            "[::1]:65536",
            "[::1]:abc",
            "wss://",
            "wss:///ws",
            "wss://relay.example.com:0",
            "wss://relay.example.com:65536",
            "wss://relay.example.com:abc",
            "wss://relay.example.com:-1",
        )
        for (candidate in rejected) {
            assertThrowsIllegalArgument("Expected rejection for $candidate") {
                CredentialStore.validateRelay(candidate)
            }
        }
    }

    @Test
    fun validateRelay_rejectsControlCharactersAndEmbeddedWhitespace() {
        val rejected = listOf(
            "wss://relay.example.com/ws\nInjected: true",
            "wss://relay.example.com/ws\r\n",
            "wss://relay.example.com/w s",
            "wss://relay.example.com\t/ws",
            "wss://relay.example.com/\u0000ws",
            "wss://relay.example.com/\u007Fws",
            "relay.example.com :4433",
            "relay.example.com:4433\u0007",
            "relay\n.example.com:4433",
        )
        for (candidate in rejected) {
            assertThrowsIllegalArgument("Expected rejection for control/whitespace relay") {
                CredentialStore.validateRelay(candidate)
            }
        }
    }

    // --- validateServerName ---

    @Test
    fun validateServerName_acceptsValidNamesAndTrims() {
        assertEquals("localhost", CredentialStore.validateServerName("localhost"))
        assertEquals("relay.skymux.dev", CredentialStore.validateServerName("  relay.skymux.dev  "))
        assertEquals("203.0.113.10", CredentialStore.validateServerName("203.0.113.10"))
    }

    @Test
    fun validateServerName_rejectsEmptyAndControlChars() {
        val rejected = listOf(
            "",
            "   ",
            "relay skymux.dev",
            "relay.skymux.dev\n",
            "relay\r.skymux.dev",
            "relay\t.skymux.dev",
            "relay\u0000.skymux.dev",
            "relay\u007F.skymux.dev",
        )
        for (candidate in rejected) {
            assertThrowsIllegalArgument("Expected rejection for server_name") {
                CredentialStore.validateServerName(candidate)
            }
        }
    }

    // --- validateAuthToken ---

    @Test
    fun validateAuthToken_acceptsValidTokensAndTrims() {
        assertEquals("tok_abc123-XYZ_789", CredentialStore.validateAuthToken("tok_abc123-XYZ_789"))
        assertEquals("secret.jwt.token", CredentialStore.validateAuthToken("  secret.jwt.token  "))
    }

    @Test
    fun validateAuthToken_rejectsEmptyAndControlChars() {
        val rejected = listOf(
            "",
            "   ",
            "Bearer token-with-space",
            "tok\nX-Injected: 1",
            "tok\r\n",
            "tok\t123",
            "tok\u0000123",
            "tok\u007F123",
        )
        for (candidate in rejected) {
            assertThrowsIllegalArgument("Expected rejection for auth_token") {
                CredentialStore.validateAuthToken(candidate)
            }
        }
    }

    // --- validatePemCert ---

    @Test
    fun validatePemCert_acceptsValidPemAndTrims() {
        val raw = "\n-----BEGIN CERTIFICATE-----\nMIIB+TCCAWSgAwIBAgIU\n-----END CERTIFICATE-----\n"
        assertEquals(raw.trim(), CredentialStore.validatePemCert(raw, "ca_cert_pem"))
    }

    @Test
    fun validatePemCert_rejectsMalformedAndIncludesFieldName() {
        val rejected = listOf(
            "",
            "   ",
            "not a pem",
            "-----BEGIN CERTIFICATE-----\nMIIB",
            "MIIB\n-----END CERTIFICATE-----",
            "-----BEGIN PRIVATE KEY-----\nMIIB\n-----END PRIVATE KEY-----",
        )
        for (candidate in rejected) {
            val err = assertThrowsIllegalArgument("Expected rejection for PEM cert") {
                CredentialStore.validatePemCert(candidate, "client_cert_pem")
            }
            assertTrue(
                "Error message should mention field name, got: ${err.message}",
                err.message?.contains("client_cert_pem") == true
            )
        }
    }

    // --- validatePemPrivateKey ---

    @Test
    fun validatePemPrivateKey_acceptsPkcs8RsaAndEcKeys() {
        val pkcs8 = "-----BEGIN PRIVATE KEY-----\nMC4CAQAwBQYDK2VwBCIE\n-----END PRIVATE KEY-----"
        val rsa = "-----BEGIN RSA PRIVATE KEY-----\nMIIEpAIBAAKCAQEA\n-----END RSA PRIVATE KEY-----"
        val ec = "  -----BEGIN EC PRIVATE KEY-----\nMHcCAQEEIA==\n-----END EC PRIVATE KEY-----  "

        assertEquals(pkcs8, CredentialStore.validatePemPrivateKey(pkcs8))
        assertEquals(rsa, CredentialStore.validatePemPrivateKey(rsa))
        assertEquals(ec.trim(), CredentialStore.validatePemPrivateKey(ec))
    }

    @Test
    fun validatePemPrivateKey_rejectsCertificatesAndMalformedInputs() {
        val rejected = listOf(
            "",
            "   ",
            "not a key",
            "-----BEGIN CERTIFICATE-----\nMIIB\n-----END CERTIFICATE-----",
            "-----BEGIN PRIVATE KEY-----\nMIIB",
            "MIIB\n-----END PRIVATE KEY-----",
            "-----BEGIN PUBLIC KEY-----\nMIIB\n-----END PUBLIC KEY-----",
        )
        for (candidate in rejected) {
            assertThrowsIllegalArgument("Expected rejection for PEM private key") {
                CredentialStore.validatePemPrivateKey(candidate)
            }
        }
    }

    // --- PairingConfig & validateForVpnStart ---

    @Test
    fun pairingConfig_isWssDetectsSchemeCaseInsensitively() {
        val dir = tempFolder.newFolder("pki-wss")
        val wss = PairingConfig("wss://relay.example.com/ws", "relay.example.com", "tok", dir, false)
        val upperWss = PairingConfig("WSS://relay.example.com/ws", "relay.example.com", "tok", dir, false)
        val mtls = PairingConfig("relay.example.com:4433", "relay.example.com", null, dir, false)

        assertTrue(wss.isWss)
        assertTrue(upperWss.isWss)
        assertFalse(mtls.isWss)
    }

    @Test
    fun validateForVpnStart_acceptsValidWssConfig() {
        val dir = tempFolder.newFolder("pki-valid-wss")
        val config = PairingConfig(
            relay = "wss://relay.example.com:443/ws",
            serverName = "relay.example.com",
            authToken = "valid-token-123",
            pkiDir = dir,
            edgeEnabled = false,
        )
        CredentialStore.validateForVpnStart(config)
    }

    @Test
    fun validateForVpnStart_rejectsWssWithMissingTokenOrPlaintextWs() {
        val dir = tempFolder.newFolder("pki-invalid-wss")
        assertThrowsIllegalArgument("Expected rejection for missing authToken") {
            CredentialStore.validateForVpnStart(
                PairingConfig("wss://relay.example.com/ws", "relay.example.com", null, dir, false)
            )
        }
        assertThrowsIllegalArgument("Expected rejection for blank authToken") {
            CredentialStore.validateForVpnStart(
                PairingConfig("wss://relay.example.com/ws", "relay.example.com", "   ", dir, false)
            )
        }
        assertThrowsIllegalArgument("Expected rejection for plaintext ws://") {
            CredentialStore.validateForVpnStart(
                PairingConfig("ws://relay.example.com/ws", "relay.example.com", "tok", dir, false)
            )
        }
    }

    @Test
    fun validateForVpnStart_rejectsMtlsWhenRequiredPkiFilesMissingOrEmpty() {
        val dir = tempFolder.newFolder("pki-missing")
        val config = PairingConfig("relay.example.com:4433", "relay.example.com", null, dir, false)

        // All files missing -> fails on CA cert
        assertThrowsIllegalArgument("Expected rejection when ca.crt is missing") {
            CredentialStore.validateForVpnStart(config)
        }

        // Write non-empty CA cert, missing client cert
        File(dir, CredentialStore.FILE_CA_CERT).writeText("-----BEGIN CERTIFICATE-----\nX\n-----END CERTIFICATE-----\n")
        assertThrowsIllegalArgument("Expected rejection when client.crt is missing") {
            CredentialStore.validateForVpnStart(config)
        }

        // Write non-empty client cert, empty client key
        File(dir, CredentialStore.FILE_CLIENT_CERT).writeText("-----BEGIN CERTIFICATE-----\nY\n-----END CERTIFICATE-----\n")
        File(dir, CredentialStore.FILE_CLIENT_KEY).writeText("")
        assertThrowsIllegalArgument("Expected rejection when client.key is empty") {
            CredentialStore.validateForVpnStart(config)
        }
    }

    // --- validateSpkiPin ---

    @Test
    fun validateSpkiPin_acceptsAndNormalizesValidPinsAndRejectsInvalid() {
        val expected = "sha256/$TEST_SPKI_PIN_B64"
        assertNull(CredentialStore.validateSpkiPin(null))
        assertNull(CredentialStore.validateSpkiPin("   "))
        assertEquals(expected, CredentialStore.validateSpkiPin(TEST_SPKI_PIN_B64))
        assertEquals(expected, CredentialStore.validateSpkiPin("sha256/$TEST_SPKI_PIN_B64"))
        assertEquals(expected, CredentialStore.validateSpkiPin("SHA256:$TEST_SPKI_PIN_B64"))

        val shortB64 = Base64.getEncoder().encodeToString(ByteArray(16))
        val rejected = listOf(
            "sha1/$TEST_SPKI_PIN_B64",
            "sha256/$shortB64",
            "sha256/not!valid!base64",
            "sha256/$TEST_SPKI_PIN_B64\n",
            "sha256/ $TEST_SPKI_PIN_B64",
        )
        for (candidate in rejected) {
            assertThrowsIllegalArgument("Expected rejection for SPKI pin: $candidate") {
                CredentialStore.validateSpkiPin(candidate)
            }
        }
    }

    // --- Switching back to the server before this one ---

    private fun newStore() =
        CredentialStore(FakeSharedPreferences(), File(tempFolder.root, "pki"), newAes256Key().let { { it } }, JvmPosixFileOps())

    @Test
    fun usePrevious_swapsBothServersWithTheirSecrets() {
        val store = newStore()
        store.saveWsPairing("wss://home.example.com/mux", "home.example.com", "home-token", TEST_SPKI_PIN_B64)
        assertNull(store.previousAddress())
        store.saveWsPairing("wss://skymux.example.com/mux", "skymux.example.com", "pass-code")

        store.usePrevious()
        val home = store.loadConfig()!!
        assertEquals("wss://home.example.com/mux", home.relay)
        assertEquals("home.example.com", home.serverName)
        assertEquals("home-token", home.authToken)
        assertEquals("sha256/$TEST_SPKI_PIN_B64", home.relaySpkiPinSha256)

        store.usePrevious()
        val pass = store.loadConfig()!!
        assertEquals("wss://skymux.example.com/mux", pass.relay)
        assertEquals("pass-code", pass.authToken)
        assertNull(pass.relaySpkiPinSha256)
        assertEquals("wss://home.example.com/mux", store.previousAddress())
    }

    @Test
    fun aNewCodeForTheSameServerKeepsTheOneBeforeIt() {
        val store = newStore()
        store.saveWsPairing("wss://home.example.com/mux", "home.example.com", "home-token")
        store.saveWsPairing("wss://skymux.example.com/mux", "skymux.example.com", "old-pass")
        store.saveWsPairing("wss://skymux.example.com/mux", "skymux.example.com", "new-pass")
        assertEquals("wss://home.example.com/mux", store.previousAddress())
    }

    @Test
    fun usePrevious_afterACertificateServerForgetsIt() {
        val store = newStore()
        store.saveWsPairing("wss://home.example.com/mux", "home.example.com", "home-token")
        store.saveMtlsPairing("203.0.113.10:4433", "localhost", TEST_CA_PEM, TEST_CLIENT_CERT_PEM, TEST_CLIENT_KEY_PEM)
        assertFalse(store.canComeBack())

        store.usePrevious()
        assertEquals("home-token", store.loadConfig()!!.authToken)
        assertNull(store.previousAddress())
        assertFalse(File(store.pkiDir, CredentialStore.FILE_CLIENT_KEY).exists())
    }

    @Test
    fun clearRelay_forgetsThePreviousServerToo() {
        val store = newStore()
        store.saveWsPairing("wss://home.example.com/mux", "home.example.com", "home-token")
        store.saveWsPairing("wss://skymux.example.com/mux", "skymux.example.com", "pass-code")
        store.clearRelay()
        assertNull(store.previousAddress())
        assertFalse(store.hasRelay())
    }

    // --- Token encryption, decryption, and legacy plaintext migration ---

    @Test
    fun saveWsPairing_encryptsTokenWithAesGcmAndLoadConfigDecryptsIt() {
        val prefs = FakeSharedPreferences()
        val pkiDir = File(tempFolder.root, "pki-ws-enc")
        val key = newAes256Key()
        val posixOps = JvmPosixFileOps()
        val store = CredentialStore(prefs, pkiDir, { key }, posixOps)

        val saved = store.saveWsPairing(
            relayRaw = "  wss://relay.example.com:443/ws  ",
            serverNameRaw = "  relay.example.com  ",
            authTokenRaw = "  tok_super_secret_42  ",
            relaySpkiPinSha256Raw = "sha256:$TEST_SPKI_PIN_B64",
        )

        assertEquals("wss://relay.example.com:443/ws", saved.relay)
        assertEquals("relay.example.com", saved.serverName)
        assertEquals("tok_super_secret_42", saved.authToken)
        assertEquals("sha256/$TEST_SPKI_PIN_B64", saved.relaySpkiPinSha256)
        assertTrue(saved.isWss)
        assertTrue(store.hasRelay())

        // Plaintext legacy key must never be written.

        // Stored encrypted blob must use iv:ciphertext base64 format and not expose plaintext.
        val rawEncrypted = prefs.getString(CredentialStore.KEY_AUTH_TOKEN_ENC, null)
        assertNotNull(rawEncrypted)
        assertFalse(rawEncrypted!!.contains("tok_super_secret_42"))
        val parts = rawEncrypted.split(":", limit = 2)
        assertEquals(2, parts.size)
        val iv = Base64.getDecoder().decode(parts[0])
        val ciphertext = Base64.getDecoder().decode(parts[1])
        assertEquals("AES-GCM IV should be 12 bytes", 12, iv.size)
        assertEquals(
            "AES-GCM ciphertext should be plaintext length + 16-byte tag",
            "tok_super_secret_42".toByteArray(Charsets.UTF_8).size + 16,
            ciphertext.size
        )

        // Fresh store instance reading from the same prefs + key decrypts back to the original token.
        val reloaded = CredentialStore(prefs, pkiDir, { key }, posixOps).loadConfig()
        assertNotNull(reloaded)
        assertEquals("wss://relay.example.com:443/ws", reloaded!!.relay)
        assertEquals("relay.example.com", reloaded.serverName)
        assertEquals("tok_super_secret_42", reloaded.authToken)
        assertEquals("sha256/$TEST_SPKI_PIN_B64", reloaded.relaySpkiPinSha256)
    }

    @Test
    fun saveWsPairing_usesFreshRandomIvOnEachEncryption() {
        val prefs = FakeSharedPreferences()
        val pkiDir = File(tempFolder.root, "pki-ws-iv")
        val key = newAes256Key()
        val store = CredentialStore(prefs, pkiDir, { key }, JvmPosixFileOps())

        store.saveWsPairing("wss://relay.example.com/ws", "relay.example.com", "same-token-value")
        val firstEnc = prefs.getString(CredentialStore.KEY_AUTH_TOKEN_ENC, null)

        store.saveWsPairing("wss://relay.example.com/ws", "relay.example.com", "same-token-value")
        val secondEnc = prefs.getString(CredentialStore.KEY_AUTH_TOKEN_ENC, null)

        assertNotNull(firstEnc)
        assertNotNull(secondEnc)
        assertNotEquals("Each encryption must produce a fresh IV/ciphertext", firstEnc, secondEnc)
        assertNotEquals(
            "IVs must differ across encryptions",
            firstEnc!!.substringBefore(':'),
            secondEnc!!.substringBefore(':')
        )
        assertEquals("same-token-value", store.loadConfig()?.authToken)
    }

    @Test
    fun loadConfig_rejectsCorruptedOrTamperedEncryptedToken() {
        val prefs = FakeSharedPreferences()
        val pkiDir = File(tempFolder.root, "pki-corrupt-enc")
        val key = newAes256Key()
        val posixOps = JvmPosixFileOps()
        val store = CredentialStore(prefs, pkiDir, { key }, posixOps)

        store.saveWsPairing("wss://relay.example.com/ws", "relay.example.com", "valid-token")
        val validEnc = prefs.getString(CredentialStore.KEY_AUTH_TOKEN_ENC, null)!!

        // 1. Missing iv:ciphertext delimiter -> IllegalArgumentException
        prefs.edit().putString(CredentialStore.KEY_AUTH_TOKEN_ENC, "malformed-without-colon").apply()
        assertThrowsIllegalArgument("Expected rejection for malformed encrypted token") {
            store.loadConfig()
        }

        // 2. Tampered ciphertext byte -> GCM authentication tag failure
        val (ivB64, ctB64) = validEnc.split(":", limit = 2)
        val ctBytes = Base64.getDecoder().decode(ctB64)
        ctBytes[0] = (ctBytes[0].toInt() xor 0xFF).toByte()
        val tampered = "$ivB64:${Base64.getEncoder().encodeToString(ctBytes)}"
        prefs.edit().putString(CredentialStore.KEY_AUTH_TOKEN_ENC, tampered).apply()
        assertThrows<GeneralSecurityException>("Expected GCM auth failure for tampered ciphertext") {
            store.loadConfig()
        }

        // 3. Different key -> GCM authentication tag failure
        prefs.edit().putString(CredentialStore.KEY_AUTH_TOKEN_ENC, validEnc).apply()
        val wrongKeyStore = CredentialStore(prefs, pkiDir, { newAes256Key() }, posixOps)
        assertThrows<GeneralSecurityException>("Expected GCM auth failure for wrong key") {
            wrongKeyStore.loadConfig()
        }
    }

    // --- mTLS atomic persistence, owner-only permissions (0700/0600), and wss:// cleanup ---

    @Test
    fun saveMtlsPairing_writesPkiFilesAtomicallyWithOwnerOnlyPermissions() {
        val prefs = FakeSharedPreferences()
        val pkiDir = File(tempFolder.root, "pki-mtls-atomic")
        val posixOps = JvmPosixFileOps()
        val store = CredentialStore(prefs, pkiDir, { newAes256Key() }, posixOps)

        val saved = store.saveMtlsPairing(
            relayRaw = "  relay.example.com:4433  ",
            serverNameRaw = "  relay.example.com  ",
            caCertPemRaw = "\n$TEST_CA_PEM\n",
            clientCertPemRaw = "\n$TEST_CLIENT_CERT_PEM\n",
            clientKeyPemRaw = "\n$TEST_CLIENT_KEY_PEM\n",
        )

        assertEquals("relay.example.com:4433", saved.relay)
        assertEquals("relay.example.com", saved.serverName)
        assertNull(saved.authToken)
        assertNull(saved.relaySpkiPinSha256)
        assertFalse(saved.isWss)

        // Verify directory permissions are 0700 (rwx------).
        assertTrue(pkiDir.isDirectory)
        assertPosixMode(pkiDir, "rwx------")
        assertTrue(
            "Expected chmod 0700 on pkiDir",
            posixOps.chmodCalls.any { it.first == pkiDir.absolutePath && it.second == CredentialStore.MODE_DIR_OWNER_ONLY }
        )

        val expectedFiles = mapOf(
            CredentialStore.FILE_CA_CERT to TEST_CA_PEM,
            CredentialStore.FILE_CLIENT_CERT to TEST_CLIENT_CERT_PEM,
            CredentialStore.FILE_CLIENT_KEY to TEST_CLIENT_KEY_PEM,
        )

        for ((name, expectedContent) in expectedFiles) {
            val target = File(pkiDir, name)
            val tmp = File(pkiDir, "$name.tmp")

            assertTrue("Expected $name to exist", target.isFile)
            assertFalse("Temp file $name.tmp must not remain after atomic rename", tmp.exists())
            assertEquals(expectedContent, target.readText(Charsets.UTF_8))
            assertPosixMode(target, "rw-------")

            assertTrue(
                "Expected $name.tmp opened with mode 0600",
                posixOps.openCalls.any { it.first == tmp.absolutePath && it.second == CredentialStore.MODE_FILE_OWNER_ONLY }
            )
            assertTrue(
                "Expected atomic rename from $name.tmp to $name",
                posixOps.renameCalls.any { it.first == tmp.absolutePath && it.second == target.absolutePath }
            )
            assertTrue(
                "Expected chmod 0600 on $name",
                posixOps.chmodCalls.any { it.first == target.absolutePath && it.second == CredentialStore.MODE_FILE_OWNER_ONLY }
            )
        }

        // Loaded config should pass VPN start validation.
        val loaded = store.loadConfig()
        assertNotNull(loaded)
        assertEquals("relay.example.com:4433", loaded!!.relay)
        assertNull(loaded.authToken)
        CredentialStore.validateForVpnStart(loaded, posixOps)
    }

    @Test
    fun saveMtlsPairing_clearsPreviousWsCredentialsAndSpkiPin() {
        val prefs = FakeSharedPreferences()
        val pkiDir = File(tempFolder.root, "pki-ws-to-mtls")
        val key = newAes256Key()
        val store = CredentialStore(prefs, pkiDir, { key }, JvmPosixFileOps())

        store.saveWsPairing(
            relayRaw = "wss://relay.example.com/ws",
            serverNameRaw = "relay.example.com",
            authTokenRaw = "bearer-secret",
            relaySpkiPinSha256Raw = "sha256/$TEST_SPKI_PIN_B64",
        )

        store.saveMtlsPairing(
            relayRaw = "relay.example.com:4433",
            serverNameRaw = "relay.example.com",
            caCertPemRaw = TEST_CA_PEM,
            clientCertPemRaw = TEST_CLIENT_CERT_PEM,
            clientKeyPemRaw = TEST_CLIENT_KEY_PEM,
        )

        assertFalse(prefs.contains(CredentialStore.KEY_AUTH_TOKEN_ENC))
        assertFalse(prefs.contains(CredentialStore.KEY_SPKI_PIN))

        val loaded = store.loadConfig()
        assertNotNull(loaded)
        assertNull(loaded!!.authToken)
        assertNull(loaded.relaySpkiPinSha256)
    }

    @Test
    fun saveWsPairing_clearsMtlsKeyMaterialWhenSwitchingFromMtls() {
        val prefs = FakeSharedPreferences()
        val pkiDir = File(tempFolder.root, "pki-mtls-to-ws")
        val key = newAes256Key()
        val store = CredentialStore(prefs, pkiDir, { key }, JvmPosixFileOps())

        store.saveMtlsPairing(
            relayRaw = "relay.example.com:4433",
            serverNameRaw = "relay.example.com",
            caCertPemRaw = TEST_CA_PEM,
            clientCertPemRaw = TEST_CLIENT_CERT_PEM,
            clientKeyPemRaw = TEST_CLIENT_KEY_PEM,
        )

        val caFile = File(pkiDir, CredentialStore.FILE_CA_CERT)
        val certFile = File(pkiDir, CredentialStore.FILE_CLIENT_CERT)
        val keyFile = File(pkiDir, CredentialStore.FILE_CLIENT_KEY)
        assertTrue(caFile.isFile)
        assertTrue(certFile.isFile)
        assertTrue(keyFile.isFile)

        store.saveWsPairing(
            relayRaw = "wss://relay.example.com/ws",
            serverNameRaw = "relay.example.com",
            authTokenRaw = "switched-ws-token",
        )

        assertFalse("ca.crt must be deleted when switching to wss://", caFile.exists())
        assertFalse("client.crt must be deleted when switching to wss://", certFile.exists())
        assertFalse("client.key must be deleted when switching to wss://", keyFile.exists())

        val loaded = store.loadConfig()
        assertNotNull(loaded)
        assertTrue(loaded!!.isWss)
        assertEquals("switched-ws-token", loaded.authToken)
    }

    @Test
    fun saveMtlsPairing_cleansUpTmpFileAndPreservesExistingKeyOnRenameFailure() {
        val prefs = FakeSharedPreferences()
        val pkiDir = File(tempFolder.root, "pki-mtls-atomic-fail")
        val posixOps = JvmPosixFileOps()
        val store = CredentialStore(prefs, pkiDir, { newAes256Key() }, posixOps)

        store.saveMtlsPairing(
            relayRaw = "relay1.example.com:4433",
            serverNameRaw = "relay1.example.com",
            caCertPemRaw = TEST_CA_PEM,
            clientCertPemRaw = TEST_CLIENT_CERT_PEM,
            clientKeyPemRaw = TEST_CLIENT_KEY_PEM,
        )

        posixOps.failOnRename = { _, newPath -> newPath.endsWith(CredentialStore.FILE_CLIENT_KEY) }

        assertThrows<IOException>("Expected IOException from simulated rename failure") {
            store.saveMtlsPairing(
                relayRaw = "relay2.example.com:4433",
                serverNameRaw = "relay2.example.com",
                caCertPemRaw = TEST_CA_PEM,
                clientCertPemRaw = TEST_CLIENT_CERT_PEM,
                clientKeyPemRaw = TEST_CLIENT_KEY_PEM_V2,
            )
        }

        val keyTmp = File(pkiDir, "${CredentialStore.FILE_CLIENT_KEY}.tmp")
        val keyFile = File(pkiDir, CredentialStore.FILE_CLIENT_KEY)
        assertFalse("Failed atomic write must delete .tmp file", keyTmp.exists())
        assertEquals(
            "Existing client.key must remain intact when atomic rename fails",
            TEST_CLIENT_KEY_PEM,
            keyFile.readText(Charsets.UTF_8)
        )
        assertEquals(
            "Preferences must not advance to the new relay when file write fails",
            "relay1.example.com:4433",
            store.loadConfig()?.relay
        )
    }

    @Test
    fun validateForVpnStart_tightensPermissiveMtlsPermissions() {
        val prefs = FakeSharedPreferences()
        val pkiDir = File(tempFolder.root, "pki-tighten-perms")
        val posixOps = JvmPosixFileOps()
        val store = CredentialStore(prefs, pkiDir, { newAes256Key() }, posixOps)

        val config = store.saveMtlsPairing(
            relayRaw = "relay.example.com:4433",
            serverNameRaw = "relay.example.com",
            caCertPemRaw = TEST_CA_PEM,
            clientCertPemRaw = TEST_CLIENT_CERT_PEM,
            clientKeyPemRaw = TEST_CLIENT_KEY_PEM,
        )

        val keyFile = File(pkiDir, CredentialStore.FILE_CLIENT_KEY)
        Files.setPosixFilePermissions(pkiDir.toPath(), PosixFilePermissions.fromString("rwxr-xr-x"))
        Files.setPosixFilePermissions(keyFile.toPath(), PosixFilePermissions.fromString("rw-r--r--"))

        CredentialStore.validateForVpnStart(config, posixOps)

        assertPosixMode(pkiDir, "rwx------")
        assertPosixMode(keyFile, "rw-------")
    }

    // --- Test helpers & JVM doubles ---

    private fun newAes256Key(): SecretKey =
        KeyGenerator.getInstance("AES").apply { init(256) }.generateKey()

    private fun assertPosixMode(file: File, expected: String) {
        val actual = PosixFilePermissions.toString(Files.getPosixFilePermissions(file.toPath()))
        assertEquals("Unexpected POSIX permissions on ${file.name}", expected, actual)
    }

    private inline fun <reified T : Throwable> assertThrows(
        message: String,
        block: () -> Unit,
    ): T {
        try {
            block()
        } catch (e: Throwable) {
            if (T::class.java.isInstance(e)) {
                return T::class.java.cast(e)!!
            }
            throw AssertionError("$message (unexpected exception: ${e::class.java.name}: ${e.message})", e)
        }
        throw AssertionError(message)
    }

    private fun assertThrowsIllegalArgument(
        message: String,
        block: () -> Unit,
    ): IllegalArgumentException = assertThrows(message, block)

    @Test
    fun pendingPassCode_isEncryptedReusedAndCleared() {
        val prefs = FakeSharedPreferences()
        val key = newAes256Key()
        val store = CredentialStore(prefs, File(tempFolder.root, "pki-pending"), { key }, JvmPosixFileOps())
        assertFalse(store.hasPendingAnonCode())

        val code = store.getOrCreatePendingAnonCode()
        assertEquals(code, store.getOrCreatePendingAnonCode())
        assertTrue(store.hasPendingAnonCode())
        assertFalse(prefs.all.values.any { it.toString().contains("SKYMUX-") })

        store.clearPendingAnonCode()
        assertNull(store.getPendingAnonCode())
        assertFalse(store.hasPendingAnonCode())
    }

    @Test
    fun clearRelay_forgetsEveryCredentialAndFallsBackToDirect() {
        val prefs = FakeSharedPreferences()
        val key = newAes256Key()
        val store = CredentialStore(prefs, File(tempFolder.root, "pki-clear"), { key }, JvmPosixFileOps())
        store.saveMtlsPairing("relay.example.com:7443", "relay.example.com", TEST_CA_PEM, TEST_CLIENT_CERT_PEM, TEST_CLIENT_KEY_PEM)
        store.clearRelay()
        assertFalse(File(store.pkiDir, CredentialStore.FILE_CLIENT_KEY).exists())

        store.saveWsPairing("wss://relay.example.com/mux", "relay.example.com", "tok_secret")
        store.clearRelay()
        assertFalse(store.hasRelay())
        assertNull(store.loadConfig())
        assertEquals(CredentialStore.MODE_DIRECT, store.getMode())
        assertFalse(prefs.contains(CredentialStore.KEY_AUTH_TOKEN_ENC))
    }

    private class JvmPosixFileOps : PosixFileOps {
        val chmodCalls = mutableListOf<Pair<String, Int>>()
        val openCalls = mutableListOf<Pair<String, Int>>()
        val renameCalls = mutableListOf<Pair<String, String>>()
        var failOnRename: ((oldPath: String, newPath: String) -> Boolean)? = null

        override fun chmod(path: String, mode: Int) {
            chmodCalls.add(path to mode)
            Files.setPosixFilePermissions(Paths.get(path), modeToPosixPermissions(mode))
        }

        override fun openWriteOnlyTruncate(path: String, mode: Int): FileOutputStream {
            openCalls.add(path to mode)
            val filePath = Paths.get(path)
            if (!Files.exists(filePath)) {
                Files.createFile(
                    filePath,
                    PosixFilePermissions.asFileAttribute(modeToPosixPermissions(mode))
                )
            }
            Files.setPosixFilePermissions(filePath, modeToPosixPermissions(mode))
            return FileOutputStream(filePath.toFile(), false)
        }

        override fun rename(oldPath: String, newPath: String) {
            renameCalls.add(oldPath to newPath)
            if (failOnRename?.invoke(oldPath, newPath) == true) {
                throw IOException("Simulated rename failure for $newPath")
            }
            Files.move(
                Paths.get(oldPath),
                Paths.get(newPath),
                StandardCopyOption.REPLACE_EXISTING,
                StandardCopyOption.ATOMIC_MOVE,
            )
        }

        private fun modeToPosixPermissions(mode: Int): Set<PosixFilePermission> {
            val perms = mutableSetOf<PosixFilePermission>()
            if ((mode and 0x100) != 0) perms.add(PosixFilePermission.OWNER_READ)
            if ((mode and 0x080) != 0) perms.add(PosixFilePermission.OWNER_WRITE)
            if ((mode and 0x040) != 0) perms.add(PosixFilePermission.OWNER_EXECUTE)
            if ((mode and 0x020) != 0) perms.add(PosixFilePermission.GROUP_READ)
            if ((mode and 0x010) != 0) perms.add(PosixFilePermission.GROUP_WRITE)
            if ((mode and 0x008) != 0) perms.add(PosixFilePermission.GROUP_EXECUTE)
            if ((mode and 0x004) != 0) perms.add(PosixFilePermission.OTHERS_READ)
            if ((mode and 0x002) != 0) perms.add(PosixFilePermission.OTHERS_WRITE)
            if ((mode and 0x001) != 0) perms.add(PosixFilePermission.OTHERS_EXECUTE)
            return perms
        }
    }

    private class FakeSharedPreferences : SharedPreferences {
        private val data = linkedMapOf<String, Any?>()

        override fun getAll(): MutableMap<String, *> = LinkedHashMap(data)

        override fun getString(key: String?, defValue: String?): String? =
            (data[key] as? String) ?: defValue

        @Suppress("UNCHECKED_CAST")
        override fun getStringSet(key: String?, defValues: MutableSet<String>?): MutableSet<String>? =
            (data[key] as? Set<String>)?.toMutableSet() ?: defValues

        override fun getInt(key: String?, defValue: Int): Int =
            (data[key] as? Int) ?: defValue

        override fun getLong(key: String?, defValue: Long): Long =
            (data[key] as? Long) ?: defValue

        override fun getFloat(key: String?, defValue: Float): Float =
            (data[key] as? Float) ?: defValue

        override fun getBoolean(key: String?, defValue: Boolean): Boolean =
            (data[key] as? Boolean) ?: defValue

        override fun contains(key: String?): Boolean = data.containsKey(key)

        override fun edit(): SharedPreferences.Editor = FakeEditor()

        override fun registerOnSharedPreferenceChangeListener(
            listener: SharedPreferences.OnSharedPreferenceChangeListener?
        ) = Unit

        override fun unregisterOnSharedPreferenceChangeListener(
            listener: SharedPreferences.OnSharedPreferenceChangeListener?
        ) = Unit

        private inner class FakeEditor : SharedPreferences.Editor {
            private val updates = linkedMapOf<String, Any?>()
            private val removals = linkedSetOf<String>()
            private var clearAll = false

            override fun putString(key: String?, value: String?): SharedPreferences.Editor = apply {
                if (key != null) {
                    if (value == null) removals.add(key) else {
                        removals.remove(key)
                        updates[key] = value
                    }
                }
            }

            override fun putStringSet(key: String?, values: MutableSet<String>?): SharedPreferences.Editor = apply {
                if (key != null) {
                    if (values == null) removals.add(key) else {
                        removals.remove(key)
                        updates[key] = LinkedHashSet(values)
                    }
                }
            }

            override fun putInt(key: String?, value: Int): SharedPreferences.Editor = apply {
                if (key != null) {
                    removals.remove(key)
                    updates[key] = value
                }
            }

            override fun putLong(key: String?, value: Long): SharedPreferences.Editor = apply {
                if (key != null) {
                    removals.remove(key)
                    updates[key] = value
                }
            }

            override fun putFloat(key: String?, value: Float): SharedPreferences.Editor = apply {
                if (key != null) {
                    removals.remove(key)
                    updates[key] = value
                }
            }

            override fun putBoolean(key: String?, value: Boolean): SharedPreferences.Editor = apply {
                if (key != null) {
                    removals.remove(key)
                    updates[key] = value
                }
            }

            override fun remove(key: String?): SharedPreferences.Editor = apply {
                if (key != null) {
                    updates.remove(key)
                    removals.add(key)
                }
            }

            override fun clear(): SharedPreferences.Editor = apply {
                clearAll = true
                updates.clear()
                removals.clear()
            }

            override fun commit(): Boolean {
                apply()
                return true
            }

            override fun apply() {
                if (clearAll) data.clear()
                for (key in removals) data.remove(key)
                data.putAll(updates)
            }
        }
    }
}
