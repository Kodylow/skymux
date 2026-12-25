package dev.skymux.state

import android.annotation.SuppressLint
import android.content.Context
import android.os.Bundle
import dev.skymux.R
import java.io.IOException
import java.net.HttpURLConnection
import java.net.URL
import java.security.GeneralSecurityException
import org.json.JSONException
import org.json.JSONObject

/** What to say when a server refuses a 6-digit code. [answer] is `ClaimRefused` in skymux-proto. */
internal fun refusedCodeText(answer: String): Int {
    val reason = try {
        JSONObject(answer).optString("reason")
    } catch (_: JSONException) {
        ""
    }
    return when (reason) {
        "unknown" -> R.string.error_code_unknown
        "expired" -> R.string.error_code_expired
        "used" -> R.string.error_code_used
        "cancelled" -> R.string.error_code_cancelled
        else -> R.string.error_code_rejected
    }
}

/** Checks pass codes and connects to people's own servers. */
@SuppressLint("StaticFieldLeak") // Holds no context; each call uses the application's.
internal object BoostSetup : LongTask<BoostSetup.State>(State.Idle) {
    sealed interface State {
        data object Idle : State
        data object Working : State

        /** [detail] fills the server's name into [message]. */
        data class Failed(val message: Int, val detail: String = "") : State
        data object Done : State
    }

    private const val TIMEOUT_MS = 15_000
    private const val TOO_MANY_REQUESTS = 429

    private class Problem(val text: Int, val detail: String = "") : Exception()

    fun reset() {
        if (state != State.Working) set(State.Idle)
    }

    fun fail(message: Int) = set(State.Failed(message))

    /** Turns on the pass if it is active. */
    fun usePass(context: Context, rawCode: String) {
        if (state == State.Working) return
        val code = PassCode.parse(rawCode) ?: return fail(R.string.error_pass_format)
        val app = context.applicationContext
        start {
            val endsAt = activeUntil(code, orElse = R.string.error_pass_unknown)
            CredentialStore(app).run {
                saveWsPairing(SkyMuxServer.RELAY, SkyMuxServer.HOST, code)
                clearPendingAnonCode()
            }
            AppPrefs(app).passEndsAt = endsAt
        }
    }

    /** Checks the pass being bought. Quiet about "not paid yet", which is normal on the way back. */
    fun checkPurchase(context: Context, quiet: Boolean) {
        if (state == State.Working) return
        val app = context.applicationContext
        run(during = State.Working) {
            val result = attempt {
                val store = CredentialStore(app)
                val code = store.getPendingAnonCode() ?: throw Problem(R.string.error_pass_unpaid)
                val endsAt = activeUntil(code, orElse = R.string.error_pass_unpaid)
                store.saveWsPairing(SkyMuxServer.RELAY, SkyMuxServer.HOST, code)
                store.clearPendingAnonCode()
                AppPrefs(app).passEndsAt = endsAt
            }
            if (quiet && result is State.Failed) State.Idle else result
        }
    }

    fun useServer(context: Context, rawAddress: String, rawCode: String) {
        if (state == State.Working) return
        val app = context.applicationContext
        val code = ServerCode.parse(rawCode)
        if (code is ServerCode.Bundle) return start { saveBundle(app, code.json) }
        if (rawAddress.isBlank()) return fail(R.string.error_no_address)
        val address = ServerAddress.parse(rawAddress) ?: return fail(R.string.error_address)
        when (code) {
            is ServerCode.Digits -> start {
                val (token, path) = claim(address, code.value)
                saveServer(app, address.copy(path = path), token)
            }
            is ServerCode.Token -> start { saveServer(app, address, code.value) }
            ServerCode.Empty -> fail(R.string.error_no_code)
            ServerCode.WrongLength -> fail(R.string.error_code_length)
            ServerCode.BrokenBundle, is ServerCode.Bundle -> fail(R.string.error_bundle)
        }
    }

    /** Goes back to the server used before this one. */
    fun usePrevious(context: Context) {
        if (state == State.Working) return
        val app = context.applicationContext
        start {
            CredentialStore(app).usePrevious()
            // Looked up again if that server takes a pass.
            AppPrefs(app).passEndsAt = 0
        }
    }

    /** Updates when the saved pass ends. Says nothing if it can't. */
    fun refreshPass(context: Context, onDone: () -> Unit) {
        val app = context.applicationContext
        Background.execute {
            try {
                val code = CredentialStore(app).loadConfig()?.authToken?.let(PassCode::parse) ?: return@execute
                AppPrefs(app).passEndsAt = passStatus(code).second
                onDone()
            } catch (e: Exception) {
                AppLogBuffer.log("BOOST", "Pass refresh failed: ${e.javaClass.simpleName}")
            }
        }
    }

    private fun start(work: () -> Unit) = run(during = State.Working) { attempt(work) }

