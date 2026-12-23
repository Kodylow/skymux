package dev.skymux.engine

/** Whether SkyMux runs, as every screen and service sees it. */
object VpnState {
    enum class State {
        DISCONNECTED,
        CONNECTING,
        CONNECTED,
        ERROR,
    }

    @Volatile
    var current: State = State.DISCONNECTED

    @Volatile
    var lastError: String? = null

    /** True from when Android ends the VPN until SkyMux is turned on again. */
    @Volatile
    var takenOver = false

    val isOn: Boolean get() = current.let { it == State.CONNECTED || it == State.CONNECTING }
}
