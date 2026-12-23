package dev.skymux

import android.content.Intent
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.widget.Button
import android.widget.TextView
import org.json.JSONException
import org.json.JSONObject
import java.io.IOException
import java.net.HttpURLConnection
import java.net.URL
import java.net.URLEncoder

/** Pages the server loads and sends as one small copy. The engine serves them on this phone. */
internal object Express {
    private const val LOCAL = "http://127.0.0.1:8080"
    private const val TIMEOUT_MS = 8_000
    private const val MAX_HEALTH_BYTES = 8_192
    private val LINK = Regex("""https?://\S+""", RegexOption.IGNORE_CASE)

    private val main by lazy { Handler(Looper.getMainLooper()) }

    /** Whether each server allows Express pages. Main thread only. */
    private val allowed = mutableMapOf<String, Boolean>()

    /** The first web address in shared text, which often has a title or a full stop around it. */
    fun linkIn(text: String?): String? = LINK.find(text.orEmpty())?.value?.trimEnd('.', ',', ')', ']', '>', '"', '\'')

    /** Where the browser finds [link] as an Express page, or a box to type an address in. */
    fun address(link: String?): String =
        if (link == null) "$LOCAL/" else "$LOCAL/page?url=${URLEncoder.encode(link, "UTF-8")}"

    fun isAllowed(relay: String?): Boolean = allowed[relay] == true

    /** Asks the server once whether it allows Express pages. A failed request is not an answer. */
    fun askServer(relay: String?, onAnswer: () -> Unit) {
        if (relay == null || relay in allowed || !relay.startsWith("wss://", ignoreCase = true)) return
        val authority = ServerAddress.parse(relay)?.authority ?: return
        Background.execute {
            val answer = parseHealth(load("https://$authority/health")) ?: return@execute
            main.post {
                allowed[relay] = answer
                onAnswer()
            }
        }
    }

    fun parseHealth(json: String?): Boolean? = try {
        JSONObject(json ?: "").optBoolean("express_pages", false)
    } catch (_: JSONException) {
        null
    }

    private fun load(url: String): String? = with(URL(url).openConnection() as HttpURLConnection) {
        connectTimeout = TIMEOUT_MS
        readTimeout = TIMEOUT_MS
        instanceFollowRedirects = false
        try {
            if (responseCode != HttpURLConnection.HTTP_OK) return null
            inputStream.use { input ->
                val bytes = ByteArray(MAX_HEALTH_BYTES)
                var size = 0
                while (size < bytes.size) {
                    val read = input.read(bytes, size, bytes.size - size)
                    if (read < 0) break
                    size += read
                }
                String(bytes, 0, size)
            }
        } catch (_: IOException) {
            null
        } finally {
            disconnect()
        }
    }
}

/**
 * Opens a shared link, or an address box, as an Express page. Other apps can start this screen, but
 * it does nothing they couldn't do by opening the same local address in the browser themselves.
 */
class ExpressActivity : Page() {
    private val main = Handler(Looper.getMainLooper())
    private val poll = Runnable { refresh() }
    private val prefs by lazy { AppPrefs(this) }
    private var link: String? = null
    private var visible = false

    /** Sharing a link is the tap that asks for it, so a page that can open right away does. */
    private var opensByItself = false

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        setPage(R.layout.activity_express, R.string.express)
        link = if (intent.action == Intent.ACTION_SEND) Express.linkIn(intent.getStringExtra(Intent.EXTRA_TEXT)) else null
        opensByItself = savedInstanceState == null && (link != null || intent.action != Intent.ACTION_SEND)
        findViewById<TextView>(R.id.link).setTextOrHide(link)
        onTap(R.id.full_page) {
            link?.let(::openWeb)
            finish()
        }
    }

    override fun onStart() {
        super.onStart()
        visible = true
        refresh()
    }

    override fun onStop() {
        visible = false
        main.removeCallbacks(poll)
        super.onStop()
    }

    private fun refresh() {
        Engine.read { engine ->
            if (!visible || isFinishing) return@read
            render(engine)
            main.removeCallbacks(poll)
            main.postDelayed(poll, REFRESH_MS)
        }
    }

    private fun render(engine: EngineStatus?) {
        val connected = engine != null && !engine.direct && engine.healthy > 0
        if (connected && prefs.expressNoticeAccepted && opensByItself) return openPage()
        opensByItself = opensByItself && connected

        val unreadable = intent.action == Intent.ACTION_SEND && link == null
        findViewById<TextView>(R.id.about).setTextOrHide(
            getString(
                when {
                    !connected -> R.string.express_needs_boost
                    !prefs.expressNoticeAccepted -> R.string.express_notice
                    unreadable -> R.string.express_no_link
                    else -> R.string.express_ready
                },
            ),
        )
        findViewById<TextView>(R.id.full_page).show(link != null)
        val hasServer = CredentialStore(this).hasRelay()
        val go = findViewById<Button>(R.id.go)
        go.setTextOrHide(
            getString(
                when {
                    connected && link == null -> R.string.express_enter_address
                    connected -> R.string.express_open
                    hasServer -> R.string.turn_on_boost
                    else -> R.string.get_boost
                },
            ),
        )
        go.setOnClickListener {
            when {
                connected -> {
                    prefs.expressNoticeAccepted = true
                    openPage()
                }
                hasServer -> {
                    CredentialStore(this).setMode(CredentialStore.MODE_RELAY)
                    startActivity(MainActivity.turnOnIntent(this))
                }
                else -> open(BoostActivity::class.java)
            }
        }
    }

    private fun openPage() {
        openWeb(Express.address(link))
        finish()
    }

    private companion object {
        const val REFRESH_MS = 1_000L
    }
}
