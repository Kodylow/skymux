package dev.skymux.state

import org.json.JSONException
import org.json.JSONObject

/** What SkyMux may pack for a flight by itself. Everything is off until the person turns it on. */
internal data class PackChoices(
    val isOn: Boolean = false,
    val links: Boolean = false,
    val sites: Boolean = false,
    val mobileData: Boolean = false,
) {
    fun toJson(): String = JSONObject().put(
        "choices",
        JSONObject().put("is_on", isOn).put("links", links).put("sites", sites).put("mobile_data", mobileData),
    ).toString()
}

/** A page to load once there is a connection. [problem] says why SkyMux stopped trying. */
internal data class LaterPage(val url: String, val problem: String?)

/** What `skymux_pack_json` in skymux.h reports. */
internal data class PackList(
    val choices: PackChoices,
    val later: List<LaterPage>,
    val packedAtMs: Long,
    val problem: String?,
    val bytes: Long,
) {
    val hasWork: Boolean get() = choices.isOn || later.any { it.problem == null }

    companion object {
        fun parse(json: String?): PackList? = try {
            val list = JSONObject(json ?: "")
            val later = list.getJSONArray("later")
            PackList(
                PackChoices(
                    isOn = list.getBoolean("is_on"),
                    links = list.getBoolean("links"),
                    sites = list.getBoolean("sites"),
                    mobileData = list.getBoolean("mobile_data"),
                ),
                List(later.length()) { later.getJSONObject(it) }.map { LaterPage(it.getString("url"), it.text("problem")) },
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
