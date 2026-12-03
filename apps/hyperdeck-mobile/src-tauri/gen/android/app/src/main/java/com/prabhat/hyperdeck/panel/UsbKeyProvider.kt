package com.prabhat.hyperdeck.panel

import android.content.ContentProvider
import android.content.ContentValues
import android.database.Cursor
import android.database.MatrixCursor
import android.net.Uri
import android.os.Binder
import android.os.Process
import com.prabhat.hyperdeck.plugin.HyperDeckNative
import com.prabhat.hyperdeck.plugin.HyperDeckPrefs

class UsbKeyProvider : ContentProvider() {
    override fun onCreate(): Boolean = true

    private fun checkCaller(): Boolean {
        val uid = Binder.getCallingUid()
        return uid == Process.SHELL_UID || uid == Process.ROOT_UID || uid == Process.myUid()
    }

    override fun query(
        uri: Uri,
        projection: Array<out String>?,
        selection: String?,
        selectionArgs: Array<out String>?,
        sortOrder: String?
    ): Cursor? {
        if (!checkCaller()) throw SecurityException("Unauthorized caller")
        val ctx = context ?: return null
        if (uri.path == "/key") {
            val key = HyperDeckPrefs.getOrCreateUsbKey(ctx)
            return MatrixCursor(arrayOf("key")).apply {
                addRow(arrayOf(key))
            }
        }
        return null
    }

    override fun insert(uri: Uri, values: ContentValues?): Uri? {
        if (!checkCaller()) throw SecurityException("Unauthorized caller")
        val ctx = context ?: return null
        if (uri.path == "/pin") {
            val fp = values?.getAsString("fp")?.trim().orEmpty()
            if (fp.length == 64 && fp.all { it in '0'..'9' || it in 'a'..'f' || it in 'A'..'F' }) {
                HyperDeckNative.onUsbPinUpdated(ctx, fp)
                return uri
            }
        }
        return null
    }

    override fun getType(uri: Uri): String? = null
    override fun delete(uri: Uri, selection: String?, selectionArgs: Array<out String>?): Int = 0
    override fun update(uri: Uri, values: ContentValues?, selection: String?, selectionArgs: Array<out String>?): Int = 0
}
