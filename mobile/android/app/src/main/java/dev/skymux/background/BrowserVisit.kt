package dev.skymux.background

import dev.skymux.state.Background
import java.io.BufferedInputStream
import java.io.IOException
import java.io.InputStream
import java.net.InetAddress
import java.net.ServerSocket
import java.net.Socket
import java.net.SocketException
import java.security.SecureRandom
import org.json.JSONException
import org.json.JSONObject

/**
 * Has the phone's browser load pages through SkyMux and tell how it went. SkyMux itself is outside its
 * own VPN, so only another app can show that the VPN works. The browser opens [url], a page that this
 * class serves on the phone alone, and that page does the loading.
 */
internal class BrowserVisit(private val page: ByteArray) : AutoCloseable {
    /** What the browser loaded, in milliseconds. Null means that it didn't load. */
    data class Result(val proxyMs: Long?, val packetsMs: Long?, val callMs: Long?, val chrome: Long?)

    private val server = ServerSocket(0, BACKLOG, InetAddress.getByAddress(byteArrayOf(127, 0, 0, 1)))

    /** Other apps can reach this server too, but can't guess the address. */
    private val path = "/" + ByteArray(16).also(SecureRandom()::nextBytes).joinToString("") { "%02x".format(it) }

    val url = "http://127.0.0.1:${server.localPort}$path"

    @Volatile
    var wasOpened = false
        private set

    @Volatile
    var result: Result? = null
        private set

    init {
        Background.execute(::serve)
    }

    override fun close() = server.close()

    private fun serve() {
        while (true) {
            val client = try {
                server.accept()
            } catch (_: SocketException) {
                return // Closed.
            }
            // Browsers open spare connections, which must not hold up the real one.
            Background.execute {
                try {
                    client.use(::answer)
                } catch (_: IOException) {
                    // The browser asks again if it still wants the page.
                }
            }
        }
    }

    private fun answer(client: Socket) {
        client.soTimeout = TIMEOUT_MS
        val input = BufferedInputStream(client.getInputStream())
        val request = input.line() ?: return
        var length = 0
        var chrome: Long? = null
        for (count in 0..MAX_HEADERS) {
            val header = input.line() ?: return
            if (header.isEmpty()) break
            if (count == MAX_HEADERS) return
            val value = header.substringAfter(':').trim()
            when (header.substringBefore(':').lowercase()) {
                "content-length" -> length = value.toIntOrNull() ?: return
                "user-agent" -> chrome = CHROME.find(value)?.groupValues?.get(1)?.toLongOrNull()
            }
        }
        when (request.substringBeforeLast(' ')) {
            "GET $path" -> {
                wasOpened = true
                client.reply("200 OK", page)
            }
            "POST $path" -> {
                if (length !in 1..MAX_BODY) return
                val body = ByteArray(length)
                var read = 0
                while (read < length) {
                    val more = input.read(body, read, length - read)
                    if (more < 0) return
                    read += more
                }
                val answer = parse(String(body), chrome) ?: return
                client.reply("204 No Content", ByteArray(0))
                // Last, because this ends the visit.
                result = answer
            }
            else -> client.reply("404 Not Found", ByteArray(0))
        }
    }

    private fun Socket.reply(status: String, body: ByteArray) = getOutputStream().run {
        val head = "HTTP/1.1 $status\r\nContent-Type: text/html; charset=utf-8\r\nCache-Control: no-store\r\n" +
            (if (status.startsWith("204")) "" else "Content-Length: ${body.size}\r\n") + "Connection: close\r\n\r\n"
        write(head.toByteArray() + body)
        flush()
    }

    companion object {
        private const val BACKLOG = 16
        private const val TIMEOUT_MS = 10_000
        private const val MAX_LINE = 4096
        private const val MAX_HEADERS = 64
        private const val MAX_BODY = 1024
        private val CHROME = Regex("""Chrome/(\d{1,4})\.""")

        internal fun parse(json: String, chrome: Long?): Result? = try {
            val said = JSONObject(json)
            fun ms(name: String) = if (said.isNull(name)) null else said.getLong(name)
            Result(ms("proxy_ms"), ms("packets_ms"), ms("call_ms"), chrome)
        } catch (_: JSONException) {
            null
        }

        private fun InputStream.line(): String? {
            val line = StringBuilder()
            while (line.length < MAX_LINE) {
                when (val next = read()) {
                    -1 -> return null
                    '\n'.code -> return line.toString().trimEnd('\r')
                    else -> line.append(next.toChar())
                }
            }
            return null
        }
    }
}
