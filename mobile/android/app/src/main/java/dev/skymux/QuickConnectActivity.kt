package dev.skymux

import android.app.Activity
import android.app.PendingIntent
import android.content.Context
import android.content.Intent
import android.os.Bundle

/**
 * Turns SkyMux on from a notification or the Quick Settings tile. It has no screen of its own. When
 * VPN access is missing it opens the app, which explains the VPN before Android asks about it.
 */
class QuickConnectActivity : Activity() {
    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        // After a rotation the notification dialog is still open and will report back here.
        if (savedInstanceState == null) connect()
    }

    override fun onRequestPermissionsResult(requestCode: Int, permissions: Array<String>, grantResults: IntArray) {
        // The service posted its notification before permission was granted, so post it again.
        if (FlightAssist.isOn()) FlightNotifications.refreshOngoing(this)
        if (FlightAssist.isWaitingForSignIn(this)) FlightNotifications.showSignIn(this)
        finish()
    }

    private fun connect() {
        if (intent.getBooleanExtra(EXTRA_ALWAYS, false)) FlightAssist.setMode(this, FlightAssist.Mode.AUTO)
        when (FlightAssist.start(this)) {
            FlightAssist.StartResult.STARTED, FlightAssist.StartResult.WAITING_FOR_SIGN_IN ->
                if (!FlightAssist.askForNotifications(this)) finish()
            FlightAssist.StartResult.NEEDS_VPN_PERMISSION, FlightAssist.StartResult.NEEDS_APP -> {
                startActivity(Intent(this, MainActivity::class.java).setAction(FlightAssist.ACTION_CONNECT))
                finish()
            }
        }
    }

    companion object {
        private const val EXTRA_ALWAYS = "always"

        fun pendingIntent(context: Context, always: Boolean): PendingIntent = PendingIntent.getActivity(
            context,
            if (always) 1 else 0,
            intent(context).putExtra(EXTRA_ALWAYS, always),
            PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
        )

        fun intent(context: Context): Intent =
            Intent(context, QuickConnectActivity::class.java).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
    }
}
