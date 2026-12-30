package dev.skymux.state

import android.Manifest
import android.content.Context
import android.content.pm.PackageManager
import android.media.AudioDeviceInfo
import android.media.AudioManager
import android.net.wifi.ScanResult
import android.net.wifi.WifiInfo
import android.net.wifi.WifiManager
import android.net.wifi.rtt.RangingRequest
import android.net.wifi.rtt.RangingResult
import android.net.wifi.rtt.RangingResultCallback
import android.net.wifi.rtt.WifiRttManager
import android.os.Build
import android.os.PowerManager
import org.json.JSONObject
import java.util.concurrent.Executors

/** What this phone knows about its Wi-Fi link right now. Never stores or sends full BSSID or SSID. */
internal data class WifiSnapshot(
    val signalDbm: Int?,
    val frequencyMhz: Int?,
    val channel: Int?,
    val channelWidthMhz: Int?,
    val txMbps: Int?,
    val rxMbps: Int?,
    val linkMbps: Int?,
    val wifiStandard: Int?,
    val bssidOui: String?,
    val sameChannelAps: Int?,
    val recommendedChannel: Int?,
    val betterBandMhz: Int?,
    val strongerSameSsidDbm: Int?,
    val bluetoothActive: Boolean,
    val powerSave: Boolean,
    val rttDistanceMeters: Double?,
    val hasScanPermission: Boolean,
) {
    val bandLabel: String?
        get() = when {
            frequencyMhz == null -> null
            frequencyMhz < 2500 -> "2.4 GHz"
            frequencyMhz < 5925 -> "5 GHz"
            else -> "6 GHz"
        }

    val standardLabel: String?
        get() = when (wifiStandard) {
            4 -> "Wi-Fi 4"
            5 -> "Wi-Fi 5"
            6 -> "Wi-Fi 6"
            7 -> "Wi-Fi 7"
            else -> null
        }

    fun toRadioJson(): JSONObject = JSONObject().apply {
        signalDbm?.let { put("signal_dbm", it) }
        frequencyMhz?.let { put("frequency_mhz", it) }
        channel?.let { put("channel", it) }
        channelWidthMhz?.let { put("channel_width_mhz", it) }
        txMbps?.let { put("tx_mbps", it) }
        rxMbps?.let { put("rx_mbps", it) }
        linkMbps?.let { put("link_mbps", it) }
        wifiStandard?.let { put("wifi_standard", it) }
        bssidOui?.let { put("bssid_oui", it) }
        sameChannelAps?.let { put("same_channel_aps", it) }
        recommendedChannel?.let { put("recommended_channel", it) }
        betterBandMhz?.let { put("better_band_mhz", it) }
        strongerSameSsidDbm?.let { put("stronger_same_ssid_dbm", it) }
        put("bluetooth_active", bluetoothActive)
        put("power_save", powerSave)
        rttDistanceMeters?.let { put("rtt_distance_m", it) }
    }
}

/** Pure nearby-scan entry for unit-testable channel, sticky-AP, and better-band analysis. */
internal data class NeighborAp(
    val ssid: String,
    val bssid: String,
    val frequencyMhz: Int,
    val signalDbm: Int,
)

/** Result of analyzing nearby Wi-Fi networks around the current connection. */
internal data class NeighborAnalysis(
    val sameChannelAps: Int,
    val recommendedChannel: Int?,
    val betterBandMhz: Int?,
    val strongerSameSsidDbm: Int?,
)

/** Reads rich Wi-Fi radio metrics, device-side culprits, and optional nearby-network scans. */
internal object WifiScanner {
    private val rttExecutor = Executors.newSingleThreadExecutor { r ->
        Thread(r, "skymux-wifi-rtt").apply { isDaemon = true }
    }

    fun hasScanPermission(context: Context): Boolean =
        context.checkSelfPermission(Manifest.permission.ACCESS_FINE_LOCATION) ==
            PackageManager.PERMISSION_GRANTED

