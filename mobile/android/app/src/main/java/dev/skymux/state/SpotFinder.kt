package dev.skymux.state

import android.content.Context
import android.hardware.Sensor
import android.hardware.SensorEvent
import android.hardware.SensorEventListener
import android.hardware.SensorManager
import android.os.Handler
import android.os.Looper
import java.net.Inet4Address
import java.net.InetSocketAddress
import java.net.Socket
import java.util.concurrent.Executors
import kotlin.math.atan2
import kotlin.math.cos
import kotlin.math.hypot
import kotlin.math.roundToInt
import kotlin.math.sin

/** Live state emitted by [SpotSession] for the Spot & Router Finder screen. */
internal data class SpotState(
    val snapshot: WifiSnapshot,
    val smoothedDbm: Double?,
    val score: Int,
    val deltaFromStartDb: Double?,
    val bestDbm: Double?,
    val bestScore: Int,
    val isNewBest: Boolean,
    val routerDelayMs: Double?,
    val headingDeg: Float,
    /** Estimated compass bearing (0..360°) toward the access point, when confident. */
    val routerBearingDeg: Float?,
    /** 0..1 fraction of 360° sectors sampled during body-shield spin. */
    val scanCoverage: Float,
    /** Peak-to-trough RSSI spread (dB) across sectors; >=3 dB confirms directional signal. */
    val directionSpreadDb: Double,
    /** Bearing (0..360°) and step distance back toward the best spot walked past, if away from it. */
    val bestSpotBearingDeg: Float?,
    val bestSpotSteps: Int,
) {
    /** Arrow rotation in degrees relative to where the phone is currently pointing (-180..180). */
    fun relativeArrowDeg(): Float? {
        val target = routerBearingDeg ?: bestSpotBearingDeg ?: return null
        return normalizeSignedDeg(target - headingDeg)
    }

    val usingBestSpotArrow: Boolean
        get() = routerBearingDeg == null && bestSpotBearingDeg != null
}

/**
 * Pure RF + sensor math for the Spot & Router Finder.
 *
 * Two complementary methods work on any router with zero special AP hardware:
 * 1. **360° body-shield scan:** A human torso absorbs 6–12 dB of 2.4/5 GHz Wi-Fi. Holding the
 *    phone in front of your chest and turning slowly in a circle creates a clear directional peak
 *    facing the router and a trough facing away. We fit the first circular harmonic over 24
 *    angular sectors (15° each) to estimate the router's compass bearing.
 * 2. **Walk-gradient & best-spot memory:** Integrates step events + compass heading into a local
 *    (x, y) track so if you walk into a worse spot, the arrow points back to the strongest spot.
 */
internal class SpotPhysics {
    private var emaDbm: Double? = null
    private var startDbm: Double? = null
    private var bestDbm: Double? = null
    private var bestScore: Int = 0

    // 24 sectors of 15° each: store running mean RSSI per sector.
    private val sectorSum = DoubleArray(SECTORS)
    private val sectorCount = IntArray(SECTORS)

    // Relative walk position in steps (x = east, y = north).
    private var posX = 0.0
    private var posY = 0.0
    private var bestX = 0.0
    private var bestY = 0.0

    fun reset() {
        emaDbm = null
        startDbm = null
        bestDbm = null
        bestScore = 0
        sectorSum.fill(0.0)
        sectorCount.fill(0)
        posX = 0.0
        posY = 0.0
        bestX = 0.0
        bestY = 0.0
    }

    fun onStep(headingDeg: Float) {
        val rad = Math.toRadians(headingDeg.toDouble())
        posX += sin(rad)
        posY += cos(rad)
    }

