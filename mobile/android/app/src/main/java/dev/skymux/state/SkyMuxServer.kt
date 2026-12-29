package dev.skymux.state

import android.content.Context
import dev.skymux.R

/** The server SkyMux runs itself. */
internal object SkyMuxServer {
    const val HOST = "skymux.replit.app"
    const val RELAY = "wss://$HOST/mux"
}

/** The name to show for the saved server, or null when there is none. */
internal fun savedServerName(context: Context): String? =
    CredentialStore(context).relayAddress()?.let { serverName(context, it) }

/** The name to show for the server before the saved one, or null when there is none. */
internal fun previousServerName(context: Context): String? =
    CredentialStore(context).previousAddress()?.let { serverName(context, it) }

private fun serverName(context: Context, address: String): String =
    if (isSkyMuxServer(address)) {
        context.getString(R.string.skymux_server)
    } else {
        address.substringAfter("://").substringBefore('/').removeSuffix(":443")
    }

internal fun isSkyMuxServer(address: String): Boolean = ServerAddress.parse(address)?.host == SkyMuxServer.HOST
