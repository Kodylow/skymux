package dev.skymux.engine

/** Which IPv4 addresses the VPN takes. */
internal object VpnRoutes {
    data class Route(val bits: Long, val prefixLength: Int) {
        val address: String
            get() = listOf(24, 16, 8, 0).joinToString(".") { ((bits shr it) and 0xff).toString() }

        private val size: Long get() = 1L shl (32 - prefixLength)

        fun contains(other: Route) = other.bits in bits until bits + size && other.prefixLength >= prefixLength

        fun halves() = listOf(
            Route(bits, prefixLength + 1),
            Route(bits + size / 2, prefixLength + 1),
        )
    }

    /**
     * Stay on the local network: printers, casting, the plane's own film and sign-in servers,
     * this phone, and multicast.
     */
    private val LOCAL = listOf(
        route(10, 0, 8),
        route(100, 64, 10),
        route(127, 0, 8),
        route(169, 254, 16),
        route(172, 16, 12),
        route(192, 168, 16),
        route(224, 0, 3),
    )

    /** Everything else. Android can only exclude addresses by itself from version 13. */
    val INTERNET: List<Route> = without(Route(0, 0), LOCAL)

    private fun route(first: Long, second: Long, prefixLength: Int) =
        Route((first shl 24) or (second shl 16), prefixLength)

    private fun without(route: Route, excluded: List<Route>): List<Route> = when {
        excluded.any { it.contains(route) } -> emptyList()
        excluded.none { route.contains(it) } -> listOf(route)
        else -> route.halves().flatMap { without(it, excluded) }
    }
}
