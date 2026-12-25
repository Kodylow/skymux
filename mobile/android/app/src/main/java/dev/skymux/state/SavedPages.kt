package dev.skymux.state

import android.content.ContentResolver
import android.content.Context
import android.net.Uri
import android.os.LocaleList
import android.util.AndroidRuntimeException
import android.util.Log
import android.webkit.WebSettings
import android.webkit.WebView
import dev.skymux.R
import dev.skymux.engine.SkyMuxBridge
import java.io.File
import java.io.IOException
import java.util.concurrent.Executors
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicInteger
import org.json.JSONArray
import org.json.JSONException
import org.json.JSONObject

/** A page kept on this phone, so it opens without internet. */
internal data class SavedPage(
    val url: String,
    val title: String,
    val savedAtMs: Long,
    val bytes: Long,
    /** SkyMux added it by itself. */
    val isPacked: Boolean = false,
    /** It didn't open, and SkyMux loaded it afterwards. It leaves after a week. */
    val isKept: Boolean = false,
    /** It came from another device, and the server hasn't confirmed what is in it. */
    val isUnchecked: Boolean = false,
) {
    /** `example.com`, for telling apart pages with the same title. */
    val site: String get() = url.substringAfter("://").substringBefore('/').removePrefix("www.")

    companion object {
        private val PACKED_KINDS = setOf("visited", "linked")

        fun parse(json: String?): List<SavedPage>? = try {
            val list = JSONArray(json ?: "")
            List(list.length()) { list.getJSONObject(it) }.map {
                val url = it.getString("url")
                SavedPage(
                    url,
                    it.optString("title").ifBlank { url },
                    it.optLong("saved_at") * 1000,
                    it.optLong("bytes"),
                    isPacked = it.optString("kind") in PACKED_KINDS,
                    isKept = it.optString("kind") == "kept",
                    isUnchecked = it.optBoolean("is_unchecked"),
                )
            }
        } catch (_: JSONException) {
            null
        }
    }
}

/** What is in a saved page. */
internal data class SavedCopy(val html: String, val savedAtMs: Long, val isUnchecked: Boolean) {
    companion object {
        fun parse(json: String?): SavedCopy? = try {
            JSONObject(json ?: "").run {
                SavedCopy(getString("html"), getLong("saved_at") * 1000, getBoolean("is_unchecked"))
            }
        } catch (_: JSONException) {
            null
        }
    }
}

/** What became of the pages in a file from another device. */
internal data class ReceivedPages(val added: Int, val had: Int, val leftOut: Int) {
    companion object {
        /** Null when the file held no pages. */
        fun parse(json: String?): ReceivedPages? = try {
            JSONObject(json ?: "").run { ReceivedPages(getInt("added"), getInt("had"), getInt("left_out")) }
        } catch (_: JSONException) {
            null
        }
    }
}

/** Why a page was not saved: the `SKYMUX_SAVE_*` values in skymux.h. */
internal enum class SaveProblem(
    val code: Int,
    val text: Int,
    /** The same will happen to every other page. */
    val stopsAll: Boolean = false,
    /** The same link may work a moment later. */
    val canRetry: Boolean = false,
) {
    NEEDS_BOOST(1, R.string.save_needs_boost, stopsAll = true, canRetry = true),
    NOT_AN_ADDRESS(2, R.string.save_not_an_address),
    PRIVATE_ADDRESS(3, R.string.save_private),
    TURNED_OFF(4, R.string.save_turned_off, stopsAll = true),
    ONLY_IN_FULL(5, R.string.save_only_in_full),
    NOT_LOADED(6, R.string.save_not_loaded, canRetry = true),
    FULL(7, R.string.save_full, canRetry = true),
    STORAGE(8, R.string.save_storage, canRetry = true),
    OTHER(-1, R.string.save_other, canRetry = true),
    ;

    companion object {
        /** Null when the page was saved. */
        fun of(code: Int): SaveProblem? = if (code == 0) null else entries.firstOrNull { it.code == code } ?: OTHER
    }
}

