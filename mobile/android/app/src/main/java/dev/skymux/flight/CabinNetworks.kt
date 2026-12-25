package dev.skymux.flight

import android.content.Context
import android.net.ConnectivityManager
import android.net.Network
import android.net.NetworkCapabilities
import android.provider.Settings

/** The networks the phone is on, seen from the sign-in page and the VPN. */
internal object CabinNetworks {
    /** The Wi-Fi network that still needs a sign-in, unless mobile data already gives a way out. */
    fun blockingSignIn(context: Context): Network? {
        val cm = context.getSystemService(ConnectivityManager::class.java)
        if (hasMobileInternet(cm)) return null
        return findNetwork(cm, NetworkCapabilities.TRANSPORT_WIFI, NetworkCapabilities.NET_CAPABILITY_CAPTIVE_PORTAL)
    }

    fun workingWifi(context: Context): Network? {
        val cm = context.getSystemService(ConnectivityManager::class.java)
        return findNetwork(cm, NetworkCapabilities.TRANSPORT_WIFI, NetworkCapabilities.NET_CAPABILITY_VALIDATED)
    }

    fun hasMobileInternet(cm: ConnectivityManager): Boolean = findNetwork(
        cm,
        NetworkCapabilities.TRANSPORT_CELLULAR,
        NetworkCapabilities.NET_CAPABILITY_VALIDATED,
    ) != null

    /** Whether a network beneath the VPN reaches the internet, as far as Android knows. */
    fun hasInternet(context: Context): Boolean = hasNetwork(context, NetworkCapabilities.NET_CAPABILITY_VALIDATED)

    /** Whether there is a network at all, such as Wi-Fi that still needs a sign-in. */
    fun isConnected(context: Context): Boolean = hasNetwork(context, NetworkCapabilities.NET_CAPABILITY_INTERNET)

    private fun hasNetwork(context: Context, capability: Int): Boolean {
        val cm = context.getSystemService(ConnectivityManager::class.java)
        val transports = listOf(
            NetworkCapabilities.TRANSPORT_WIFI,
            NetworkCapabilities.TRANSPORT_CELLULAR,
            NetworkCapabilities.TRANSPORT_ETHERNET,
        )
        return transports.any { findNetwork(cm, it, capability) != null }
    }

    @Suppress("DEPRECATION") // allNetworks is the only way to look without registering a callback.
    private fun findNetwork(cm: ConnectivityManager, transport: Int, capability: Int): Network? =
        cm.allNetworks.firstOrNull { network ->
            val caps = cm.getNetworkCapabilities(network)
            // A VPN also reports the transport beneath it, so SkyMux itself must be ruled out.
            caps != null && caps.hasTransport(transport) && caps.hasCapability(capability) &&
                caps.hasCapability(NetworkCapabilities.NET_CAPABILITY_NOT_VPN)
        }

    /** Network handles restart after a reboot, so the boot count keeps old ones from matching. */
    fun networkId(context: Context, network: Network): String {
        val boot = Settings.Global.getInt(context.contentResolver, Settings.Global.BOOT_COUNT, 0)
        return "$boot:${network.networkHandle}"
    }
}
