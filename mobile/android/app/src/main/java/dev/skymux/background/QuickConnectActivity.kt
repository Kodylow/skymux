package dev.skymux.background

import android.app.Activity
import android.os.Bundle
import dev.skymux.engine.VpnState
import dev.skymux.flight.FlightMemory
import dev.skymux.flight.FlightMode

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
        if (VpnState.isOn) FlightNotifications.refreshOngoing(this)
        if (FlightMemory.isWaitingForSignIn(this)) FlightNotifications.showSignIn(this)
        finish()
    }

    private fun connect() {
        if (intent.getBooleanExtra(Components.EXTRA_ALWAYS, false)) FlightAssist.setMode(this, FlightMode.AUTO)
        when (FlightAssist.start(this)) {
            FlightAssist.StartResult.STARTED, FlightAssist.StartResult.WAITING_FOR_SIGN_IN ->
                if (!FlightAssist.askForNotifications(this)) finish()
            FlightAssist.StartResult.NEEDS_VPN_PERMISSION, FlightAssist.StartResult.NEEDS_APP -> {
                startActivity(Components.intent(this, Components.HOME).setAction(Components.ACTION_CONNECT))
                finish()
            }
        }
    }
}
