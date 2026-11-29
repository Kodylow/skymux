package dev.skymux

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Rule
import org.junit.Test
import org.junit.rules.TemporaryFolder
import java.io.File

class CredentialStoreTest {
    @get:Rule
    val tempFolder = TemporaryFolder()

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

    private fun assertThrowsIllegalArgument(
        message: String,
        block: () -> Unit,
    ): IllegalArgumentException {
        try {
            block()
        } catch (e: IllegalArgumentException) {
            return e
        }
        throw AssertionError(message)
    }
}
