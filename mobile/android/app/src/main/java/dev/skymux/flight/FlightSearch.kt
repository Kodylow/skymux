package dev.skymux.flight

import java.text.Normalizer
import java.util.Locale

/** What someone typed: "DL 123", "DAL123", "Delta 123" or "Delta". */
internal data class FlightSearch(
    /** Null when SkyMux knows nothing about this airline. */
    val airline: AirlineWifi?,
    /** A flight number can be sold by one airline and flown by another. */
    val hasNumber: Boolean,
) {
    companion object {
        private val FLIGHT = Regex("""([A-Z0-9]{2}|[A-Z]{3})\s*(\d{1,4})[A-Z]?""")
        private val NUMBER_AT_END = Regex("""\s+\d{1,4}$""")
        private const val SHORTEST_NAME = 3

        /** Null while there is too little to search for, or when several airlines fit. */
        fun of(text: String, airlines: List<AirlineWifi> = AIRLINES): FlightSearch? {
            val typed = text.trim().uppercase(Locale.ROOT)
            airlines.firstOrNull { typed in it.codes }?.let { return FlightSearch(it, hasNumber = false) }
            val code = FLIGHT.matchEntire(typed)?.groupValues?.get(1)?.takeIf { it.any(Char::isLetter) }
            if (code != null) return FlightSearch(airlines.firstOrNull { code in it.codes }, hasNumber = true)

            val name = letters(typed.replace(NUMBER_AT_END, ""))
            if (name.length < SHORTEST_NAME) return null
            val hasNumber = NUMBER_AT_END.containsMatchIn(typed)
            // "Delta Air Lines" and "Delt" both mean Delta.
            airlines.filter { name.startsWith(letters(it.name)) }.maxByOrNull { it.name.length }
                ?.let { return FlightSearch(it, hasNumber) }
            val fitting = airlines.filter { letters(it.name).startsWith(name) }
            return if (fitting.size > 1) null else FlightSearch(fitting.firstOrNull(), hasNumber)
        }

        private fun letters(text: String) =
            Normalizer.normalize(text.uppercase(Locale.ROOT), Normalizer.Form.NFD).filter { it in 'A'..'Z' }
    }
}