/** The pages on this phone, and saving, which goes on while the person looks at something else. */
internal object SavedPages : LongTask<SavedPages.State>(State.Idle) {
    sealed interface State {
        data object Idle : State
        data object Saving : State
        data object Saved : State
        data class NotSaved(val problem: SaveProblem, val link: String) : State
        data class Updating(val done: Int, val total: Int) : State
        data class Updated(val failed: Int, val total: Int) : State
        data object Receiving : State
        data class Received(val pages: ReceivedPages) : State
        data object NotReceived : State
        data object NotSent : State
    }

    /** The server allows one person four pages at a time. One is left for reading. */
    private const val UPDATES_AT_ONCE = 3

    /** What the engine reads at most. */
    private const val MAX_RECEIVED_BYTES = 64L * 1024 * 1024
    private const val SEND_NAME = "Saved pages.skymuxpages"
    private const val SENT_KEPT_MS = 60 * 60 * 1000L

    /** The only folder that res/xml/sent_files.xml lets another app read, and only with permission. */
    private fun sendDir(app: Context) = File(app.cacheDir, "send")

    /** Newest first, or null until they have been read. Only touched on the main thread. */
    var pages: List<SavedPage>? = null
        private set

    /** What SkyMux packs by itself, or null until it has been read. Only touched on the main thread. */
    var packList: PackList? = null
        private set

    val isBusy: Boolean get() = state == State.Saving || state is State.Updating || state == State.Receiving

    /** Looks at the folder only, so the home screen needn't load the engine to know. */
    fun hasAny(context: Context): Boolean {
        // A page that was still being stored when the app was killed leaves a file with another ending.
        val files = File(SkyMuxBridge.savedPagesDir(context)).list().orEmpty()
        return files.any { it.endsWith(".page") }
    }

    fun load(context: Context) {
        val dir = SkyMuxBridge.savedPagesDir(context)
        Background.execute {
            val found = engine(null) { SavedPage.parse(SkyMuxBridge.savedPagesJson(dir)) }.orEmpty()
            val list = engine(null) { PackList.parse(SkyMuxBridge.packJson(dir)) }
            main.post {
                pages = found
                packList = list
                set(state)
            }
        }
    }

    fun save(context: Context, link: String) {
        if (isBusy) return
        val app = context.applicationContext
        run(during = State.Saving) {
            val problem = saveNow(app, link)
            load(app)
            if (problem == null) State.Saved else State.NotSaved(problem, link)
        }
    }

    fun updateAll(context: Context) {
        // Saving a kept page again would make it one that stays.
        val links = pages.orEmpty().filterNot { it.isKept }.map { it.url }
        if (isBusy || links.isEmpty()) return
        val app = context.applicationContext
        val done = AtomicInteger()
        val failed = AtomicInteger()
        val stop = AtomicBoolean()
        set(State.Updating(0, links.size))
        val pool = Executors.newFixedThreadPool(UPDATES_AT_ONCE)
        links.forEach { link ->
            pool.execute {
                val problem = if (stop.get()) SaveProblem.OTHER else saveNow(app, link)
                if (problem != null) failed.incrementAndGet()
                if (problem?.stopsAll == true) stop.set(true)
                val finished = done.incrementAndGet()
                main.post { showProgress(app, finished, failed.get(), links.size) }
            }
        }
        pool.shutdown()
    }

    private fun showProgress(app: Context, finished: Int, failed: Int, total: Int) {
        val now = state as? State.Updating ?: return
        if (finished == total) {
            set(State.Updated(failed, total))
            load(app)
        } else if (finished > now.done) {
            set(State.Updating(finished, total))
        }
    }

    /**
     * Writes [page], or all that the person saved if it is null, to a file for another device, and passes that to
     * [onReady] on the main thread.
     */
    fun send(context: Context, page: SavedPage?, onReady: (File) -> Unit) {
        val app = context.applicationContext
        val dir = SkyMuxBridge.savedPagesDir(app)
        Background.execute {
            // Each file replaces the last one, so what someone read doesn't pile up here.
            val file = File(sendDir(app).apply { mkdirs() }, SEND_NAME)
            val code = engine(-1) { SkyMuxBridge.sendPages(dir, page?.url, file.path) }
            if (code != 0) AppLogBuffer.log("PAGES", "Pages not sent (code $code)")
            main.post { if (code == 0) onReady(file) else set(State.NotSent) }
        }
    }

