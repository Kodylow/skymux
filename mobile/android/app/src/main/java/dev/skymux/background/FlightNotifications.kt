package dev.skymux.background

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.content.Context
import android.content.Intent
import android.graphics.drawable.Icon
import android.net.Uri
import dev.skymux.R
import dev.skymux.flight.CabinWifi
import dev.skymux.flight.FlightMemory
import dev.skymux.flight.FlightMode
import dev.skymux.state.CredentialStore
import dev.skymux.state.TripStore
import java.util.concurrent.TimeUnit

/** Everything SkyMux says outside the app. */
internal object FlightNotifications {
    const val ID_ONGOING = 1
    private const val ID_OFFER = 2
    private const val ID_SIGN_IN = 3
    private const val ID_RESULT = 4

    private const val CHANNEL_ONGOING = "skymux_vpn"
    private const val CHANNEL_FLIGHTS = "skymux_flights"

    // Plain HTTP on purpose: a sign-in page can only take over an unencrypted request.
    private const val SIGN_IN_URL = "http://connectivitycheck.gstatic.com/generate_204"

    private val OFFER_TIMEOUT_MS = TimeUnit.HOURS.toMillis(2)
    private val RESULT_TIMEOUT_MS = TimeUnit.HOURS.toMillis(1)

    /** People look at their phone properly only once they are through the airport. */
    private val RECAP_TIMEOUT_MS = TimeUnit.HOURS.toMillis(12)

    private const val UPDATE_IMMUTABLE = PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE

    private fun manager(context: Context): NotificationManager {
        val nm = context.getSystemService(NotificationManager::class.java)
        nm.createNotificationChannels(
            listOf(
                NotificationChannel(CHANNEL_ONGOING, "While SkyMux is on", NotificationManager.IMPORTANCE_LOW),
                NotificationChannel(CHANNEL_FLIGHTS, "Flight Wi-Fi", NotificationManager.IMPORTANCE_HIGH).apply {
                    description = "Offers to connect when you join cabin Wi-Fi"
                    setSound(null, null)
                },
            )
        )
        return nm
    }

    private fun builder(context: Context, channel: String, title: String, text: String): Notification.Builder =
        Notification.Builder(context, channel)
            .setSmallIcon(R.drawable.ic_stat_skymux)
            .setContentTitle(title)
            .setContentText(text)

    private fun Notification.Builder.button(context: Context, label: String, intent: PendingIntent) = addAction(
        Notification.Action.Builder(Icon.createWithResource(context, R.drawable.ic_stat_skymux), label, intent).build()
    )

    private fun openApp(context: Context): PendingIntent =
        PendingIntent.getActivity(context, 0, Components.intent(context, Components.HOME), UPDATE_IMMUTABLE)

    private fun broadcast(context: Context, action: String): PendingIntent = PendingIntent.getBroadcast(
        context, 0, Components.intent(context, Components.FLIGHT_RECEIVER).setAction(action), UPDATE_IMMUTABLE,
    )

    /** The notification Android requires while the VPN runs. */
    fun ongoing(context: Context): Notification {
        val store = CredentialStore(context)
        val direct = store.getMode() == CredentialStore.MODE_DIRECT || !store.hasRelay()
        val text = listOfNotNull(
            FlightMemory.currentFlightLabel(context),
            if (direct) "Direct Mode" else "Relay Mode",
        ).joinToString(" · ")
        manager(context)
        val builder = builder(context, CHANNEL_ONGOING, "SkyMux is on", text)
            .setContentIntent(openApp(context))
            .setOngoing(true)
            .setShowWhen(false)
            .button(
                context,
                "Turn off",
                PendingIntent.getService(
                    context, 0, Components.vpn(context, Components.ACTION_STOP), UPDATE_IMMUTABLE,
                ),
            )
        if (FlightMemory.wasAutomatic(context) && FlightMemory.mode(context) == FlightMode.AUTO) {
            builder.setSubText("Turned on automatically")
            builder.button(context, "Ask me next time", broadcast(context, Components.ACTION_ASK_FIRST))
        }
        return builder.build()
    }

    fun refreshOngoing(context: Context) = manager(context).notify(ID_ONGOING, ongoing(context))