    private fun attempt(work: () -> Unit): State = try {
        work()
        State.Done
    } catch (p: Problem) {
        State.Failed(p.text, p.detail)
    } catch (e: GeneralSecurityException) {
        AppLogBuffer.log("BOOST", "Keystore error: ${e.javaClass.simpleName}")
        State.Failed(R.string.error_storage)
    }

    private fun saveServer(app: Context, address: ServerAddress, token: String) {
        val saved = try {
            CredentialStore.validateRelay(address.relay)
        } catch (_: IllegalArgumentException) {
            throw Problem(R.string.error_address)
        }
        try {
            CredentialStore(app).saveWsPairing(saved, address.host, token)
        } catch (_: IllegalArgumentException) {
            throw Problem(R.string.error_token)
        }
        AppPrefs(app).passEndsAt = 0
    }

    private fun saveBundle(app: Context, bundle: JSONObject) {
        val store = CredentialStore(app)
        try {
            val relay = CredentialStore.validateRelay(bundle.getString("relay"))
            val host = ServerAddress.parse(relay)?.host ?: "localhost"
            val serverName = bundle.optString("server_name").ifBlank { host }
            if (relay.startsWith("wss://", ignoreCase = true)) {
                val pin = bundle.optString("relay_spki_pin_sha256")
                store.saveWsPairing(relay, serverName, bundle.getString("auth_token"), pin.ifBlank { null })
            } else {
                store.saveMtlsPairing(
                    relayRaw = relay,
                    serverNameRaw = serverName,
                    caCertPemRaw = bundle.getString("ca_cert_pem"),
                    clientCertPemRaw = bundle.getString("client_cert_pem"),
                    clientKeyPemRaw = bundle.getString("client_key_pem"),
                )
            }
        } catch (_: JSONException) {
            throw Problem(R.string.error_bundle)
        } catch (_: IllegalArgumentException) {
            throw Problem(R.string.error_bundle)
        }
        AppPrefs(app).passEndsAt = 0
    }

    /** Swaps a one-time code for a token. Returns the token and the relay's path. */
    private fun claim(address: ServerAddress, digits: String): Pair<String, String> {
        val body = JSONObject().put("code", digits).toString()
        val reply = request("https://${address.authority}/pair/claim", address.authority, R.string.error_server_unreachable) {
            requestMethod = "POST"
            doOutput = true
            setRequestProperty("Content-Type", "application/json")
            outputStream.use { it.write(body.toByteArray()) }
        }
        val token = reply.optString("auth_token").ifBlank { throw Problem(R.string.error_server, address.authority) }
        val path = reply.optString("ws_path").takeIf { it.startsWith("/") } ?: "/mux"
        return token to path
    }

    /** When an active pass ends. Fails with the reason for any other pass, [orElse] if it never was one. */
    private fun activeUntil(code: String, orElse: Int): Long {
        val (active, endsAt) = passStatus(code)
        if (!active) throw Problem(if (endsAt > 0) R.string.error_pass_ended else orElse)
        return endsAt
    }

    private fun passStatus(code: String): Pair<Boolean, Long> {
        val reply = request("https://${SkyMuxServer.HOST}/api/billing/status", "SkyMux") {
            setRequestProperty("X-SkyMux-Account", code)
        }
        return reply.optBoolean("active") to reply.optLong("active_until_unix", 0L)
    }

    private fun request(
        url: String,
        server: String,
        unreachable: Int = R.string.error_unreachable,
        configure: HttpURLConnection.() -> Unit,
    ): JSONObject {
        var connection: HttpURLConnection? = null
        try {
            connection = (URL(url).openConnection() as HttpURLConnection).apply {
                connectTimeout = TIMEOUT_MS
                readTimeout = TIMEOUT_MS
                // A cabin sign-in page answers with a redirect, which must not pass for the server.
                instanceFollowRedirects = false
                configure()
            }
            when (val status = connection.responseCode) {
                HttpURLConnection.HTTP_OK -> Unit
                HttpURLConnection.HTTP_UNAUTHORIZED -> {
                    val answer = connection.errorStream?.bufferedReader()?.use { it.readText() }.orEmpty()
                    throw Problem(refusedCodeText(answer), server)
                }
                TOO_MANY_REQUESTS -> throw Problem(R.string.error_too_many)
                in 300..399 -> throw Problem(unreachable, server)
                else -> {
                    AppLogBuffer.log("BOOST", "Server answered $status")
                    throw Problem(R.string.error_server, server)
                }
            }
            return JSONObject(connection.inputStream.bufferedReader().use { it.readText() })
        } catch (e: IOException) {
            AppLogBuffer.log("BOOST", "Request failed: $e")
            throw Problem(unreachable, server)
        } catch (_: JSONException) {
            throw Problem(R.string.error_server, server)
        } finally {
            connection?.disconnect()
        }
    }
}