    @Suppress("DEPRECATION")
    fun read(context: Context, rttDistanceMeters: Double? = null): WifiSnapshot {
        val wifi = RealNetwork.wifi(context)
        val signalDbm = wifi?.rssi?.takeIf { it in -120..-1 }
        val freq = wifi?.frequency?.takeIf { it > 0 }
        val channel = freq?.let(::frequencyToChannel)
        val tx = wifi?.txLinkSpeedMbps?.takeIf { it > 0 }
        val rx = wifi?.rxLinkSpeedMbps?.takeIf { it > 0 }
        val link = wifi?.linkSpeed?.takeIf { it > 0 }
        val standard = wifi?.let(::wifiStandardNumber)
        val oui = wifi?.bssid?.let(::extractOui)
        val canScan = hasScanPermission(context)

        var analysis: NeighborAnalysis? = null
        var channelWidthMhz: Int? = null
        if (canScan && wifi != null && freq != null) {
            val wm = context.applicationContext.getSystemService(WifiManager::class.java)
            val scans = try {
                wm?.scanResults.orEmpty()
            } catch (_: SecurityException) {
                emptyList()
            }
            val currentBssid = wifi.bssid?.lowercase().orEmpty()
            val currentSsid = cleanSsid(wifi.ssid)
            val currentScan = scans.firstOrNull {
                currentBssid.isNotEmpty() && it.BSSID?.equals(currentBssid, ignoreCase = true) == true
            }
            channelWidthMhz = currentScan?.let(::scanChannelWidthMhz)
            val neighbors = scans.mapNotNull { sr ->
                val bssid = sr.BSSID?.takeIf { it.isNotBlank() } ?: return@mapNotNull null
                val f = sr.frequency.takeIf { it > 0 } ?: return@mapNotNull null
                val rssi = sr.level.takeIf { it in -120..-1 } ?: return@mapNotNull null
                NeighborAp(
                    ssid = cleanSsid(sr.SSID),
                    bssid = bssid.lowercase(),
                    frequencyMhz = f,
                    signalDbm = rssi,
                )
            }
            if (neighbors.isNotEmpty()) {
                analysis = analyzeNeighbors(
                    currentSsid = currentSsid,
                    currentBssid = currentBssid,
                    currentFreqMhz = freq,
                    currentSignalDbm = signalDbm,
                    neighbors = neighbors,
                )
            }
        }

        return WifiSnapshot(
            signalDbm = signalDbm,
            frequencyMhz = freq,
            channel = channel,
            channelWidthMhz = channelWidthMhz,
            txMbps = tx,
            rxMbps = rx,
            linkMbps = link,
            wifiStandard = standard,
            bssidOui = oui,
            sameChannelAps = analysis?.sameChannelAps,
            recommendedChannel = analysis?.recommendedChannel,
            betterBandMhz = analysis?.betterBandMhz,
            strongerSameSsidDbm = analysis?.strongerSameSsidDbm,
            bluetoothActive = isBluetoothAudioActive(context),
            powerSave = isPowerSaveMode(context),
            rttDistanceMeters = rttDistanceMeters,
            hasScanPermission = canScan,
        )
    }

    /** Triggers a fresh OS Wi-Fi scan when location permission is granted. */
    @Suppress("DEPRECATION")
    fun requestScan(context: Context): Boolean {
        if (!hasScanPermission(context)) return false
        return try {
            context.applicationContext.getSystemService(WifiManager::class.java)?.startScan() == true
        } catch (_: SecurityException) {
            false
        }
    }

