package dev.skymux.flight

import dev.skymux.R
import java.time.YearMonth

/** How likely a plane of this airline is to have Wi-Fi, and how good it may be. */
internal enum class WifiKind(val title: Int, val advice: Int) {
    EVERY_PLANE(R.string.wifi_every_plane, R.string.wifi_advice_drops),
    MOST_PLANES(R.string.wifi_most_planes, R.string.wifi_advice_drops),

    /** Part of the fleet has a newer, faster system. */
    SOME_FAST(R.string.wifi_some_fast, R.string.wifi_advice_some_fast),
    DEPENDS(R.string.wifi_depends, R.string.wifi_advice_drops),
    NONE(R.string.wifi_none, R.string.wifi_advice_none),
}

/** Who pays. Texts that name a loyalty program take its name. */
internal enum class WifiPrice(val text: Int) {
    EVERYONE(R.string.wifi_free),
    EVERYONE_ON_FAST(R.string.wifi_free_on_fast),
    MEMBERS(R.string.wifi_free_members),
    MEMBERS_ON_FAST(R.string.wifi_free_members_on_fast),
    SOME_PEOPLE(R.string.wifi_free_some),
    PAID(R.string.wifi_paid),
}

/**
 * What an airline's Wi-Fi is like, from one public page. Everything shown comes from [source] as it
 * read in [checked]. Leave an airline out rather than guess: the app then says that it doesn't know.
 */
internal data class AirlineWifi(
    val name: String,
    /** Airline codes as printed on tickets, such as "DL" and "DAL". */
    val codes: List<String>,
    val kind: WifiKind,
    val price: WifiPrice?,
    val note: Int,
    val source: String,
    val checked: YearMonth,
    val program: String? = null,
) {
    /** `delta.com`, to show where this comes from. */
    val sourceSite: String get() = source.substringAfter("://").substringBefore('/').removePrefix("www.")

    /** Airlines are changing their Wi-Fi quickly, so old facts are shown with a warning. */
    fun isOld(now: YearMonth): Boolean = checked.plusMonths(MONTHS_CURRENT) < now

    private companion object {
        const val MONTHS_CURRENT = 6L
    }
}
