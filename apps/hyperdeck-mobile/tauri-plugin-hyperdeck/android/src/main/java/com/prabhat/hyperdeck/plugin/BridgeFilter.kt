package com.prabhat.hyperdeck.plugin

import android.Manifest
import android.content.Context
import android.content.pm.PackageManager
import android.database.Cursor
import android.net.Uri
import android.provider.ContactsContract
import androidx.core.content.ContextCompat
import org.json.JSONObject

object BridgeFilter {
    private val inCallUis = setOf(
        "com.android.incallui",
        "com.samsung.android.incallui",
        "com.google.android.dialer",
        "com.android.dialer"
    )

    private val seenKeys = LinkedHashMap<String, Long>(64, 0.75f, true)

    fun packageAllowed(context: Context, pkg: String): Boolean {
        if (pkg.isBlank() || pkg == context.packageName) return false
        val prefs = try {
            JSONObject(HyperDeckNative.nativeGetBridgePrefs())
        } catch (_: Throwable) {
            JSONObject()
        }
        if (!prefs.optBoolean("notificationsEnabled", false)) return false
        if (prefs.optBoolean("allApps", true)) return true
        val arr = prefs.optJSONArray("allowedApps") ?: return false
        for (i in 0 until arr.length()) {
            if (arr.optString(i) == pkg) return true
        }
        return false
    }

    fun isInCallPackage(pkg: String): Boolean = inCallUis.contains(pkg)

    fun shouldSend(dedupKey: String, nowMs: Long = System.currentTimeMillis()): Boolean {
        synchronized(seenKeys) {
            val prev = seenKeys[dedupKey]
            if (prev != null && nowMs - prev < 1500L) {
                return false
            }
            if (seenKeys.size >= 64) {
                val oldest = seenKeys.keys.firstOrNull()
                if (oldest != null) seenKeys.remove(oldest)
            }
            seenKeys[dedupKey] = nowMs
            return true
        }
    }

    fun lookupContactName(context: Context, rawPhoneOrTitle: String): String {
        val granted = ContextCompat.checkSelfPermission(
            context,
            Manifest.permission.READ_CONTACTS
        ) == PackageManager.PERMISSION_GRANTED
        if (!granted) return rawPhoneOrTitle

        val trimmed = rawPhoneOrTitle.trim()
        if (trimmed.isBlank()) return rawPhoneOrTitle
        val digits = trimmed.filter { it.isDigit() || it == '+' }
        if (digits.length < 4) return rawPhoneOrTitle

        val uri = Uri.withAppendedPath(
            ContactsContract.PhoneLookup.CONTENT_FILTER_URI,
            Uri.encode(digits)
        )
        var cursor: Cursor? = null
        return try {
            cursor = context.contentResolver.query(
                uri,
                arrayOf(ContactsContract.PhoneLookup.DISPLAY_NAME),
                null,
                null,
                null
            )
            if (cursor != null && cursor.moveToFirst()) {
                val name = cursor.getString(0)
                if (!name.isNullOrBlank()) name else rawPhoneOrTitle
            } else {
                rawPhoneOrTitle
            }
        } catch (_: Throwable) {
            rawPhoneOrTitle
        } finally {
            cursor?.close()
        }
    }
}