    /**
     * Measures physical distance in meters to the connected access point using 802.11mc Wi-Fi RTT
     * when the phone and access point both support it. Calls [onResult] with null if unavailable.
     */
    @Suppress("DEPRECATION")
    fun measureRttMeters(context: Context, onResult: (Double?) -> Unit) {
        if (!hasScanPermission(context) ||
            !context.packageManager.hasSystemFeature(PackageManager.FEATURE_WIFI_RTT)
        ) {
            onResult(null)
            return
        }
        val rtt = context.applicationContext.getSystemService(WifiRttManager::class.java)
        if (rtt == null || !rtt.isAvailable) {
            onResult(null)
            return
        }
        val wifi = RealNetwork.wifi(context)
        val currentBssid = wifi?.bssid?.lowercase()
        val wm = context.applicationContext.getSystemService(WifiManager::class.java)
        val target = try {
            wm?.scanResults.orEmpty().firstOrNull { sr ->
                sr.is80211mcResponder &&
                    (currentBssid == null || sr.BSSID?.equals(currentBssid, ignoreCase = true) == true)
            }
        } catch (_: SecurityException) {
            null
        }
        if (target == null) {
            onResult(null)
            return
        }
        try {
            val request = RangingRequest.Builder().addAccessPoint(target).build()
            rtt.startRanging(
                request,
                rttExecutor,
                object : RangingResultCallback() {
                    override fun onRangingFailure(code: Int) = onResult(null)

                    override fun onRangingResults(results: List<RangingResult>) {
                        val best = results.firstOrNull { it.status == RangingResult.STATUS_SUCCESS }
                        val meters = best?.distanceMm?.takeIf { it > 0 }?.let { it / 1000.0 }
                        onResult(meters)
                    }
                },
            )
        } catch (_: SecurityException) {
            onResult(null)
        } catch (_: IllegalArgumentException) {
            onResult(null)
        }
    }

    /** Pure analyzer for co-channel crowding, cleanest channel, sticky AP, and 5/6 GHz twin. */
    internal fun analyzeNeighbors(
        currentSsid: String,
        currentBssid: String,
        currentFreqMhz: Int,
        currentSignalDbm: Int?,
        neighbors: List<NeighborAp>,
    ): NeighborAnalysis {
        val currentCh = frequencyToChannel(currentFreqMhz)
        val others = neighbors.filterNot {
            currentBssid.isNotEmpty() && it.bssid.equals(currentBssid, ignoreCase = true)
        }
        val is24 = currentFreqMhz < 2500

        // Co-channel (and overlapping +/- 2 channels on 2.4 GHz) count.
        val sameChannel = others.count { ap ->
            val ch = frequencyToChannel(ap.frequencyMhz) ?: return@count false
            if (is24 && ap.frequencyMhz < 2500) {
                currentCh != null && kotlin.math.abs(ch - currentCh) <= 2
            } else {
                ch == currentCh
            }
        }

        // Recommend the cleanest non-overlapping 2.4 GHz channel (1, 6, 11) when crowded.
        val recommendedChannel = if (is24 && sameChannel >= 3 && currentCh != null) {
            val candidates = listOf(1, 6, 11)
            val load = candidates.associateWith { ch ->
                others.count { ap ->
                    val apCh = frequencyToChannel(ap.frequencyMhz)
                    ap.frequencyMhz < 2500 && apCh != null && kotlin.math.abs(apCh - ch) <= 2
                }
            }
            val best = load.minByOrNull { it.value }
            val currentLoad = load[currentCh] ?: sameChannel
            best?.takeIf { it.key != currentCh && it.value + 2 <= currentLoad }?.key
        } else {
            null
        }

        // Sticky AP: another AP broadcasting the exact same SSID with >=10 dBm stronger signal.
        val strongerSameSsid = if (currentSsid.isNotEmpty() && currentSignalDbm != null) {
            others
                .filter { it.ssid == currentSsid && it.signalDbm >= currentSignalDbm + 10 }
                .maxOfOrNull { it.signalDbm }
        } else {
            null
        }

        // 5 GHz or 6 GHz twin while stuck on 2.4 GHz: same SSID, "-5G"/"_5G"/" 5G" variant, or same OUI.
        val currentOui = extractOui(currentBssid)
        val betterBandMhz = if (is24) {
            others
                .filter { ap ->
                    ap.frequencyMhz >= 5000 &&
                        ap.signalDbm >= -78 &&
                        isLikelyTwin(currentSsid, currentOui, ap)
                }
                .maxByOrNull { it.signalDbm }
                ?.frequencyMhz
        } else {
            null
        }

        return NeighborAnalysis(
            sameChannelAps = sameChannel,
            recommendedChannel = recommendedChannel,
            betterBandMhz = betterBandMhz,
            strongerSameSsidDbm = strongerSameSsid,
        )
    }

