package com.prabhat.hyperdeck.panel

import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import androidx.core.content.ContextCompat
import com.prabhat.hyperdeck.plugin.HyperDeckNative
import org.json.JSONObject

class BridgeBootReceiver : BroadcastReceiver() {
    override fun onReceive(context: Context, intent: Intent?) {
        val action = intent?.action ?: return
        if (action == Intent.ACTION_BOOT_COMPLETED || action == Intent.ACTION_MY_PACKAGE_REPLACED) {
            HyperDeckNative.ensureInitialized(context)
            val prefs = try {
                JSONObject(HyperDeckNative.nativeGetBridgePrefs())
            } catch (_: Throwable) {
                JSONObject()
            }
            if (prefs.optBoolean("clipboardEnabled", false)) {
                try {
                    ContextCompat.startForegroundService(
                        context,
                        Intent(context, ClipboardService::class.java)
                    )
                } catch (_: Throwable) {}
            }
        }
    }
}
