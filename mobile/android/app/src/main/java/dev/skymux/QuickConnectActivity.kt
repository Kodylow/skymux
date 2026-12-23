package dev.skymux

import android.app.Activity
import android.app.PendingIntent
import android.content.Context
import android.content.Intent
import android.net.VpnService
import android.os.Bundle

/**
 * Turns SkyMux on from a notification or the Quick Settings tile. It has no screen of its own; it
 * exists because only an activity can show Android's VPN and notification permission dialogs.
 */
class QuickConnectActivity : Activity() {
    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        // After a rotation the permission dialog is still open and will report back here.
        if (savedInstanceState != null) return
        val permission = VpnService.prepare(this)
        if (permission != null) {
            @Suppress("DEPRECATION")
            startActivityForResult(permission, REQUEST_VPN)
        } else {
            connect()
        }
    }

    @Deprecated("Deprecated in Java")
    override fun onActivityResult(requestCode: Int, resultCode: Int, data: Intent?) {
        if (requestCode == REQUEST_VPN && resultCode == RESULT_OK) connect() else finish()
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
                startActivity(Intent(this, MainActivity::class.java))
                finish()
            }
        }
    }

    companion object {
        private const val REQUEST_VPN = 1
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