    /** Deletes what was sent a while ago. Until then, the app that sends it may still be reading. */
    fun forgetSent(context: Context) {
        val file = File(sendDir(context.applicationContext), SEND_NAME)
        Background.execute {
            if (System.currentTimeMillis() - file.lastModified() > SENT_KEPT_MS) file.delete()
        }
    }

    /** Keeps the pages in the file at [uri], which another device sent. */
    fun receive(context: Context, uri: Uri) {
        if (isBusy) return
        val app = context.applicationContext
        val dir = SkyMuxBridge.savedPagesDir(app)
        run(during = State.Receiving) {
            val copy = File(app.cacheDir, "received.skymuxpages")
            val received = try {
                if (copyFrom(app, uri, copy)) engine(null) { SkyMuxBridge.receivePages(dir, copy.path) } else null
            } finally {
                copy.delete()
            }
            load(app)
            ReceivedPages.parse(received)?.let(State::Received) ?: State.NotReceived
        }
    }

    /** The engine reads files, not what another app offers. Returns whether all of it was copied. */
    private fun copyFrom(app: Context, uri: Uri, copy: File): Boolean {
        // Another app must not have SkyMux read SkyMux's own files.
        // An authority may start with a user, as in "0@dev.skymux.sent".
        val owner = uri.authority.orEmpty().substringAfterLast('@')
        if (uri.scheme != ContentResolver.SCHEME_CONTENT || owner.startsWith(app.packageName)) return false
        return try {
            app.contentResolver.openInputStream(uri)?.use { from ->
                copy.outputStream().use { to ->
                    val buffer = ByteArray(64 * 1024)
                    var total = 0L
                    var read = from.read(buffer)
                    while (read >= 0 && total <= MAX_RECEIVED_BYTES) {
                        to.write(buffer, 0, read)
                        total += read
                        read = from.read(buffer)
                    }
                    total <= MAX_RECEIVED_BYTES
                }
            } ?: false
        } catch (e: IOException) {
            Log.w("SkyMux", "Cannot read the file with pages", e)
            false
        } catch (e: SecurityException) {
            Log.w("SkyMux", "May not read the file with pages", e)
            false
        }
    }

    fun remove(context: Context, page: SavedPage) {
        val app = context.applicationContext
        val dir = SkyMuxBridge.savedPagesDir(app)
        Background.execute {
            engine(-1) { SkyMuxBridge.removeSavedPage(dir, page.url) }
            load(app)
        }
    }

    /** Changes what SkyMux packs, then passes the new list to [onChanged] on the main thread. */
    fun choose(context: Context, choices: PackChoices, onChanged: (PackList) -> Unit) =
        changeList(context, choices.toJson(), onChanged)

    /** Loads [link] once there is a connection. */
    fun loadLater(context: Context, link: String, onRefused: () -> Unit = {}, onChanged: (PackList) -> Unit) {
        val refuse = {
            set(State.NotSaved(SaveProblem.PRIVATE_ADDRESS, link))
            onRefused()
        }
        changeList(context, JSONObject().put("later", link).toString(), onChanged, refuse)
    }

    /** Loads [link], which didn't open, once there is a connection. [onKept] gets null if it can't. */
    fun keep(context: Context, link: String, onKept: (LaterPage?, PackList?) -> Unit) {
        val app = context.applicationContext
        val dir = SkyMuxBridge.savedPagesDir(app)
        Background.execute {
            val code = engine(-1) { SkyMuxBridge.packChange(dir, JSONObject().put("keep", link).toString()) }
            val list = readPackListNow(app)
            // The newest is last, in the engine's spelling of the address.
            val page = list?.later?.lastOrNull { it.problem == null }?.takeIf { code == 0 }
            main.post { onKept(page, list) }
            load(app)
        }
    }

    /** The person has seen the kept page at [url]. */
    fun seen(context: Context, url: String) = changeList(context, JSONObject().put("seen", url).toString(), {})

    fun allSeen(context: Context) = changeList(context, "\"all_seen\"", {})

