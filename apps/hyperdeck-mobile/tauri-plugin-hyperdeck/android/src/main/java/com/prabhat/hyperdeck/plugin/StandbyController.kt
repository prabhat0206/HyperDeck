package com.prabhat.hyperdeck.plugin

import android.app.Activity
import android.app.KeyguardManager
import android.content.BroadcastReceiver
import android.content.ComponentName
import android.content.Context
import android.content.Intent
import android.content.IntentFilter
import android.content.pm.ActivityInfo
import android.content.pm.PackageManager
import android.os.BatteryManager
import android.os.Build
import android.os.Handler
import android.os.Looper
import android.os.PowerManager
import android.provider.Settings
import android.view.WindowManager
import org.json.JSONObject

class StandbyController(private val activity: Activity) {
    private val mainHandler = Handler(Looper.getMainLooper())
    private var mode: String = HyperDeckPrefs.getStandbyMode(activity)
    private var graceMs: Long = HyperDeckPrefs.getStandbyGraceSec(activity) * 1000L
    private var registered = false

    @Volatile
    private var usbConnected = false

    @Volatile
    private var usbConfigured = false

    @Volatile
    private var hostAliveAt = 0L

    private var lostSince = 0L

    private val receiver = object : BroadcastReceiver() {
        override fun onReceive(context: Context?, intent: Intent?) {
            when (intent?.action) {
                "android.hardware.usb.action.USB_STATE" -> {
                    usbConnected = intent.getBooleanExtra("connected", false)
                    usbConfigured = intent.getBooleanExtra("configured", false)
                    reconcile()
                }
                Intent.ACTION_BATTERY_CHANGED,
                Intent.ACTION_POWER_CONNECTED,
                Intent.ACTION_POWER_DISCONNECTED,
                Intent.ACTION_SCREEN_ON,
                Intent.ACTION_SCREEN_OFF -> reconcile()
            }
        }
    }

    private val ticker = object : Runnable {
        override fun run() {
            reconcile()
            mainHandler.postDelayed(this, 5000L)
        }
    }

