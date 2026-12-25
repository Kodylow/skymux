package dev.skymux.background

import android.app.PendingIntent
import android.content.Context
import android.content.Intent

/**
 * The screens and services that code lower down opens. It names them as the manifest does, because
 * using their classes would make it depend on everything above it. ComponentsTest checks the names.
 */
internal object Components {
    const val HOME = "dev.skymux.screens.MainActivity"
    const val BOOST = "dev.skymux.screens.BoostActivity"
    const val TRIP = "dev.skymux.screens.TripActivity"
    const val QUICK_CONNECT = "dev.skymux.background.QuickConnectActivity"
    const val VPN_SERVICE = "dev.skymux.background.SkyMuxVpnService"
    const val FLIGHT_CHECK = "dev.skymux.background.FlightCheckService"
    const val PACK = "dev.skymux.background.PackService"
    const val SAVED_PAGES = "dev.skymux.screens.SavedPagesActivity"
    const val SAVED_PAGE = "dev.skymux.screens.SavedPageActivity"
    const val FLIGHT_RECEIVER = "dev.skymux.background.FlightReceiver"

    /** Opens the app to finish turning on, for example when VPN access has not been granted yet. */
    const val ACTION_CONNECT = "dev.skymux.CONNECT"
    const val ACTION_START = "dev.skymux.START"
    const val ACTION_STOP = "dev.skymux.STOP"
    const val ACTION_WIFI_READY = "dev.skymux.WIFI_READY"
    const val ACTION_FLIGHT_DISMISSED = "dev.skymux.FLIGHT_DISMISSED"
    const val ACTION_SATELLITE_DISMISSED = "dev.skymux.SATELLITE_DISMISSED"
    const val ACTION_CANCEL_WAITING = "dev.skymux.CANCEL_WAITING"
    const val ACTION_ASK_FIRST = "dev.skymux.ASK_FIRST"
    const val EXTRA_ALWAYS = "always"
    const val EXTRA_URL = "url"

    fun intent(context: Context, component: String): Intent = Intent().setClassName(context, component)

    /** Opens the main screen and turns SkyMux on there, asking for permission if needed. */
    fun turnOn(context: Context): Intent = intent(context, HOME)
        .setAction(ACTION_CONNECT)
        .addFlags(Intent.FLAG_ACTIVITY_CLEAR_TOP or Intent.FLAG_ACTIVITY_SINGLE_TOP)

    fun vpn(context: Context, action: String): Intent = intent(context, VPN_SERVICE).setAction(action)

    fun quickConnect(context: Context): Intent =
        intent(context, QUICK_CONNECT).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)

    fun quickConnectLater(context: Context, always: Boolean): PendingIntent = PendingIntent.getActivity(
        context,
        if (always) 1 else 0,
        quickConnect(context).putExtra(EXTRA_ALWAYS, always),
        PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
    )
}
