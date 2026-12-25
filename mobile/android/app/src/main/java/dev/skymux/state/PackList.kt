package dev.skymux.state

import org.json.JSONException
import org.json.JSONObject

/** What SkyMux may pack for a flight by itself. Everything is off until the person turns it on. */
internal data class PackChoices(
    val isOn: Boolean = false,
    val links: Boolean = false,
    val sites: Boolean = false,
    val mobileData: Boolean = false,
    /** For pages that didn't open and were kept. Counts even while [isOn] is false. */
    val keptOnMobileData: Boolean = false,
) {
    fun toJson(): String = JSONObject().put(
        "choices",
        JSONObject().put("is_on", isOn).put("links", links).put("sites", sites).put("mobile_data", mobileData)
            .put("kept_on_mobile_data", keptOnMobileData),
    ).toString()
}

/** A page to load once there is a connection. [problem] says why SkyMux stopped trying. */
internal data class LaterPage(
    val url: String,
    val problem: String?,
    /** It didn't open for lack of a connection, and SkyMux says when it is here. */
    val isKept: Boolean = false,
)

/** A kept page that has loaded and that the person hasn't seen yet. */
internal data class ArrivedPage(val url: String, val title: String)

/** What `skymux_pack_json` in skymux.h reports. */
internal data class PackList(
    val choices: PackChoices,
    val later: List<LaterPage>,
    val arrived: List<ArrivedPage>,
    val packedAtMs: Long,
    val problem: String?,
    val bytes: Long,
) {
    val hasWork: Boolean get() = choices.isOn || later.any { it.problem == null }
    val hasKept: Boolean get() = later.any { it.isKept && it.problem == null }

    fun canLoadKept(isMetered: Boolean): Boolean = hasKept && (!isMetered || choices.keptOnMobileData)

    /** Whether a page waits that may load on a network of this kind. */
    fun canLoad(isMetered: Boolean): Boolean = later.any {
        it.problem == null && (!isMetered || if (it.isKept) choices.keptOnMobileData else choices.mobileData)
    }

    companion object {
        fun parse(json: String?): PackList? = try {
            val list = JSONObject(json ?: "")
            val later = list.getJSONArray("later")
            val arrived = list.getJSONArray("arrived")
            PackList(
                PackChoices(
                    isOn = list.getBoolean("is_on"),
                    links = list.getBoolean("links"),
                    sites = list.getBoolean("sites"),
                    mobileData = list.getBoolean("mobile_data"),
                    keptOnMobileData = list.getBoolean("kept_on_mobile_data"),
                ),
                List(later.length()) { later.getJSONObject(it) }.map {
                    LaterPage(it.getString("url"), it.text("problem"), it.getBoolean("is_kept"))
                },
                List(arrived.length()) { arrived.getJSONObject(it) }.map {
                    ArrivedPage(it.getString("url"), it.getString("title"))
                },
                list.getLong("packed_at") * 1000,
                list.text("problem"),
                list.getLong("bytes"),
            )
        } catch (_: JSONException) {
            null
        }

        /** Android's `optString` turns null into the word "null". */
        private fun JSONObject.text(name: String): String? = if (isNull(name)) null else getString(name)
    }
}
