package dev.skymux.state

import android.content.Context
import android.net.VpnService
import android.os.Build
import dev.skymux.engine.SkyMuxBridge
import dev.skymux.flight.FlightContext
import java.io.File
import java.io.PrintWriter
import java.io.StringWriter
import java.text.SimpleDateFormat
import java.util.ArrayDeque
import java.util.Date
import java.util.Locale
import java.util.TimeZone
import kotlin.concurrent.thread
import org.json.JSONArray
import org.json.JSONObject

/**
 * In-memory ring buffer + crash catcher + strict PII redactor for Shake-to-Report debugging.
 *
 * Strips relay tokens, pass codes, private keys, relay hostnames, IP addresses (except
 * loopback/VPN local), and emails before anything is displayed or sent to the relay's `/debug/report` inbox.
 */
object AppLogBuffer {
    private const val MAX_LINES = 200
    private const val CRASH_FILE = "last_crash.txt"

    private val lock = Any()
    private val lines = ArrayDeque<String>(MAX_LINES)
    @Volatile
    private var crashInstalled = false

    private fun utcTimestamp(): String {
        val fmt = SimpleDateFormat("HH:mm:ss.SSS", Locale.US)
        fmt.timeZone = TimeZone.getTimeZone("UTC")
        return fmt.format(Date())
    }

    fun log(tag: String, message: String) {
        val entry = "${utcTimestamp()} [$tag] ${redactSensitive(message)}"
        synchronized(lock) {
            if (lines.size >= MAX_LINES) {
                lines.removeFirst()
            }
            lines.addLast(entry)
        }
    }

    fun recentLines(limit: Int = 80): List<String> = synchronized(lock) {
        val all = lines.toList()
        if (all.size <= limit) all else all.takeLast(limit)
    }

    fun installCrashHandler(context: Context) {
        if (crashInstalled) return
        crashInstalled = true
        val appCtx = context.applicationContext
        val previous = Thread.getDefaultUncaughtExceptionHandler()
        Thread.setDefaultUncaughtExceptionHandler { thread, throwable ->
            try {
                val sw = StringWriter()
                throwable.printStackTrace(PrintWriter(sw))
                val trace = redactSensitive(sw.toString()).take(6000)
                val content = "UTC=${utcTimestamp()} thread=${thread.name}\n$trace"
                File(appCtx.filesDir, CRASH_FILE).writeText(content)
            } catch (_: Throwable) {
            }
            previous?.uncaughtException(thread, throwable)
        }
    }

    fun readLastCrash(context: Context): String? = try {
        val f = File(context.applicationContext.filesDir, CRASH_FILE)
        if (f.isFile && f.length() > 0L) f.readText().take(4000) else null
    } catch (_: Throwable) {
        null
    }

    fun clearLastCrash(context: Context) {
        try {
            File(context.applicationContext.filesDir, CRASH_FILE).delete()
        } catch (_: Throwable) {
        }
    }

    private fun captureProcessLogcat(): List<String> {
        return try {
            val proc = ProcessBuilder("logcat", "-d", "-t", "60", "-v", "time")
                .redirectErrorStream(true)
                .start()
            val out = proc.inputStream.bufferedReader(Charsets.UTF_8).use { it.readLines() }
            proc.destroy()
            out.filter { line ->
                line.contains("skymux", ignoreCase = true) ||
                    line.contains("AndroidRuntime", ignoreCase = true) ||
                    line.contains("UnsatisfiedLink", ignoreCase = true) ||
                    line.contains("dlopen", ignoreCase = true) ||
                    line.contains("VpnService", ignoreCase = true) ||
                    line.contains(" E/", ignoreCase = false) ||
                    line.contains(" F/", ignoreCase = false)
            }.takeLast(40).map { redactSensitive(it).take(240) }
        } catch (_: Throwable) {
            emptyList()
        }
    }

