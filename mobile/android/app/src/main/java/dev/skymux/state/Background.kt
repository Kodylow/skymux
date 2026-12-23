package dev.skymux.state

import android.os.Handler
import android.os.Looper
import java.util.concurrent.Executor
import java.util.concurrent.Executors

/**
 * Work that must outlive a rotation, such as redeeming a one-time code. The screen on show listens;
 * whichever screen comes next picks up the latest [state].
 */
internal abstract class LongTask<S : Any>(initial: S) {
    protected val main = Handler(Looper.getMainLooper())
    private var screen: Any? = null
    private var listener: ((S) -> Unit)? = null

    /** Only touched on the main thread. */
    var state: S = initial
        private set

    fun listen(on: Any, onChange: (S) -> Unit) {
        screen = on
        listener = onChange
        onChange(state)
    }

    /** Android stops a screen only after the next one has started, which may be listening by now. */
    fun stopListening(on: Any) {
        if (on !== screen) return
        screen = null
        listener = null
    }

    protected fun set(next: S) {
        state = next
        listener?.invoke(next)
    }

    /** Runs [work] away from the main thread, then shows what it returns. */
    protected fun run(during: S, work: () -> S) {
        set(during)
        Background.execute {
            val result = work()
            main.post { set(result) }
        }
    }
}

/** Shared worker threads, so a slow flight lookup never holds up a pass check. */
internal object Background : Executor {
    private val pool = Executors.newCachedThreadPool { task -> Thread(task, "skymux-ui").apply { isDaemon = true } }

    override fun execute(task: Runnable) = pool.execute(task)
}
