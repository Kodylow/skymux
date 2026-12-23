package dev.skymux

import android.annotation.SuppressLint
import android.os.Build
import android.os.Handler
import android.os.Looper
import android.service.quicksettings.Tile
import android.service.quicksettings.TileService

/** On/off switch for SkyMux in the Quick Settings panel. */
class SkyMuxTileService : TileService() {
    private val handler = Handler(Looper.getMainLooper())

    // Runs only while the panel is open.
    private val refresh = object : Runnable {
        override fun run() {
            render()
            handler.postDelayed(this, REFRESH_MS)
        }
    }

    override fun onStartListening() {
        handler.removeCallbacks(refresh)
        refresh.run()
    }

    override fun onStopListening() = handler.removeCallbacks(refresh)

    override fun onClick() {
        if (FlightAssist.isOn() || FlightAssist.isWaitingForSignIn(this)) {
            FlightAssist.stop(this)
        } else {
            when (FlightAssist.start(this)) {
                FlightAssist.StartResult.STARTED, FlightAssist.StartResult.WAITING_FOR_SIGN_IN -> Unit
                FlightAssist.StartResult.NEEDS_VPN_PERMISSION, FlightAssist.StartResult.NEEDS_APP ->
                    unlockAndRun(::openQuickConnect)
            }
        }
        render()
    }

    @SuppressLint("StartActivityAndCollapseDeprecated")
    private fun openQuickConnect() {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.UPSIDE_DOWN_CAKE) {
            startActivityAndCollapse(QuickConnectActivity.pendingIntent(this, always = false))
        } else {
            @Suppress("DEPRECATION")
            startActivityAndCollapse(QuickConnectActivity.intent(this))
        }
    }

    private fun render() {
        val tile = qsTile ?: return
        val (state, subtitle) = when {
            FlightAssist.isWaitingForSignIn(this) -> Tile.STATE_INACTIVE to "Sign in to Wi-Fi"
            else -> when (SkyMuxVpnService.currentState) {
                SkyMuxVpnService.State.CONNECTED -> Tile.STATE_ACTIVE to (FlightAssist.currentFlightLabel(this) ?: "On")
                SkyMuxVpnService.State.CONNECTING -> Tile.STATE_ACTIVE to "Connecting…"
                SkyMuxVpnService.State.ERROR -> Tile.STATE_INACTIVE to "Couldn't connect"
                SkyMuxVpnService.State.DISCONNECTED -> Tile.STATE_INACTIVE to "Off"
            }
        }
        tile.state = state
        tile.subtitle = subtitle
        tile.updateTile()
    }

    private companion object {
        const val REFRESH_MS = 1_000L
    }
}
