package dev.skymux.background

import android.content.Context
import android.net.ConnectivityManager
import android.net.Network
import android.net.NetworkCapabilities
import android.net.NetworkRequest
import android.os.SystemClock

/** Follows the network that the phone uses beneath the VPN, and when it changed. */
internal class BestNetwork(context: Context) : AutoCloseable {
    data class Now(val network: Network, val isWifi: Boolean, val since: Long)

    private val connectivity = context.getSystemService(ConnectivityManager::class.java)

    @Volatile
    var now: Now? = null
        private set

    /** When the phone last lost its network without having another. */
    @Volatile
    var lostAt = 0L
        private set

    private val callback = object : ConnectivityManager.NetworkCallback() {
        override fun onCapabilitiesChanged(network: Network, caps: NetworkCapabilities) {
            val since = now?.takeIf { it.network == network }?.since ?: SystemClock.elapsedRealtime()
            now = Now(network, caps.hasTransport(NetworkCapabilities.TRANSPORT_WIFI), since)
        }

        override fun onLost(network: Network) {
            if (now?.network != network) return
            now = null
            lostAt = SystemClock.elapsedRealtime()
        }
    }

    init {
        // Unless told otherwise, a request leaves out VPNs. The network in use answers it.
        val beneathVpn = NetworkRequest.Builder().addCapability(NetworkCapabilities.NET_CAPABILITY_INTERNET).build()
        connectivity.requestNetwork(beneathVpn, callback)
    }

    override fun close() = connectivity.unregisterNetworkCallback(callback)
}