    fun showOffer(context: Context, flightLabel: String?, wifi: CabinWifi) {
        val satellite = wifi == CabinWifi.SATELLITE
        val title = when {
            satellite -> "This looks like satellite Wi-Fi"
            flightLabel != null -> "You're on $flightLabel"
            else -> "You're on cabin Wi-Fi"
        }
        val dismissed = if (satellite) {
            Components.ACTION_SATELLITE_DISMISSED
        } else {
            Components.ACTION_FLIGHT_DISMISSED
        }
        val connect = Components.quickConnectLater(context, always = false)
        val builder = builder(context, CHANNEL_FLIGHTS, title, "Tap to turn on SkyMux")
            .setContentIntent(connect)
            .setDeleteIntent(broadcast(context, dismissed))
            .setAutoCancel(true)
            .setOnlyAlertOnce(true)
            .setTimeoutAfter(OFFER_TIMEOUT_MS)
            .button(context, "Turn on", connect)
        if (!satellite) {
            builder.button(context, "Always on flights", Components.quickConnectLater(context, always = true))
        }
        manager(context).notify(ID_OFFER, builder.build())
    }

    fun showSignIn(context: Context) {
        val signIn = PendingIntent.getActivity(
            context, 0, Intent(Intent.ACTION_VIEW, Uri.parse(SIGN_IN_URL)), UPDATE_IMMUTABLE,
        )
        manager(context).notify(
            ID_SIGN_IN,
            builder(context, CHANNEL_FLIGHTS, "Sign in to the Wi-Fi first", "SkyMux turns on once you're online")
                .setContentIntent(signIn)
                .setOnlyAlertOnce(true)
                .setTimeoutAfter(RESULT_TIMEOUT_MS)
                .button(context, "Open sign-in page", signIn)
                .button(context, "Cancel", broadcast(context, Components.ACTION_CANCEL_WAITING))
                .setDeleteIntent(broadcast(context, Components.ACTION_CANCEL_WAITING))
                .build(),
        )
    }

    fun showLanded(context: Context) {
        val hasRecap = TripStore(context).last()?.flight != null
        val text = context.getString(if (hasRecap) R.string.landed_text_recap else R.string.landed_text)
        val builder = builder(context, CHANNEL_ONGOING, context.getString(R.string.landed), text)
            .setAutoCancel(true)
            .setTimeoutAfter(RECAP_TIMEOUT_MS)
        if (hasRecap) {
            val recap = PendingIntent.getActivity(
                context, 0, Components.intent(context, Components.TRIP), UPDATE_IMMUTABLE,
            )
            builder.setContentIntent(recap).button(context, context.getString(R.string.see_recap), recap)
        } else {
            builder.setContentIntent(openApp(context))
        }
        builder.button(context, context.getString(R.string.turn_back_on), Components.quickConnectLater(context, always = false))
        manager(context).notify(ID_RESULT, builder.build())
    }

    fun showFailed(context: Context, reason: String?) {
        manager(context).notify(
            ID_RESULT,
            builder(context, CHANNEL_FLIGHTS, "SkyMux couldn't connect", reason ?: "Tap to see what happened")
                .setContentIntent(openApp(context))
                .setAutoCancel(true)
                .setTimeoutAfter(RESULT_TIMEOUT_MS)
                .button(context, "Try again", Components.quickConnectLater(context, always = false))
                .build(),
        )
    }

    fun showTakenOver(context: Context) {
        manager(context).notify(
            ID_RESULT,
            builder(
                context,
                CHANNEL_FLIGHTS,
                context.getString(R.string.state_taken_over),
                context.getString(R.string.state_taken_over_text),
            )
                .setContentIntent(openApp(context))
                .setAutoCancel(true)
                .setTimeoutAfter(RESULT_TIMEOUT_MS)
                .button(
                    context,
                    context.getString(R.string.state_taken_over_action),
                    Components.quickConnectLater(context, always = false),
                )
                .build(),
        )
    }

    /** Clears anything that asked the user to turn SkyMux on. */
    fun cancelOffer(context: Context) = manager(context).run {
        cancel(ID_OFFER)
        cancel(ID_RESULT)
    }

    fun cancelSignIn(context: Context) = manager(context).cancel(ID_SIGN_IN)
}
