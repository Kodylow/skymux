package dev.skymux.state

import java.net.URI
import java.net.URISyntaxException
import java.net.URLDecoder

/** Rules for pages that didn't open, and for the links on saved pages. */
internal object KeptPages {
    /** What the browser last set out to load. */
    data class Request(val url: String, val method: String)

    /** Where a saved page seems to be. It can't exist on the internet. */
    const val SAVED_BASE = "https://saved.invalid/"

    /**
     * Whether loading [failed] again does no more than show a page. Anything sent with a form's POST
     * is out, and so is an address that the browser was only sent on to, which may be the end of one.
     */
    fun canRepeat(failed: String, last: Request?): Boolean = last != null && last.method == "GET" &&
        failed.startsWith("https://") && ReadAhead.withoutHash(failed) == ReadAhead.withoutHash(last.url)

    /**
     * What to show of a saved page. The rules come before anything the page says, so nothing in it can lift
     * them. A copy that nobody has checked could hold a false sign-in page, so its forms send nothing.
     */
    fun content(copy: SavedCopy): String {
        val forms = if (copy.isUnchecked) "'none'" else SAVED_BASE
        return "<!doctype html><meta http-equiv=\"Content-Security-Policy\" content=\"default-src 'none'; " +
            "img-src data:; style-src 'unsafe-inline'; base-uri 'none'; form-action $forms\">" + copy.html
    }

    /** The web address behind a link or search form of a saved page, or null when it leads nowhere. */
    fun target(link: String): String? {
        if (!link.startsWith(SAVED_BASE)) return link.takeIf { it.startsWith("https://") || it.startsWith("http://") }
        val uri = parse(link) ?: return null
        val fields = uri.rawQuery.orEmpty().split('&').map { it.substringBefore('=') to it.substringAfter('=', "") }
        val (name, value) = fields.first()
        val url = if (name == "url") decode(value)?.takeIf { target(it) == it } else null
        return when (uri.path) {
            "/page" -> url
            // The form's own fields replace the query, as in any browser.
            "/find" -> url?.let {
                it.substringBefore('#').substringBefore('?') + fields.drop(1).joinToString("&", "?") { (n, v) -> "$n=$v" }
            }
            else -> null
        }
    }

    private fun parse(url: String): URI? = try {
        URI(url)
    } catch (_: URISyntaxException) {
        null
    }

    private fun decode(value: String): String? = try {
        URLDecoder.decode(value, "UTF-8")
    } catch (_: IllegalArgumentException) {
        null
    }
}
