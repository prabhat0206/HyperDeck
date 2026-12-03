package com.prabhat.hyperdeck.panel

import android.content.ClipboardManager
import android.content.Context
import android.os.Bundle
import android.widget.Toast
import androidx.appcompat.app.AppCompatActivity

class ReadClipboardActivity : AppCompatActivity() {
    private var sent = false

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
    }

    override fun onWindowFocusChanged(hasFocus: Boolean) {
        super.onWindowFocusChanged(hasFocus)
        if (!hasFocus || sent) return
        sent = true
        val cm = getSystemService(Context.CLIPBOARD_SERVICE) as? ClipboardManager
        val text = cm?.primaryClip?.getItemAt(0)?.coerceToText(this)?.toString().orEmpty()
        if (text.isBlank()) {
            Toast.makeText(this, "Clipboard is empty", Toast.LENGTH_SHORT).show()
            finish()
            return
        }
        ClipboardService.sendTextToMac(this, text) { ok, err ->
            runOnUiThread {
                Toast.makeText(
                    this,
                    if (ok) "Sent clipboard to Mac" else (err ?: "Could not reach Mac"),
                    Toast.LENGTH_SHORT
                ).show()
                finish()
            }
        }
    }
}