    fun start() {
        if (!registered) {
            val filter = IntentFilter().apply {
                addAction("android.hardware.usb.action.USB_STATE")
                addAction(Intent.ACTION_BATTERY_CHANGED)
                addAction(Intent.ACTION_POWER_CONNECTED)
                addAction(Intent.ACTION_POWER_DISCONNECTED)
                addAction(Intent.ACTION_SCREEN_ON)
                addAction(Intent.ACTION_SCREEN_OFF)
            }
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
                activity.registerReceiver(receiver, filter, Context.RECEIVER_EXPORTED)
            } else {
                @Suppress("UnspecifiedRegisterReceiverFlag")
                activity.registerReceiver(receiver, filter)
            }
            registered = true
        }
        mainHandler.removeCallbacks(ticker)
        mainHandler.post(ticker)
        reconcile()
    }

    fun stop() {
        mainHandler.removeCallbacks(ticker)
        if (registered) {
            try {
                activity.unregisterReceiver(receiver)
            } catch (_: Throwable) {}
            registered = false
        }
    }

    fun noteAgentAlive() {
        hostAliveAt = System.currentTimeMillis()
        lostSince = 0L
        reconcile()
    }

    fun handleAgentWakeIntent(intent: Intent?) {
        if (intent?.getBooleanExtra("agentWake", false) == true) {
            wakeAndDismissKeyguard()
        }
    }

    fun setStandby(newMode: String, graceSec: Int) {
        mode = newMode
        graceMs = graceSec.coerceIn(3, 600) * 1000L
        HyperDeckPrefs.setStandby(activity, mode, graceSec)
        reconcile()
    }

    fun setBrightness(v: Float) {
        mainHandler.post {
            val lp = activity.window.attributes
            lp.screenBrightness = if (v < 0f) {
                WindowManager.LayoutParams.BRIGHTNESS_OVERRIDE_NONE
            } else {
                v.coerceIn(0.01f, 1.0f)
            }
            activity.window.attributes = lp
        }
    }

    fun setOrientation(orient: String) {
        HyperDeckPrefs.setOrientation(activity, orient)
        mainHandler.post {
            activity.requestedOrientation = when (orient) {
                "portrait" -> ActivityInfo.SCREEN_ORIENTATION_SENSOR_PORTRAIT
                "auto" -> ActivityInfo.SCREEN_ORIENTATION_UNSPECIFIED
                else -> ActivityInfo.SCREEN_ORIENTATION_SENSOR_LANDSCAPE
            }
        }
    }

    fun setPinned(enabled: Boolean) {
        HyperDeckPrefs.setPinned(activity, enabled)
        mainHandler.post {
            try {
                if (enabled) activity.startLockTask() else activity.stopLockTask()
            } catch (_: Throwable) {}
        }
    }

    fun setHomeScreen(enabled: Boolean) {
        HyperDeckPrefs.setHomeScreen(activity, enabled)
        try {
            val comp = ComponentName(activity.packageName, "${activity.packageName}.HomeAlias")
            val state = if (enabled) {
                PackageManager.COMPONENT_ENABLED_STATE_ENABLED
            } else {
                PackageManager.COMPONENT_ENABLED_STATE_DISABLED
            }
            activity.packageManager.setComponentEnabledSetting(comp, state, PackageManager.DONT_KILL_APP)
        } catch (_: Throwable) {}
    }

    fun batteryJson(): String {
        val sticky = activity.registerReceiver(null, IntentFilter(Intent.ACTION_BATTERY_CHANGED))
        val levelRaw = sticky?.getIntExtra(BatteryManager.EXTRA_LEVEL, -1) ?: -1
        val scale = sticky?.getIntExtra(BatteryManager.EXTRA_SCALE, 100)?.takeIf { it > 0 } ?: 100
        val level = if (levelRaw >= 0) ((levelRaw * 100) / scale).coerceIn(0, 100) else -1
        val pluggedInt = sticky?.getIntExtra(BatteryManager.EXTRA_PLUGGED, 0) ?: 0
        val plugged = pluggedInt != 0
        val tempTenths = sticky?.getIntExtra(BatteryManager.EXTRA_TEMPERATURE, 0) ?: 0
        val tempC = tempTenths / 10.0
        val source = when (pluggedInt) {
            BatteryManager.BATTERY_PLUGGED_USB -> "usb"
            BatteryManager.BATTERY_PLUGGED_AC -> "ac"
            BatteryManager.BATTERY_PLUGGED_WIRELESS -> "wireless"
            else -> ""
        }
        val adbOn = try {
            Settings.Global.getInt(activity.contentResolver, Settings.Global.ADB_ENABLED, 0) == 1
        } catch (_: Throwable) {
            false
        }
        val usbSticky = activity.registerReceiver(null, IntentFilter("android.hardware.usb.action.USB_STATE"))
        val conn = usbSticky?.getBooleanExtra("connected", usbConnected) ?: usbConnected
        val conf = usbSticky?.getBooleanExtra("configured", usbConfigured) ?: usbConfigured

        return JSONObject().apply {
            put("level", level)
            put("plugged", plugged)
            put("temp", tempC)
            put("source", source)
            put("usb", JSONObject().apply {
                put("connected", conn)
                put("configured", conf)
                put("adb", adbOn)
            })
        }.toString()
    }

    fun wakeAndDismissKeyguard() {
        mainHandler.post {
            try {
                if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O_MR1) {
                    activity.setShowWhenLocked(true)
                    activity.setTurnScreenOn(true)
                }
                @Suppress("DEPRECATION")
                activity.window.addFlags(
                    WindowManager.LayoutParams.FLAG_SHOW_WHEN_LOCKED or
                        WindowManager.LayoutParams.FLAG_TURN_SCREEN_ON
                )
                if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
                    val km = activity.getSystemService(Context.KEYGUARD_SERVICE) as? KeyguardManager
                    km?.requestDismissKeyguard(activity, null)
                }
            } catch (_: Throwable) {}
        }
    }

    private fun reconcile() {
        val keepAwake = when (mode) {
            "off" -> true
            "power" -> {
                val sticky = activity.registerReceiver(null, IntentFilter(Intent.ACTION_BATTERY_CHANGED))
                val plugged = (sticky?.getIntExtra(BatteryManager.EXTRA_PLUGGED, 0) ?: 0) != 0
                if (plugged) {
                    lostSince = 0L
                    true
                } else {
                    if (lostSince == 0L) lostSince = System.currentTimeMillis()
                    System.currentTimeMillis() - lostSince < graceMs
                }
            }
            "data" -> {
                val alive = HyperDeckNative.nativeGetTransport() == "usb" ||
                    (System.currentTimeMillis() - hostAliveAt < 10_000L)
                if (alive) {
                    lostSince = 0L
                    true
                } else {
                    if (lostSince == 0L) lostSince = System.currentTimeMillis()
                    System.currentTimeMillis() - lostSince < graceMs
                }
            }
            else -> true
        }

        mainHandler.post {
            if (keepAwake) {
                activity.window.addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
            } else {
                activity.window.clearFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
            }
        }
    }
}