    fun update(
        snapshot: WifiSnapshot,
        headingDeg: Float,
        routerDelayMs: Double?,
    ): SpotState {
        val rawDbm = snapshot.signalDbm?.toDouble()
        val smoothed = if (rawDbm != null) {
            val prev = emaDbm
            val next = if (prev == null) rawDbm else prev * (1.0 - EMA_ALPHA) + rawDbm * EMA_ALPHA
            emaDbm = next
            if (startDbm == null) startDbm = next
            // Record unlagged RSSI per angular sector (sectors already average samples), avoiding
            // EMA phase lag during a 360-degree body-shield spin.
            recordSector(headingDeg, rawDbm)
            next
        } else {
            emaDbm
        }

        val score = computeScore(smoothed, snapshot.txMbps, snapshot.rxMbps ?: snapshot.linkMbps, routerDelayMs)
        var isNewBest = false
        if (smoothed != null && (bestDbm == null || smoothed > bestDbm!! + 0.4 || score > bestScore + 2)) {
            if (bestDbm != null) isNewBest = true
            bestDbm = maxOf(bestDbm ?: smoothed, smoothed)
            bestScore = maxOf(bestScore, score)
            bestX = posX
            bestY = posY
        }

        val (bearing, coverage, spread) = estimateRouterBearing()
        val dx = bestX - posX
        val dy = bestY - posY
        val distSteps = hypot(dx, dy).roundToInt()
        val bestSpotBearing = if (distSteps >= 2 && smoothed != null && bestDbm != null && bestDbm!! - smoothed >= 2.0) {
            normalize360(Math.toDegrees(atan2(dx, dy)).toFloat())
        } else {
            null
        }

        return SpotState(
            snapshot = snapshot,
            smoothedDbm = smoothed,
            score = score,
            deltaFromStartDb = if (smoothed != null && startDbm != null) smoothed - startDbm!! else null,
            bestDbm = bestDbm,
            bestScore = bestScore,
            isNewBest = isNewBest,
            routerDelayMs = routerDelayMs,
            headingDeg = normalize360(headingDeg),
            routerBearingDeg = bearing,
            scanCoverage = coverage,
            directionSpreadDb = spread,
            bestSpotBearingDeg = bestSpotBearing,
            bestSpotSteps = distSteps,
        )
    }

    private fun recordSector(headingDeg: Float, dbm: Double) {
        val norm = normalize360(headingDeg)
        val idx = ((norm / SECTOR_DEG).toInt()).coerceIn(0, SECTORS - 1)
        sectorSum[idx] += dbm
        sectorCount[idx] += 1
    }

    /**
     * Fits the fundamental cosine harmonic over populated angular sectors.
     * Requires at least 50% angular coverage (12/24 sectors) and >=3.0 dB peak-to-trough spread
     * so we never show a bogus compass arrow when standing still or when signal is flat.
     */
    internal fun estimateRouterBearing(): Triple<Float?, Float, Double> {
        val populated = (0 until SECTORS).filter { sectorCount[it] > 0 }
        val coverage = populated.size.toFloat() / SECTORS.toFloat()
        if (populated.size < 4) return Triple(null, coverage, 0.0)

        val means = populated.map { it to (sectorSum[it] / sectorCount[it]) }
        val minDb = means.minOf { it.second }
        val maxDb = means.maxOf { it.second }
        val spread = maxDb - minDb

        if (populated.size < MIN_SECTORS_FOR_BEARING || spread < MIN_SPREAD_DB) {
            return Triple(null, coverage, spread)
        }

        var sumSin = 0.0
        var sumCos = 0.0
        for ((sector, meanDb) in means) {
            val weight = (meanDb - minDb).coerceAtLeast(0.0)
            val angleRad = Math.toRadians((sector + 0.5) * SECTOR_DEG)
            sumSin += weight * sin(angleRad)
            sumCos += weight * cos(angleRad)
        }
        if (hypot(sumSin, sumCos) < 1e-3) return Triple(null, coverage, spread)
        val bearing = normalize360(Math.toDegrees(atan2(sumSin, sumCos)).toFloat())
        return Triple(bearing, coverage, spread)
    }

    companion object {
        const val SECTORS = 24
        const val SECTOR_DEG = 360.0 / SECTORS
        const val MIN_SECTORS_FOR_BEARING = 12
        const val MIN_SPREAD_DB = 3.0
        const val EMA_ALPHA = 0.35

        /** 0..100 spot score blending signal strength, TX/RX PHY rate, and router latency. */
        fun computeScore(dbm: Double?, txMbps: Int?, rxMbps: Int?, routerMs: Double?): Int {
            if (dbm == null) return 0
            // RSSI component: -88 dBm -> 0, -48 dBm -> 60
            val rssiScore = ((dbm + 88.0) / 40.0).coerceIn(0.0, 1.0) * 60.0
            // PHY rate component (emphasizing TX so asymmetric links visibly drop score): up to 25
            val effectiveMbps = when {
                txMbps != null && rxMbps != null -> minOf(txMbps * 2, rxMbps).toDouble()
                txMbps != null -> txMbps.toDouble()
                rxMbps != null -> rxMbps.toDouble()
                else -> null
            }
            val rateScore = if (effectiveMbps != null) {
                (effectiveMbps / 300.0).coerceIn(0.0, 1.0) * 25.0
            } else {
                12.5
            }
            // Router latency component: <=3 ms -> 15, >=40 ms -> 0
            val rttScore = if (routerMs != null) {
                (1.0 - ((routerMs - 3.0) / 37.0).coerceIn(0.0, 1.0)) * 15.0
            } else {
                7.5
            }
            return (rssiScore + rateScore + rttScore).roundToInt().coerceIn(0, 100)
        }
    }
}

