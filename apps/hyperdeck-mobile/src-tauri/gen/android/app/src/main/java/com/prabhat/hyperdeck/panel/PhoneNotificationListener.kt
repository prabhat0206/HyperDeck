package com.prabhat.hyperdeck.panel

import android.app.Notification
import android.content.pm.PackageManager
import android.graphics.Bitmap
import android.graphics.Canvas
import android.graphics.drawable.BitmapDrawable
import android.graphics.drawable.Icon
import android.os.Build
import android.service.notification.NotificationListenerService
import android.service.notification.StatusBarNotification
import android.util.Base64
import com.prabhat.hyperdeck.plugin.BridgeFilter
import com.prabhat.hyperdeck.plugin.HyperDeckNative
import com.prabhat.hyperdeck.plugin.HyperDeckPrefs
import org.json.JSONObject
import java.io.ByteArrayOutputStream
import java.util.concurrent.Executors

class PhoneNotificationListener : NotificationListenerService() {
    private val ioExecutor = Executors.newSingleThreadExecutor()

    override fun onListenerConnected() {
        super.onListenerConnected()
        HyperDeckNative.ensureInitialized(this)
    }

    override fun onNotificationPosted(sbn: StatusBarNotification?) {
        if (sbn == null) return
        HyperDeckNative.ensureInitialized(this)
        val pkg = sbn.packageName.orEmpty()
        if (!BridgeFilter.packageAllowed(this, pkg)) return

        val n = sbn.notification ?: return
        if ((n.flags and Notification.FLAG_GROUP_SUMMARY) != 0) return

        val extras = n.extras ?: return
        var title = extras.getCharSequence(Notification.EXTRA_TITLE)?.toString().orEmpty().trim()
        val text = (extras.getCharSequence(Notification.EXTRA_BIG_TEXT)
            ?: extras.getCharSequence(Notification.EXTRA_TEXT))?.toString().orEmpty().trim()
        if (title.isEmpty() && text.isEmpty()) return

        val category = when {
            BridgeFilter.isInCallPackage(pkg) || n.category == Notification.CATEGORY_CALL -> "call"
            n.category == Notification.CATEGORY_MESSAGE -> "message"
            n.category == Notification.CATEGORY_ALARM -> "alarm"
            else -> "message"
        }

        if (category == "call" && title.isNotEmpty()) {
            title = BridgeFilter.lookupContactName(this, title)
        }

        val dedup = "$pkg|${sbn.key}|$title|$text"
        if (!BridgeFilter.shouldSend(dedup)) return

        val appName = appLabel(pkg)
        val iconB64 = extractIconBase64(n)
        val payload = JSONObject().apply {
            put("key", sbn.key.take(128))
            put("app", appName)
            put("package", pkg)
            put("title", title)
            put("text", text)
            put("category", category)
            put("time", sbn.postTime)
            if (iconB64.isNotEmpty()) put("icon", iconB64)
        }.toString()

        ioExecutor.execute {
            val res = HyperDeckNative.nativePostBridgeNotification(payload)
            val obj = try { JSONObject(res) } catch (_: Throwable) { JSONObject() }
            if (!obj.optBoolean("ok", false)) {
                HyperDeckPrefs.setLastError(this, obj.optString("error", "Notification send failed"))
            }
        }
    }

    override fun onDestroy() {
        super.onDestroy()
        ioExecutor.shutdownNow()
    }

    private fun appLabel(pkg: String): String {
        return try {
            val pm = packageManager
            val info = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
                pm.getApplicationInfo(pkg, PackageManager.ApplicationInfoFlags.of(0))
            } else {
                @Suppress("DEPRECATION")
                pm.getApplicationInfo(pkg, 0)
            }
            pm.getApplicationLabel(info).toString().ifBlank { pkg }
        } catch (_: Throwable) {
            pkg
        }
    }

    private fun extractIconBase64(n: Notification): String {
        return try {
            val icon: Icon = n.getLargeIcon() ?: n.smallIcon ?: return ""
            val d = icon.loadDrawable(this) ?: return ""
            val size = 64
            val bmp = if (d is BitmapDrawable && d.bitmap != null) {
                Bitmap.createScaledBitmap(d.bitmap, size, size, true)
            } else {
                Bitmap.createBitmap(size, size, Bitmap.Config.ARGB_8888).also { b ->
                    val c = Canvas(b)
                    d.setBounds(0, 0, size, size)
                    d.draw(c)
                }
            }
            val baos = ByteArrayOutputStream()
            bmp.compress(Bitmap.CompressFormat.PNG, 90, baos)
            Base64.encodeToString(baos.toByteArray(), Base64.NO_WRAP)
        } catch (_: Throwable) {
            ""
        }
    }
}
