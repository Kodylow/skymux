package dev.skymux.state

import android.content.Context
import android.net.ConnectivityManager
import android.net.LinkProperties
import android.net.Network
import android.net.NetworkCapabilities

/** The network the phone is really on, whether or not SkyMux is. */
internal object RealNetwork {
    /** The network under the VPN: while SkyMux is on, the active one is SkyMux itself. */
    @Suppress("DEPRECATION")
    fun link(context: Context) = context.getSystemService(ConnectivityManager::class.java).run {
        val isVpn = { network: Network ->
            getNetworkCapabilities(network)?.hasTransport(NetworkCapabilities.TRANSPORT_VPN) == true
        }
        val active = activeNetwork
        val real = active?.takeUnless(isVpn) ?: allNetworks.filterNot(isVpn).maxByOrNull {
            val network = getNetworkCapabilities(it)
            when {
                network?.hasCapability(NetworkCapabilities.NET_CAPABILITY_INTERNET) != true -> 0
                network.hasTransport(NetworkCapabilities.TRANSPORT_CELLULAR) -> 1
                else -> 2
            }
        }
        getLinkProperties(real)
    }

    /** Whether the person chose a provider in Android's Private DNS setting, often one that filters. */
    fun hasPrivateDns(link: LinkProperties?): Boolean = link?.privateDnsServerName != null

    /** Whether to look websites up at Cloudflare on the network of [link]. Never while that is unknown. */
    fun wantsFastNames(context: Context, link: LinkProperties?): Boolean =
        link != null && !hasPrivateDns(link) && AppPrefs(context).fastNames
}