    private fun isLikelyTwin(currentSsid: String, currentOui: String?, ap: NeighborAp): Boolean {
        if (currentSsid.isNotEmpty() && ap.ssid.isNotEmpty()) {
            if (ap.ssid == currentSsid) return true
            val base = currentSsid.removeSuffix("-2.4G").removeSuffix("_2.4G").removeSuffix(" 2.4G")
                .removeSuffix("-2G").removeSuffix("_2G")
            if (ap.ssid.startsWith(base, ignoreCase = true) &&
                (ap.ssid.contains("5G", ignoreCase = true) || ap.ssid.contains("6G", ignoreCase = true))
            ) {
                return true
            }
        }
        return currentOui != null && extractOui(ap.bssid) == currentOui
    }

    /** First 3 octets (OUI) only, e.g. `AA:BB:CC`, skipping randomized/placeholder MACs. */
    internal fun extractOui(bssid: String?): String? {
        val raw = bssid?.trim()?.uppercase() ?: return null
        if (raw == "02:00:00:00:00:00" || raw == "00:00:00:00:00:00") return null
        val parts = raw.split(':')
        if (parts.size < 3) return null
        val prefix = parts.take(3).joinToString(":")
        return prefix.takeIf { it.length == 8 && it.all { c -> c == ':' || c in '0'..'9' || c in 'A'..'F' } }
    }

    internal fun frequencyToChannel(freqMhz: Int): Int? = when {
        freqMhz == 2484 -> 14
        freqMhz in 2412..2472 -> (freqMhz - 2407) / 5
        freqMhz in 5170..5885 -> (freqMhz - 5000) / 5
        freqMhz in 5955..7115 -> (freqMhz - 5950) / 5
        else -> null
    }

    private fun wifiStandardNumber(wifi: WifiInfo): Int? {
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.R) return null
        return when (wifi.wifiStandard) {
            ScanResult.WIFI_STANDARD_11N -> 4
            ScanResult.WIFI_STANDARD_11AC -> 5
            ScanResult.WIFI_STANDARD_11AX -> 6
            ScanResult.WIFI_STANDARD_11BE -> 7
            else -> null
        }
    }

    private fun scanChannelWidthMhz(scan: ScanResult): Int? = when (scan.channelWidth) {
        ScanResult.CHANNEL_WIDTH_20MHZ -> 20
        ScanResult.CHANNEL_WIDTH_40MHZ -> 40
        ScanResult.CHANNEL_WIDTH_80MHZ -> 80
        ScanResult.CHANNEL_WIDTH_160MHZ, ScanResult.CHANNEL_WIDTH_80MHZ_PLUS_MHZ -> 160
        else -> if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU &&
            scan.channelWidth == ScanResult.CHANNEL_WIDTH_320MHZ
        ) {
            320
        } else {
            null
        }
    }

    private fun cleanSsid(raw: String?): String {
        val cleaned = raw?.trim()?.removeSurrounding("\"") ?: return ""
        return if (cleaned.equals("<unknown ssid>", ignoreCase = true)) "" else cleaned
    }

    private fun isBluetoothAudioActive(context: Context): Boolean {
        val audio = context.getSystemService(AudioManager::class.java) ?: return false
        return audio.getDevices(AudioManager.GET_DEVICES_OUTPUTS).any { dev ->
            dev.type == AudioDeviceInfo.TYPE_BLUETOOTH_A2DP ||
                dev.type == AudioDeviceInfo.TYPE_BLUETOOTH_SCO ||
                (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S &&
                    dev.type == AudioDeviceInfo.TYPE_BLE_HEADSET)
        }
    }

    private fun isPowerSaveMode(context: Context): Boolean =
        context.getSystemService(PowerManager::class.java)?.isPowerSaveMode == true
}