    fun forgetLater(context: Context, page: LaterPage, onChanged: (PackList) -> Unit) =
        changeList(context, JSONObject().put("forget_later", page.url).toString(), onChanged)

    fun packSoon(context: Context, onChanged: (PackList) -> Unit) = changeList(context, "\"pack_soon\"", onChanged)

    fun removePacked(context: Context, onChanged: (PackList) -> Unit) =
        changeList(context, "\"remove_packed\"", onChanged)

    /** Counts a visit to the site of [url], if the person allowed that. The engine keeps only the site. */
    fun noteVisit(context: Context, url: String) {
        val dir = SkyMuxBridge.savedPagesDir(context)
        Background.execute { engine(-1) { SkyMuxBridge.packChange(dir, JSONObject().put("visited", url).toString()) } }
    }

    private fun changeList(
        context: Context,
        change: String,
        onChanged: (PackList) -> Unit,
        onRefused: () -> Unit = {},
    ) {
        val app = context.applicationContext
        val dir = SkyMuxBridge.savedPagesDir(app)
        Background.execute {
            val code = engine(-1) { SkyMuxBridge.packChange(dir, change) }
            if (code != 0) {
                AppLogBuffer.log("PAGES", "The packing list did not change (code $code)")
                main.post(onRefused)
            }
            readPackList(app, onChanged)
            load(app)
        }
    }

    /** Passes the list to [onRead] on the main thread, unless it can't be read. */
    fun readPackList(context: Context, onRead: (PackList) -> Unit) = Background.execute {
        val list = readPackListNow(context) ?: return@execute
        main.post { onRead(list) }
    }

    /** Reads a file, so not for the main thread. */
    fun readPackListNow(context: Context): PackList? {
        val dir = SkyMuxBridge.savedPagesDir(context)
        return engine(null) { PackList.parse(SkyMuxBridge.packJson(dir)) }
    }

    /** Passes the saved page at [url] to [onRead] on the main thread, or null when it is gone. */
    fun readPage(context: Context, url: String, onRead: (SavedCopy?) -> Unit) {
        val dir = SkyMuxBridge.savedPagesDir(context)
        Background.execute {
            val copy = SavedCopy.parse(engine(null) { SkyMuxBridge.savedPageJson(dir, url) })
            main.post { onRead(copy) }
        }
    }

    /** Packs now, which can take minutes. Returns what the engine reports, or null when it did not start. */
    fun pack(context: Context, config: String, isMetered: Boolean): String? =
        SkyMuxBridge.pack(config, browserName(context), LocaleList.getDefault().toLanguageTags(), isMetered)

    /** Tells [onAnswer], on the main thread, whether [link] opens from this phone. */
    fun isSaved(context: Context, link: String, onAnswer: (Boolean) -> Unit) {
        if (!hasAny(context)) return onAnswer(false)
        val dir = SkyMuxBridge.savedPagesDir(context)
        Background.execute {
            val saved = engine(0) { SkyMuxBridge.isPageSaved(dir, link) } == 1
            main.post { onAnswer(saved) }
        }
    }

    /** An old result means nothing to someone who has just opened the screen. */
    fun forgetResult() {
        if (!isBusy) set(State.Idle)
    }

    private fun saveNow(app: Context, link: String): SaveProblem? {
        val code = engine(-1) { SkyMuxBridge.savePage(link, browserName(app), LocaleList.getDefault().toLanguageTags()) }
        // Not the link: what someone reads doesn't belong in a log.
        if (code != 0) AppLogBuffer.log("PAGES", "Page not saved (code $code)")
        return SaveProblem.of(code)
    }

    /** What the phone's browser calls itself, so sites send the page they would send it. */
    private fun browserName(app: Context): String = try {
        WebSettings.getDefaultUserAgent(app).replace("; wv", "").replace("Version/4.0 ", "")
    } catch (e: AndroidRuntimeException) {
        Log.w("SkyMux", "No WebView to ask for a browser name", e)
        ""
    }

    private fun <T> engine(otherwise: T, call: () -> T): T = try {
        call()
    } catch (e: LinkageError) {
        Log.e("SkyMux", "Native engine is missing", e)
        otherwise
    }
}
