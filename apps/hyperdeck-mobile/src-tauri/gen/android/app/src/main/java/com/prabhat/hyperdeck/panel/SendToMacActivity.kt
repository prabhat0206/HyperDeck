package com.prabhat.hyperdeck.panel

import android.content.Intent
import android.os.Bundle
import android.widget.Toast
import androidx.appcompat.app.AppCompatActivity
import com.prabhat.hyperdeck.plugin.HyperDeckNative
import com.prabhat.hyperdeck.plugin.PairingScannerActivity

class SendToMacActivity : AppCompatActivity() {
    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        HyperDeckNative.ensureInitialized(this)

        val shared = intent?.getStringExtra(Intent.EXTRA_TEXT).orEmpty().trim()
        if (shared.contains("fp=") && shared.contains("c=") &&
            (shared.startsWith("hyperdeck://pair") || shared.startsWith("phonebox://pair") || shared.contains("/pair"))
        ) {
            startActivity(
                Intent(this, PairingScannerActivity::class.java).apply {
                    putExtra(PairingScannerActivity.EXTRA_PAIR_LINK, shared)
                }
            )
            finish()
            return
        }

        if (shared.isNotBlank()) {
            ClipboardService.sendTextToMac(this, shared) { ok, err ->
                runOnUiThread {
                    Toast.makeText(
                        this,
                        if (ok) "Sent to Mac clipboard" else (err ?: "Could not reach paired Mac"),
                        Toast.LENGTH_SHORT
                    ).show()
                    finish()
                }
            }
        } else {
            finish()
        }
    }
}
