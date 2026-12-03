package com.prabhat.hyperdeck.plugin

import android.content.Context
import android.hardware.Sensor
import android.hardware.SensorEvent
import android.hardware.SensorEventListener
import android.hardware.SensorManager
import org.json.JSONObject

class SensorMonitor(
    context: Context,
    private val onSensor: (kind: String, value: Any) -> Unit
) : SensorEventListener {
    private val manager = context.getSystemService(Context.SENSOR_SERVICE) as? SensorManager
    private val light = manager?.getDefaultSensor(Sensor.TYPE_LIGHT)
    private val proximity = manager?.getDefaultSensor(Sensor.TYPE_PROXIMITY)

    @Volatile
    private var lastLux: Float? = null

    @Volatile
    private var lastNear: Boolean = false

    fun start() {
        light?.let { manager?.registerListener(this, it, SensorManager.SENSOR_DELAY_NORMAL) }
        proximity?.let { manager?.registerListener(this, it, SensorManager.SENSOR_DELAY_NORMAL) }
    }

    fun stop() {
        manager?.unregisterListener(this)
    }

    fun snapshotJson(): String {
        val obj = JSONObject()
        obj.put("hasLight", light != null)
        obj.put("hasProximity", proximity != null)
        lastLux?.let { obj.put("lux", it.toDouble()) }
        obj.put("near", lastNear)
        return obj.toString()
    }

    override fun onSensorChanged(event: SensorEvent) {
        when (event.sensor.type) {
            Sensor.TYPE_LIGHT -> {
                val lux = event.values.firstOrNull() ?: return
                lastLux = lux
                onSensor("light", lux)
            }
            Sensor.TYPE_PROXIMITY -> {
                val dist = event.values.firstOrNull() ?: return
                val maxRange = event.sensor.maximumRange
                val near = dist < minOf(maxRange, 5.0f)
                lastNear = near
                onSensor("proximity", near)
            }
        }
    }

    override fun onAccuracyChanged(sensor: Sensor?, accuracy: Int) {}
}
