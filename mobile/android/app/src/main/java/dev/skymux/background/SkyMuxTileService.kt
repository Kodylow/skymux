package dev.skymux.background

import android.annotation.SuppressLint
import android.os.Build
import android.os.Handler
import android.os.Looper
import android.service.quicksettings.Tile
import android.service.quicksettings.TileService
import dev.skymux.engine.VpnState
import dev.skymux.flight.FlightMemory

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
        if (VpnState.isOn || FlightMemory.isWaitingForSignIn(this)) {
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
            startActivityAndCollapse(Components.quickConnectLater(this, always = false))
        } else {
            @Suppress("DEPRECATION")
            startActivityAndCollapse(Components.quickConnect(this))
        }
    }

    private fun render() {
        val tile = qsTile ?: return
        val (state, subtitle) = when {
            FlightMemory.isWaitingForSignIn(this) -> Tile.STATE_INACTIVE to "Sign in to Wi-Fi"
            else -> when (VpnState.current) {
                VpnState.State.CONNECTED ->
                    Tile.STATE_ACTIVE to (OngoingWatch.trouble?.let { getString(it.title) } ?: FlightMemory.currentFlightLabel(this) ?: "On")
                VpnState.State.CONNECTING -> Tile.STATE_ACTIVE to "Connecting…"
                VpnState.State.ERROR -> Tile.STATE_INACTIVE to "Couldn't connect"
                VpnState.State.DISCONNECTED -> Tile.STATE_INACTIVE to "Off"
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
