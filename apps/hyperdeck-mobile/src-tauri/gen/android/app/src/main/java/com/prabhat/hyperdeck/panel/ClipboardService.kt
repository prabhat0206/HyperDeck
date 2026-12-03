package com.prabhat.hyperdeck.panel

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.ClipData
import android.content.ClipboardManager
import android.content.Context
import android.content.Intent
import android.content.pm.ServiceInfo
import android.os.Build
import android.os.Handler
import android.os.IBinder
import android.os.Looper
import androidx.core.app.NotificationCompat
import com.prabhat.hyperdeck.plugin.HyperDeckNative
import com.prabhat.hyperdeck.plugin.HyperDeckPrefs
import org.json.JSONObject
import java.util.concurrent.Executors

class ClipboardService : Service() {
    companion object {
        private const val CHANNEL_ID = "hyperdeck_bridge"
        private const val NOTIF_ID = 9001
        private const val MAX_TEXT_CHARS = 250_000

        @Volatile
        private var lastRemoteClip = ""
        @Volatile
        private var lastRemoteAt = 0L

        fun sendTextToMac(context: Context, rawText: String, onDone: ((Boolean, String?) -> Unit)? = null) {
            val text = if (rawText.length > MAX_TEXT_CHARS) rawText.substring(0, MAX_TEXT_CHARS) else rawText
            if (text.isBlank()) {
                onDone?.invoke(false, "Empty clipboard")
                return
            }
            HyperDeckNative.ensureInitialized(context.applicationContext)
            Executors.newSingleThreadExecutor().execute {
                val res = HyperDeckNative.nativePostBridgeClipboard(text)
                val obj = try { JSONObject(res) } catch (_: Throwable) { JSONObject() }
                val ok = obj.optBoolean("ok", false)
                val err = if (ok) null else obj.optString("error", "Failed")
                HyperDeckPrefs.setLastError(context.applicationContext, err)
                onDone?.invoke(ok, err)
            }
        }
    }

    private val mainHandler = Handler(Looper.getMainLooper())
    private val ioExecutor = Executors.newSingleThreadExecutor()
    private var clipboard: ClipboardManager? = null
    private var lastLocalSent = ""

    private val clipListener = ClipboardManager.OnPrimaryClipChangedListener {
        val prefs = try { JSONObject(HyperDeckNative.nativeGetBridgePrefs()) } catch (_: Throwable) { JSONObject() }
        if (!prefs.optBoolean("clipboardEnabled", false)) return@OnPrimaryClipChangedListener
        val text = clipboard?.primaryClip?.getItemAt(0)?.coerceToText(this)?.toString().orEmpty()
        if (text.isBlank()) return@OnPrimaryClipChangedListener
        if (text == lastRemoteClip && System.currentTimeMillis() - lastRemoteAt < 4000L) {
            return@OnPrimaryClipChangedListener
        }
        if (text == lastLocalSent) return@OnPrimaryClipChangedListener
        lastLocalSent = text
        ioExecutor.execute {
            val res = HyperDeckNative.nativePostBridgeClipboard(
                if (text.length > MAX_TEXT_CHARS) text.substring(0, MAX_TEXT_CHARS) else text
            )
            val obj = try { JSONObject(res) } catch (_: Throwable) { JSONObject() }
            if (!obj.optBoolean("ok", false)) {
                HyperDeckPrefs.setLastError(this, obj.optString("error", "Clipboard sync failed"))
            } else {
                HyperDeckPrefs.setLastError(this, null)
            }
        }
    }

    override fun onCreate() {
        super.onCreate()
        HyperDeckNative.ensureInitialized(this)
        goForeground()

        clipboard = getSystemService(Context.CLIPBOARD_SERVICE) as? ClipboardManager
        clipboard?.addPrimaryClipChangedListener(clipListener)

        HyperDeckNative.bridgeEventDispatcher = { event, data ->
            if (event == "clipboard") {
                val text = try { JSONObject(data).optString("text", "") } catch (_: Throwable) { "" }
                if (text.isNotEmpty()) {
                    mainHandler.post {
                        lastRemoteClip = text
                        lastRemoteAt = System.currentTimeMillis()
                        lastLocalSent = text
                        clipboard?.setPrimaryClip(ClipData.newPlainText("HyperDeck", text))
                    }
                }
            }
        }
    }

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        val prefs = try { JSONObject(HyperDeckNative.nativeGetBridgePrefs()) } catch (_: Throwable) { JSONObject() }
        if (!prefs.optBoolean("clipboardEnabled", false)) {
            stopSelf()
            return START_NOT_STICKY
        }
        return START_STICKY
    }

    override fun onDestroy() {
        super.onDestroy()
        try {
            clipboard?.removePrimaryClipChangedListener(clipListener)
        } catch (_: Throwable) {}
        HyperDeckNative.bridgeEventDispatcher = null
        ioExecutor.shutdownNow()
    }

    override fun onBind(intent: Intent?): IBinder? = null

    private fun goForeground() {
        val nm = getSystemService(Context.NOTIFICATION_SERVICE) as? NotificationManager
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O && nm != null) {
            val ch = NotificationChannel(
                CHANNEL_ID,
                "HyperDeck Phone Bridge",
                NotificationManager.IMPORTANCE_LOW
            )
            nm.createNotificationChannel(ch)
        }
        val pi = PendingIntent.getActivity(
            this,
            0,
            Intent(this, MainActivity::class.java),
            PendingIntent.FLAG_IMMUTABLE
        )
        val notif: Notification = NotificationCompat.Builder(this, CHANNEL_ID)
            .setSmallIcon(R.drawable.ic_hyperdeck_tile)
            .setContentTitle("HyperDeck Phone Bridge")
            .setContentText("Syncing clipboard with your paired Mac")
            .setContentIntent(pi)
            .setOngoing(true)
            .build()

        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.UPSIDE_DOWN_CAKE) {
            startForeground(NOTIF_ID, notif, ServiceInfo.FOREGROUND_SERVICE_TYPE_SPECIAL_USE)
        } else {
            startForeground(NOTIF_ID, notif)
        }
    }
}
