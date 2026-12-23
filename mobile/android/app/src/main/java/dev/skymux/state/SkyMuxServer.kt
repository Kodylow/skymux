package dev.skymux.state

import android.content.Context
import dev.skymux.R

/** The server SkyMux runs itself. */
internal object SkyMuxServer {
    const val HOST = "skymux.replit.app"
    const val RELAY = "wss://$HOST/mux"
}

/** The name to show for the saved server, or null when there is none. */
internal fun savedServerName(context: Context): String? {
    val address = CredentialStore(context).relayAddress() ?: return null
    return if (isSkyMuxServer(address)) {
        context.getString(R.string.skymux_server)
    } else {
        address.substringAfter("://").substringBefore('/')
    }
}

internal fun isSkyMuxServer(address: String): Boolean = ServerAddress.parse(address)?.host == SkyMuxServer.HOST
