package dev.skymux.flight

import dev.skymux.R
import java.time.YearMonth

private val OCTOBER = YearMonth.of(2026, 10)
private val DECEMBER = YearMonth.of(2026, 12)

/** By name. Each entry was read from its source, not remembered. Update `checked` only after reading that page again. */
internal val AIRLINES: List<AirlineWifi> = listOf(
    AirlineWifi(
        "Aer Lingus", listOf("EI", "EIN"), WifiKind.SOME_FAST, WifiPrice.EVERYONE_ON_FAST, R.string.airline_aer_lingus,
        "https://www.breakingtravelnews.com/news/article/aer-lingus-brings-ultra-fast-free-wi-fi-powered-by-starlink-to-european-fli/",
        checked = DECEMBER,
    ),
    AirlineWifi(
        "Air Canada", listOf("AC", "ACA"), WifiKind.MOST_PLANES, WifiPrice.MEMBERS, R.string.airline_air_canada,
        "https://www.aircanada.com/ca/en/aco/home/fly/onboard/in-flight-entertainment-and-connectivity.html",
        checked = DECEMBER,
        program = "Aeroplan",
    ),
    AirlineWifi(
        "Air France", listOf("AF", "AFR"), WifiKind.SOME_FAST, WifiPrice.MEMBERS_ON_FAST, R.string.airline_air_france,
        "https://onemileatatime.com/news/air-france-free-starlink-wi-fi/",
        checked = DECEMBER,
        program = "Flying Blue",
    ),
    AirlineWifi(
        "Alaska Airlines", listOf("AS", "ASA"), WifiKind.SOME_FAST, WifiPrice.MEMBERS_ON_FAST, R.string.airline_alaska_airlines,
        "https://news.alaskaair.com/alaska-airlines-wifi-connectivity/",
        checked = DECEMBER,
        program = "Atmos Rewards",
    ),
    AirlineWifi(
        "Allegiant", listOf("G4", "AAY"), WifiKind.NONE, null, R.string.airline_allegiant,
        "https://aerocorner.com/news/allegiant-sun-country-amazon-leo-free-wifi-2028/",
        checked = DECEMBER,
    ),
    AirlineWifi(
        "American Airlines", listOf("AA", "AAL"), WifiKind.MOST_PLANES, WifiPrice.MEMBERS, R.string.airline_american_airlines,
        "https://www.aa.com/i18n/travel-info/experience/entertainment/wi-fi-and-connectivity.html",
        checked = DECEMBER,
        program = "AAdvantage",
    ),
    AirlineWifi(
        "ANA", listOf("NH", "ANA"), WifiKind.DEPENDS, WifiPrice.SOME_PEOPLE, R.string.airline_ana,
        "https://ana.co.jp/en/jp/international/departure/inflight/wifi",
        checked = DECEMBER,
    ),
    AirlineWifi(
        "Avelo", listOf("XP", "VXP"), WifiKind.NONE, null, R.string.airline_avelo,
        "https://thepointsguy.com/news/allegiant-air-inflight-wifi-amazon-leo",
        checked = DECEMBER,
    ),
    AirlineWifi(
        "Breeze Airways", listOf("MX", "MXY"), WifiKind.DEPENDS, WifiPrice.SOME_PEOPLE, R.string.airline_breeze_airways,
        "https://www.flybreeze.com/shopping/en-us/breeze-air-a",
        checked = DECEMBER,
    ),
    AirlineWifi(
        "British Airways", listOf("BA", "BAW"), WifiKind.SOME_FAST, WifiPrice.EVERYONE_ON_FAST, R.string.airline_british_airways,
        "https://www.paddleyourownkanoo.com/2026/12/12/british-airways-has-now-installed-superfast-starlink-wi-fi-on-its-entire-boeing-787-8-dreamliner-fleet/",
        checked = DECEMBER,
    ),
    AirlineWifi(
        "Cathay Pacific", listOf("CX", "CPA"), WifiKind.EVERY_PLANE, WifiPrice.PAID, R.string.airline_cathay_pacific,
        "https://onemileatatime.com/news/cathay-pacific-wi-fi/",
        checked = DECEMBER,
    ),
    AirlineWifi(
        "Delta", listOf("DL", "DAL"), WifiKind.MOST_PLANES, WifiPrice.MEMBERS, R.string.airline_delta,
        "https://www.delta.com/us/en/onboard/inflight-entertainment/onboard-wifi",
        checked = DECEMBER,
        program = "SkyMiles",
    ),
    AirlineWifi(
        "easyJet", listOf("U2", "EZY", "EJU", "EZS"), WifiKind.NONE, null, R.string.airline_easyjet,
        "https://onemileatatime.com/news/easyjet-free-starlink-wi-fi/",
        checked = DECEMBER,
    ),
    AirlineWifi(
        "Emirates", listOf("EK", "UAE"), WifiKind.SOME_FAST, WifiPrice.EVERYONE_ON_FAST, R.string.airline_emirates,
        "https://onemileatatime.com/news/emirates-free-starlink-wi-fi/",
        checked = DECEMBER,
    ),
    AirlineWifi(
        "Etihad", listOf("EY", "ETD"), WifiKind.DEPENDS, WifiPrice.SOME_PEOPLE, R.string.airline_etihad,
        "https://www.etihad.com/en-us/fly-etihad/onboard-wifi",
        checked = DECEMBER,
    ),
    AirlineWifi(
        "Finnair", listOf("AY", "FIN"), WifiKind.DEPENDS, WifiPrice.SOME_PEOPLE, R.string.airline_finnair,
        "https://www.finnair.com/en/in-flight-entertainment-and-wi-fi/wi-fi",
        checked = DECEMBER,
    ),
    AirlineWifi(
        "Frontier", listOf("F9", "FFT"), WifiKind.NONE, null, R.string.airline_frontier,
        "https://thepointsguy.com/news/frontier-airlines-starlink-wifi/",
        checked = DECEMBER,
    ),
    AirlineWifi(
        "Hawaiian Airlines", listOf("HA", "HAL"), WifiKind.SOME_FAST, WifiPrice.MEMBERS_ON_FAST, R.string.airline_hawaiian_airlines,
        "https://news.alaskaair.com/alaska-airlines-wifi-connectivity/",
        checked = DECEMBER,
        program = "Atmos Rewards",
    ),
    AirlineWifi(
        "Iberia", listOf("IB", "IBE"), WifiKind.SOME_FAST, WifiPrice.EVERYONE_ON_FAST, R.string.airline_iberia,
        "https://www.rustourismnews.com/2026/12/05/iberia-introduces-free-500-mbps-starlink-wi-fi-on-european-flights/",
        checked = DECEMBER,
    ),
    AirlineWifi(
        "Japan Airlines", listOf("JL", "JAL"), WifiKind.DEPENDS, WifiPrice.SOME_PEOPLE, R.string.airline_japan_airlines,
        "https://www.jal.co.jp/en-ch/jal-experience/wifi.html",
        checked = OCTOBER,
    ),
    AirlineWifi(
        "JetBlue", listOf("B6", "JBU"), WifiKind.EVERY_PLANE, WifiPrice.EVERYONE, R.string.airline_jetblue,
        "https://www.jetblue.com/flying-with-us",
        checked = OCTOBER,
    ),
    AirlineWifi(
        "KLM", listOf("KL", "KLM"), WifiKind.DEPENDS, WifiPrice.SOME_PEOPLE, R.string.airline_klm,
        "https://onemileatatime.com/news/klm-free-starlink-wi-fi/",
        checked = DECEMBER,
    ),
    AirlineWifi(
        "Korean Air", listOf("KE", "KAL"), WifiKind.SOME_FAST, WifiPrice.EVERYONE_ON_FAST, R.string.airline_korean_air,
        "https://www.futuretravelexperience.com/2026/09/korean-air-launches-starlink-wifi-with-fleet-wide-expansion-planned-in-2027/",
        checked = DECEMBER,
    ),
    AirlineWifi(
        "Lufthansa", listOf("LH", "DLH"), WifiKind.SOME_FAST, WifiPrice.MEMBERS_ON_FAST, R.string.airline_lufthansa,
        "https://newsroom.lufthansagroup.com/en/lufthansa-group-wi-fi-powered-by-starlink-takes-off-on-long-haul-flights/",
        checked = DECEMBER,
        program = "Miles & More",
    ),
    AirlineWifi(
        "Norwegian", listOf("DY", "NOZ", "NAX"), WifiKind.DEPENDS, WifiPrice.SOME_PEOPLE, R.string.airline_norwegian,
        "https://www.norwegian.com/uk/travel-info/on-board/wifi/",
        checked = DECEMBER,
    ),
    AirlineWifi(
        "Qantas", listOf("QF", "QFA"), WifiKind.MOST_PLANES, WifiPrice.EVERYONE, R.string.airline_qantas,
        "https://agencyconnect.qantas.com/en/news/july-2026/wifi-787-fleet",
        checked = DECEMBER,
    ),
    AirlineWifi(
        "Qatar Airways", listOf("QR", "QTR"), WifiKind.SOME_FAST, WifiPrice.MEMBERS_ON_FAST, R.string.airline_qatar_airways,
        "https://www.qatarairways.com/press-releases/en-WW/269475-qatar-airways-150-starlink-equipped-widebody-aircraft-now-include-world-s-first-starlink-equipped-boeing-787-9/",
        checked = DECEMBER,
        program = "Privilege Club",
    ),
    AirlineWifi(
        "Ryanair", listOf("FR", "RYR"), WifiKind.NONE, null, R.string.airline_ryanair,
        "https://help.ryanair.com/hc/bg/articles/12890696574609-Will-there-be-Wi-Fi-on-board",
        checked = DECEMBER,
    ),
    AirlineWifi(
        "SAS", listOf("SK", "SAS"), WifiKind.SOME_FAST, WifiPrice.MEMBERS_ON_FAST, R.string.airline_sas,
        "https://www.futuretravelexperience.com/2026/09/sas-completes-high-speed-starlink-connectivity-rollout-across-a320neo-fleet/",
        checked = DECEMBER,
        program = "EuroBonus",
    ),
    AirlineWifi(
        "Singapore Airlines", listOf("SQ", "SIA"), WifiKind.EVERY_PLANE, WifiPrice.MEMBERS, R.string.airline_singapore_airlines,
        "https://milelion.com/2025/11/12/singapore-airlines-inflight-connectivity-wi-fi-guide/",
        checked = DECEMBER,
        program = "KrisFlyer",
    ),
    AirlineWifi(
        "Southwest", listOf("WN", "SWA"), WifiKind.SOME_FAST, WifiPrice.MEMBERS, R.string.airline_southwest,
        "https://investors.southwest.com/news-events/press-releases/detail/1917/southwest-airlines-brings-starlink-ultra-fast-wifi-onboard",
        checked = DECEMBER,
        program = "Rapid Rewards",
    ),
    AirlineWifi(
        "Sun Country", listOf("SY", "SCX"), WifiKind.NONE, null, R.string.airline_sun_country,
        "https://aerocorner.com/news/allegiant-sun-country-amazon-leo-free-wifi-2028/",
        checked = DECEMBER,
    ),
    AirlineWifi(
        "Turkish Airlines", listOf("TK", "THY"), WifiKind.DEPENDS, WifiPrice.SOME_PEOPLE, R.string.airline_turkish_airlines,
        "https://www.turkishairlines.com/en-us/flights/fly-different/inflight-connectivity",
        checked = OCTOBER,
    ),
    AirlineWifi(
        "United", listOf("UA", "UAL"), WifiKind.SOME_FAST, WifiPrice.MEMBERS_ON_FAST, R.string.airline_united,
        "https://www.futuretravelexperience.com/2026/12/united-airlines-expands-starlink-connectivity-as-part-of-wider-passenger-experience-investment/",
        checked = DECEMBER,
        program = "MileagePlus",
    ),
    AirlineWifi(
        "Virgin Atlantic", listOf("VS", "VIR"), WifiKind.SOME_FAST, WifiPrice.MEMBERS_ON_FAST, R.string.airline_virgin_atlantic,
        "https://onemileatatime.com/news/virgin-atlantic-free-starlink-wi-fi/",
        checked = DECEMBER,
        program = "Flying Club",
    ),
    AirlineWifi(
        "Virgin Australia", listOf("VA", "VOZ"), WifiKind.DEPENDS, WifiPrice.PAID, R.string.airline_virgin_australia,
        "https://www.virginaustralia.com/au/en/travel-info/onboard-experience/inflight-connectivity/",
        checked = DECEMBER,
    ),
    AirlineWifi(
        "WestJet", listOf("WS", "WJA"), WifiKind.DEPENDS, WifiPrice.MEMBERS, R.string.airline_westjet,
        "https://westjet.mediaroom.com/2025-10-09-SKY-HIGH-STREAMING-ALERT-WestJet-equips-its-100th-aircraft-with-WestJet-Wi-Fi,-presented-by-TELUS,-free-for-WestJet-Rewards-members",
        checked = DECEMBER,
        program = "WestJet Rewards",
    ),
)
