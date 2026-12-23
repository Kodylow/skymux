package dev.skymux.screens

import android.content.Context
import android.hardware.Sensor
import android.hardware.SensorEvent
import android.hardware.SensorEventListener
import android.hardware.SensorManager
import kotlin.math.sqrt

/** Calls [onShake] when the phone is shaken hard twice in a row. */
internal class ShakeDetector(context: Context, private val onShake: () -> Unit) : SensorEventListener {
    private val sensors = context.getSystemService(SensorManager::class.java)
    private var lastJolt = 0L
    private var jolts = 0

    fun start() {
        val sensor = sensors.getDefaultSensor(Sensor.TYPE_ACCELEROMETER) ?: return
        sensors.registerListener(this, sensor, SensorManager.SENSOR_DELAY_UI)
    }

    fun stop() = sensors.unregisterListener(this)

    override fun onAccuracyChanged(sensor: Sensor?, accuracy: Int) = Unit

    override fun onSensorChanged(event: SensorEvent) {
        val (x, y, z) = event.values
        if (sqrt(x * x + y * y + z * z) < JOLT_G * SensorManager.GRAVITY_EARTH) return
        val now = event.timestamp / NANOS_PER_MS
        jolts = if (now - lastJolt > WINDOW_MS) 1 else jolts + 1
        lastJolt = now
        if (jolts >= JOLTS_NEEDED) {
            jolts = 0
            onShake()
        }
    }

    private companion object {
        const val JOLT_G = 2.35f
        const val WINDOW_MS = 900L
        const val JOLTS_NEEDED = 2
        const val NANOS_PER_MS = 1_000_000L
    }
}
