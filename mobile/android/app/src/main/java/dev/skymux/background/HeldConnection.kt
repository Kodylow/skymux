package dev.skymux.background

import java.io.IOException
import java.io.InputStream
import java.net.InetSocketAddress
import java.net.Socket
import javax.net.ssl.SSLSocket
import javax.net.ssl.SSLSocketFactory

/**
 * One connection through SkyMux that stays open, like that of a chat or a download. Whether it still
 * answers after the phone has moved to another network shows if apps notice the move.
 */
internal class HeldConnection private constructor(private val socket: SSLSocket) : AutoCloseable {
    /** Loads a small page over the same connection. False once it is broken. */
    fun answers(): Boolean = try {
        socket.outputStream.write("GET /generate_204 HTTP/1.1\r\nHost: $SITE\r\n\r\n".toByteArray())
        socket.outputStream.flush()
        socket.inputStream.readHead().startsWith("HTTP/1.1 204")
    } catch (_: IOException) {
        false
    }

    override fun close() = try {
        socket.close()
    } catch (_: IOException) {
        // Broken already.
    }

    companion object {
        private const val SITE = "www.google.com"
        private const val TIMEOUT_MS = 20_000
        private const val MAX_HEAD = 16_384

        /** Null if it can't be opened. */
        fun open(): HeldConnection? {
            val plain = Socket()
            return try {
                plain.connect(InetSocketAddress("127.0.0.1", 8080), TIMEOUT_MS)
                plain.soTimeout = TIMEOUT_MS
                plain.outputStream.write("CONNECT $SITE:443 HTTP/1.1\r\nHost: $SITE:443\r\n\r\n".toByteArray())
                if (" 200" !in plain.inputStream.readHead().lineSequence().first()) throw IOException("refused")
                val secure = (SSLSocketFactory.getDefault() as SSLSocketFactory)
                    .createSocket(plain, SITE, 443, true) as SSLSocket
                secure.sslParameters = secure.sslParameters.apply { endpointIdentificationAlgorithm = "HTTPS" }
                secure.startHandshake()
                HeldConnection(secure)
            } catch (_: IOException) {
                plain.close()
                null
            }
        }

        private fun InputStream.readHead(): String {
            val head = StringBuilder()
            while (!head.endsWith("\r\n\r\n")) {
                val next = read()
                if (next < 0 || head.length > MAX_HEAD) throw IOException("no whole answer")
                head.append(next.toChar())
            }
            return head.toString()
        }
    }
}
