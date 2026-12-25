package dev.skymux.background

import android.content.Context
import android.util.Log
import dev.skymux.engine.SkyMuxBridge
import dev.skymux.state.AppLogBuffer
import dev.skymux.state.LongTask
import dev.skymux.state.PhoneReport
import java.io.File
import java.io.IOException

/** Tries on this very phone what no emulator can show, and puts everything back afterwards. */
internal object PhoneTest : LongTask<PhoneTest.State>(State.Ready), PhoneTestScreen {
    sealed interface State {
        data object Ready : State
        data class Running(val step: PhoneStep) : State
        data class Finished(val report: PhoneReport) : State

        /** The app ended during an earlier test, and this is how far it got. */
        data class Interrupted(val text: String) : State
    }

    private const val FILE = "phone_test.txt"

    @Volatile
    private var wantsStop = false

    @Volatile
    private var wantsSkip = false

    /** The page for the browser, until a screen has opened it. */
    private var page: String? = null

    fun start(context: Context) {
        if (state is State.Running) return
        val app = context.applicationContext
        wantsStop = false
        run(during = State.Running(PhoneStep.WIFI)) {
            try {
                State.Finished(PhoneTestRun(app, this).run())
            } catch (_: PhoneTestScreen.Stopped) {
                State.Ready
            } finally {
                file(app).delete()
            }
        }
    }

    fun stop() {
        wantsStop = true
        SkyMuxBridge.stopFixing()
    }

    fun skip() {
        wantsSkip = true
    }

    /** Shows how far a test got that ended with the app, once. */
    fun findInterrupted(context: Context) {
        if (state != State.Ready) return
        val file = file(context)
        val text = try {
            file.takeIf(File::isFile)?.readText()
        } catch (e: IOException) {
            Log.w("PhoneTest", "The last report can't be read", e)
            null
        }
        file.delete()
        if (!text.isNullOrBlank()) set(State.Interrupted(text))
    }

    fun forget() {
        if (state !is State.Running) set(State.Ready)
    }

    /** The page to open now, given out once so that a rotation doesn't open it again. */
    fun takePage(): String? = page.also { page = null }

    // --- For the test itself, on its own thread ---

    override fun ask(step: PhoneStep, url: String?) {
        wantsSkip = false
        main.post {
            page = url
            set(State.Running(step))
        }
    }

    override fun keep(context: Context, report: PhoneReport) = try {
        file(context).writeText(report.text())
    } catch (e: IOException) {
        AppLogBuffer.log("PHONE", "The results so far can't be saved: ${e.javaClass.simpleName}")
    }

    override fun waitFor(ms: Long, canSkip: Boolean, done: () -> Boolean): Boolean {
        val until = System.nanoTime() + ms * 1_000_000
        while (true) {
            if (wantsStop) throw PhoneTestScreen.Stopped()
            if (done()) return true
            if (canSkip && wantsSkip || System.nanoTime() > until) return false
            Thread.sleep(POLL_MS)
        }
    }

    private fun file(context: Context) = File(context.noBackupFilesDir, FILE)

    private const val POLL_MS = 100L
}