internal fun normalize360(deg: Float): Float = ((deg % 360f) + 360f) % 360f

internal fun normalizeSignedDeg(deg: Float): Float {
    var d = normalize360(deg)
    if (d > 180f) d -= 360f
    return d
}

/**
 * Live Android sensor + Wi-Fi poller that drives [SpotPhysics] while the Spot Finder screen is open.
 */
internal class SpotSession(
    context: Context,
    private val onUpdate: (SpotState) -> Unit,
) : SensorEventListener {
    private val app = context.applicationContext
    private val sensors = app.getSystemService(SensorManager::class.java)
    private val main = Handler(Looper.getMainLooper())
    private val physics = SpotPhysics()
    private val probeExecutor = Executors.newSingleThreadExecutor { r ->
        Thread(r, "skymux-spot-probe").apply { isDaemon = true }
    }

    private var running = false
    @Volatile private var headingDeg = 0f
    @Volatile private var routerDelayMs: Double? = null
    @Volatile private var rttDistanceMeters: Double? = null
    private var tickCount = 0

    private val rotationMatrix = FloatArray(9)
    private val orientation = FloatArray(3)

    private val tick = object : Runnable {
        override fun run() {
            if (!running) return
            tickCount += 1
            if (tickCount % 4 == 1) probeRouterAsync()
            if (tickCount % 12 == 1) {
                WifiScanner.measureRttMeters(app) { meters -> rttDistanceMeters = meters }
            }
            val snap = WifiScanner.read(app, rttDistanceMeters)
            val state = physics.update(snap, headingDeg, routerDelayMs)
            onUpdate(state)
            main.postDelayed(this, POLL_MS)
        }
    }

    fun start() {
        if (running) return
        running = true
        sensors?.getDefaultSensor(Sensor.TYPE_ROTATION_VECTOR)?.let {
            sensors.registerListener(this, it, SensorManager.SENSOR_DELAY_UI)
        }
        sensors?.getDefaultSensor(Sensor.TYPE_STEP_DETECTOR)?.let {
            sensors.registerListener(this, it, SensorManager.SENSOR_DELAY_UI)
        }
        main.post(tick)
    }

    fun stop() {
        running = false
        main.removeCallbacks(tick)
        sensors?.unregisterListener(this)
    }

    fun reset() {
        physics.reset()
        routerDelayMs = null
        rttDistanceMeters = null
    }

    override fun onSensorChanged(event: SensorEvent) {
        when (event.sensor.type) {
            Sensor.TYPE_ROTATION_VECTOR -> {
                SensorManager.getRotationMatrixFromVector(rotationMatrix, event.values)
                SensorManager.getOrientation(rotationMatrix, orientation)
                headingDeg = normalize360(Math.toDegrees(orientation[0].toDouble()).toFloat())
            }
            Sensor.TYPE_STEP_DETECTOR -> physics.onStep(headingDeg)
        }
    }

    override fun onAccuracyChanged(sensor: Sensor?, accuracy: Int) = Unit

    private fun probeRouterAsync() {
        probeExecutor.execute {
            val link = RealNetwork.link(app)
            val gw = link?.routes?.firstOrNull { it.isDefaultRoute && it.gateway is Inet4Address }?.gateway
                ?.takeUnless { it.isAnyLocalAddress } ?: return@execute
            val start = System.nanoTime()
            val ok = try {
                // Fast TCP handshake attempt to common router ports; even ECONNREFUSED measures RTT!
                Socket().use { s ->
                    s.connect(InetSocketAddress(gw, 80), 400)
                }
                true
            } catch (e: java.net.ConnectException) {
                true // Refused immediately by router -> valid RTT
            } catch (_: Exception) {
                false
            }
            if (ok) {
                routerDelayMs = (System.nanoTime() - start) / 1_000_000.0
            }
        }
    }

    private companion object {
        const val POLL_MS = 250L
    }
}
