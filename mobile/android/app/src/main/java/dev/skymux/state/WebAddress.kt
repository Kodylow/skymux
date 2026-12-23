package dev.skymux.state

import java.net.URLEncoder

/** What a person types in the address box. */
internal object WebAddress {
    private val SCHEME = Regex("^https?://", RegexOption.IGNORE_CASE)
    private val HOST = Regex(
        """^(?:[^\s/?#:@\\]+\.\p{L}[\p{L}\p{N}-]+|\d{1,3}(?:\.\d{1,3}){3})\.?(?::\d{1,5})?(?:[/?#]\S*)?$""",
    )

    /** The https page to open for [text], which is a search when it isn't an address. */
    fun parse(text: String): String? {
        val typed = text.trim()
        if (typed.isEmpty()) return null
        val rest = typed.replaceFirst(SCHEME, "")
        return if (HOST.matches(rest)) "https://$rest" else SEARCH + URLEncoder.encode(typed, "UTF-8")
    }

    private const val SEARCH = "https://duckduckgo.com/?q="
}
