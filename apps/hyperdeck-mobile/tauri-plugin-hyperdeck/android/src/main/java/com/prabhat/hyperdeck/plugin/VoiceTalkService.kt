package com.prabhat.hyperdeck.plugin

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.Context
import android.content.Intent
import android.content.pm.ServiceInfo
import android.os.Build
import android.os.IBinder
import androidx.core.app.NotificationCompat
import androidx.core.content.ContextCompat

class VoiceTalkService : Service() {
    companion object {
        private const val CHANNEL_ID = "hyperdeck_voice"
        private const val NOTIF_ID = 9002

        const val ACTION_START = "com.prabhat.hyperdeck.voice.START"
        const val ACTION_UPDATE = "com.prabhat.hyperdeck.voice.UPDATE"
        const val ACTION_TOGGLE_MUTE = "com.prabhat.hyperdeck.voice.TOGGLE_MUTE"
        const val ACTION_STOP = "com.prabhat.hyperdeck.voice.STOP"

        const val EXTRA_TITLE = "title"
        const val EXTRA_SUBTITLE = "subtitle"
        const val EXTRA_MUTED = "muted"

        @Volatile
        private var running = false

        fun start(context: Context, title: String, subtitle: String, muted: Boolean) {
            val appCtx = context.applicationContext
            val intent = Intent(appCtx, VoiceTalkService::class.java).apply {
                action = ACTION_START
                putExtra(EXTRA_TITLE, title)
                putExtra(EXTRA_SUBTITLE, subtitle)
                putExtra(EXTRA_MUTED, muted)
            }
            try {
                ContextCompat.startForegroundService(appCtx, intent)
            } catch (_: Throwable) {}
        }

        fun update(context: Context, title: String, subtitle: String, muted: Boolean) {
            if (!running) return
            val appCtx = context.applicationContext
            val intent = Intent(appCtx, VoiceTalkService::class.java).apply {
                action = ACTION_UPDATE
                putExtra(EXTRA_TITLE, title)
                putExtra(EXTRA_SUBTITLE, subtitle)
                putExtra(EXTRA_MUTED, muted)
            }
            try {
                appCtx.startService(intent)
            } catch (_: Throwable) {}
        }

        fun stop(context: Context) {
            running = false
            val appCtx = context.applicationContext
            try {
                appCtx.stopService(Intent(appCtx, VoiceTalkService::class.java))
            } catch (_: Throwable) {}
        }
    }

    private var currentTitle = "HyperDeck Voice"
    private var currentSubtitle = "Listening..."
    private var currentMuted = false

    override fun onBind(intent: Intent?): IBinder? = null

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        intent?.getStringExtra(EXTRA_TITLE)?.takeIf { it.isNotBlank() }?.let { currentTitle = it }
        intent?.getStringExtra(EXTRA_SUBTITLE)?.takeIf { it.isNotBlank() }?.let { currentSubtitle = it }
        if (intent?.hasExtra(EXTRA_MUTED) == true) {
            currentMuted = intent.getBooleanExtra(EXTRA_MUTED, currentMuted)
        }

        when (intent?.action) {
            ACTION_STOP -> {
                goForeground(currentTitle, currentSubtitle, currentMuted)
                VoiceTalkController.current()?.stopFromNotification()
                running = false
                stopForegroundCompat()
                stopSelf()
                return START_NOT_STICKY
            }
            ACTION_TOGGLE_MUTE -> {
                goForeground(currentTitle, currentSubtitle, currentMuted)
                VoiceTalkController.current()?.toggleMuteFromNotification()
                return START_NOT_STICKY
            }
            else -> {
                goForeground(currentTitle, currentSubtitle, currentMuted)
                return START_NOT_STICKY
            }
        }
    }

    override fun onDestroy() {
        running = false
        super.onDestroy()
    }

    private fun stopForegroundCompat() {
        try {
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.N) {
                stopForeground(STOP_FOREGROUND_REMOVE)
            } else {
                @Suppress("DEPRECATION")
                stopForeground(true)
            }
        } catch (_: Throwable) {}
    }

    private fun goForeground(title: String, subtitle: String, muted: Boolean) {
        val nm = getSystemService(Context.NOTIFICATION_SERVICE) as? NotificationManager
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O && nm != null) {
            val ch = NotificationChannel(
                CHANNEL_ID,
                "HyperDeck Voice Talk",
                NotificationManager.IMPORTANCE_LOW
            ).apply {
                setShowBadge(false)
            }
            nm.createNotificationChannel(ch)
        }

        val launchIntent = packageManager.getLaunchIntentForPackage(packageName)?.apply {
            addFlags(Intent.FLAG_ACTIVITY_SINGLE_TOP or Intent.FLAG_ACTIVITY_REORDER_TO_FRONT)
        }
        val contentPi = launchIntent?.let {
            PendingIntent.getActivity(
                this,
                100,
                it,
                PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT
            )
        }

        val mutePi = PendingIntent.getService(
            this,
            101,
            Intent(this, VoiceTalkService::class.java).apply { action = ACTION_TOGGLE_MUTE },
            PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT
        )
        val stopPi = PendingIntent.getService(
            this,
            102,
            Intent(this, VoiceTalkService::class.java).apply { action = ACTION_STOP },
            PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT
        )

        val smallIcon = resources.getIdentifier("ic_hyperdeck_tile", "drawable", packageName)
            .takeIf { it != 0 }
            ?: applicationInfo.icon.takeIf { it != 0 }
            ?: android.R.drawable.ic_btn_speak_now

        val builder = NotificationCompat.Builder(this, CHANNEL_ID)
            .setSmallIcon(smallIcon)
            .setContentTitle(title)
            .setContentText(if (muted) "Muted · $subtitle" else subtitle)
            .setOngoing(true)
            .setOnlyAlertOnce(true)
            .setCategory(NotificationCompat.CATEGORY_CALL)
            .addAction(0, if (muted) "Unmute" else "Mute", mutePi)
            .addAction(0, "Stop", stopPi)

        if (contentPi != null) {
            builder.setContentIntent(contentPi)
        }

        val notif: Notification = builder.build()
        try {
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
                startForeground(NOTIF_ID, notif, ServiceInfo.FOREGROUND_SERVICE_TYPE_MICROPHONE)
            } else {
                startForeground(NOTIF_ID, notif)
            }
            running = true
        } catch (_: Throwable) {
            running = false
            stopSelf()
        }
    }
}