    fun redactSensitive(input: String): String {
        var s = input
        // Redact PEM private keys
        s = s.replace(
            Regex("-----BEGIN [A-Z ]*PRIVATE KEY-----[\\s\\S]*?(-----END [A-Z ]*PRIVATE KEY-----|$)"),
            "[REDACTED_KEY]",
        )
        // Redact per-device relay tokens and paid pass codes: both are credentials
        s = s.replace(Regex("(?i)skd1\\.[0-9a-f]+(\\.[0-9a-f]+)?"), "[REDACTED_TOKEN]")
        s = s.replace(Regex("(?i)SKYMUX-[0-9A-F]{4}(-[0-9A-F]{1,4})+"), "[REDACTED_PASS]")
        // Redact Bearer tokens
        s = s.replace(Regex("(?i)Bearer\\s+[A-Za-z0-9._\\-+/=]{8,}"), "Bearer [REDACTED]")
        // Redact auth_token JSON fields
        s = s.replace(Regex("(?i)\"auth_token\"\\s*:\\s*\"[^\"]+\""), "\"auth_token\":\"[REDACTED]\"")
        // Redact 32+ char hex/token strings
        s = s.replace(Regex("\\b[0-9a-fA-F]{32,}\\b"), "[REDACTED_HEX]")
        // Redact emails
        s = s.replace(Regex("[A-Za-z0-9._%+\\-]+@[A-Za-z0-9.\\-]+\\.[A-Za-z]{2,}"), "[REDACTED_EMAIL]")
        // Redact hostnames in URLs and in DNS errors: they identify a self-hosted relay
        s = s.replace(Regex("(?i)\\b(wss?|https?)://[^\\s\"'/?#]+"), "$1://[REDACTED_HOST]")
        s = s.replace(Regex("(?i)resolve host \"[^\"]+\""), "resolve host \"[REDACTED_HOST]\"")
        // Redact non-loopback IPv6 addresses. Clock times also use colons but have only two.
        s = s.replace(Regex("(?i)(?<![0-9a-z:])[0-9a-f:]*:[0-9a-f:]*:[0-9a-f:]*(?![0-9a-z])")) { m ->
            val text = m.value
            val looksLikeIpv6 = text.contains("::") || text.count { it == ':' } == 7
            if (looksLikeIpv6 && text != "::1" && text != "::") "[REDACTED_IP]" else text
        }
        // Redact non-loopback IPv4 addresses
        s = s.replace(Regex("\\b(\\d{1,3}\\.\\d{1,3}\\.\\d{1,3}\\.\\d{1,3})\\b")) { m ->
            val ip = m.value
            if (ip == "127.0.0.1" || ip == "10.88.0.2" || ip == "0.0.0.0") ip else "[REDACTED_IP]"
        }
        return s
    }

    fun collectAnonymizedReport(
        context: Context,
        appVersion: String,
        mode: String,
        hasRelay: Boolean,
        vpnState: String,
        lastError: String?,
        flightContext: FlightContext?,
        userNote: String?,
    ): JSONObject {
        val ffiStatus = try {
            SkyMuxBridge.statusJson()?.let { raw ->
                JSONObject(redactSensitive(raw)).apply { remove("relay_addr") }
            }
        } catch (t: Throwable) {
            JSONObject().put("bridge_error", redactSensitive(t.toString()))
        }
        val ffiErr = try {
            SkyMuxBridge.lastError()?.let { redactSensitive(it) }
        } catch (t: Throwable) {
            redactSensitive("SkyMuxBridge.lastError threw: ${t.javaClass.simpleName}: ${t.message}")
        }

        val appLogs = JSONArray()
        recentLines(80).forEach { appLogs.put(it) }

        val logcatLines = JSONArray()
        captureProcessLogcat().forEach { logcatLines.put(it) }

        return JSONObject().apply {
            put("schema", "skymux-bug-report-v1")
            put("app_version", appVersion)
            put("device", "${Build.MANUFACTURER} ${Build.MODEL}")
            put("android_sdk", Build.VERSION.SDK_INT)
            put("android_release", Build.VERSION.RELEASE ?: "unknown")
            put("abis", JSONArray(Build.SUPPORTED_ABIS.toList()))
            put("mode", mode)
            put("has_relay", hasRelay)
            put("vpn_state", vpnState)
            put("last_error", lastError?.let { redactSensitive(it) } ?: JSONObject.NULL)
            put("ffi_last_error", ffiErr ?: JSONObject.NULL)
            put("ffi_status", ffiStatus ?: JSONObject.NULL)
            put("flight_context", flightContext?.toAnonymousJson() ?: JSONObject.NULL)
            put("user_note", userNote?.trim()?.takeIf { it.isNotEmpty() }?.let { redactSensitive(it).take(500) } ?: JSONObject.NULL)
            put("last_crash", readLastCrash(context) ?: JSONObject.NULL)
            put("app_logs", appLogs)
            put("logcat_tail", logcatLines)
        }
    }
}
