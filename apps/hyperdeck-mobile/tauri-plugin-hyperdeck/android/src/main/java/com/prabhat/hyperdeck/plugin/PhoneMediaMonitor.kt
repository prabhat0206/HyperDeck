package com.prabhat.hyperdeck.plugin

import android.content.ComponentName
import android.content.Context
import android.content.pm.PackageManager
import android.graphics.Bitmap
import android.media.AudioManager
import android.media.MediaMetadata
import android.media.session.MediaController
import android.media.session.MediaSessionManager
import android.media.session.PlaybackState
import android.os.Build
import android.os.Handler
import android.os.Looper
import android.util.Base64
import org.json.JSONObject
import java.io.ByteArrayOutputStream
import java.security.MessageDigest

class PhoneMediaMonitor(
    private val context: Context,
    private val onChanged: (String) -> Unit
) {
    private val appCtx = context.applicationContext
    private val audio = appCtx.getSystemService(Context.AUDIO_SERVICE) as? AudioManager
    private val mediaMgr = appCtx.getSystemService(Context.MEDIA_SESSION_SERVICE) as? MediaSessionManager
    private val listenerComponent = ComponentName(
        appCtx.packageName,
        "${appCtx.packageName}.PhoneNotificationListener"
    )
    private val mainHandler = Handler(Looper.getMainLooper())
    private val artCache = LinkedHashMap<String, String>(8, 0.75f, true)

    private var activeController: MediaController? = null
    private var lastJson: String = "null"
    private var started = false

    private val controllerCallback = object : MediaController.Callback() {
        override fun onPlaybackStateChanged(state: PlaybackState?) = refresh()
        override fun onMetadataChanged(metadata: MediaMetadata?) = refresh()
        override fun onSessionDestroyed() = refresh()
    }

    private val sessionsListener = MediaSessionManager.OnActiveSessionsChangedListener { controllers ->
        adoptBest(controllers)
    }

    fun start() {
        if (started) return
        started = true
        try {
            mediaMgr?.addOnActiveSessionsChangedListener(sessionsListener, listenerComponent, mainHandler)
            adoptBest(mediaMgr?.getActiveSessions(listenerComponent))
        } catch (_: SecurityException) {
            publish("null")
        } catch (_: Throwable) {
            publish("null")
        }
    }

    fun stop() {
        if (!started) return
        started = false
        try {
            mediaMgr?.removeOnActiveSessionsChangedListener(sessionsListener)
        } catch (_: Throwable) {}
        try {
            activeController?.unregisterCallback(controllerCallback)
        } catch (_: Throwable) {}
        activeController = null
    }

    fun refresh() {
        if (!started) return
        try {
            adoptBest(mediaMgr?.getActiveSessions(listenerComponent))
        } catch (_: Throwable) {
            publish("null")
        }
    }

    fun currentJson(): String {
        if (!started) start()
        return lastJson
    }

    fun artDataUri(artId: String): String {
        synchronized(artCache) {
            return artCache[artId].orEmpty()
        }
    }

    fun control(action: String, ms: Long): Boolean {
        val c = activeController ?: return false
        val tc = c.transportControls
        return try {
            when (action) {
                "playpause" -> {
                    val st = c.playbackState?.state
                    if (st == PlaybackState.STATE_PLAYING) tc.pause() else tc.play()
                }
                "play" -> tc.play()
                "pause" -> tc.pause()
                "next" -> tc.skipToNext()
                "prev" -> tc.skipToPrevious()
                "seek" -> tc.seekTo(ms.coerceAtLeast(0L))
                else -> return false
            }
            true
        } catch (_: Throwable) {
            false
        }
    }

    fun audioJson(): String {
        val am = audio ?: return JSONObject().apply {
            put("volume", 0)
            put("muted", false)
            put("canControl", false)
        }.toString()
        val max = am.getStreamMaxVolume(AudioManager.STREAM_MUSIC).coerceAtLeast(1)
        val cur = am.getStreamVolume(AudioManager.STREAM_MUSIC).coerceIn(0, max)
        val muted = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.M) {
            am.isStreamMute(AudioManager.STREAM_MUSIC) || cur == 0
        } else {
            cur == 0
        }
        val pct = ((cur * 100.0) / max).toInt().coerceIn(0, 100)
        return JSONObject().apply {
            put("volume", pct)
            put("muted", muted)
            put("canControl", true)
        }.toString()
    }

    fun setVolume(percent: Int): Boolean {
        val am = audio ?: return false
        val max = am.getStreamMaxVolume(AudioManager.STREAM_MUSIC).coerceAtLeast(1)
        val target = ((percent.coerceIn(0, 100) / 100.0) * max + 0.5).toInt().coerceIn(0, max)
        return try {
            am.setStreamVolume(AudioManager.STREAM_MUSIC, target, 0)
            true
        } catch (_: Throwable) {
            false
        }
    }

    fun toggleMute(): Boolean {
        val am = audio ?: return false
        return try {
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.M) {
                val muted = am.isStreamMute(AudioManager.STREAM_MUSIC)
                am.adjustStreamVolume(
                    AudioManager.STREAM_MUSIC,
                    if (muted) AudioManager.ADJUST_UNMUTE else AudioManager.ADJUST_MUTE,
                    0
                )
            } else {
                am.setStreamVolume(AudioManager.STREAM_MUSIC, 0, 0)
            }
            true
        } catch (_: Throwable) {
            false
        }
    }

    private fun adoptBest(list: List<MediaController>?) {
        val prefs = HyperDeckNative.nativeGetBridgePrefs().let {
            try { JSONObject(it) } catch (_: Throwable) { JSONObject() }
        }
        if (prefs.optBoolean("phoneMediaEnabled", true) == false) {
            activeController?.unregisterCallback(controllerCallback)
            activeController = null
            publish("null")
            return
        }
        val valid = (list ?: emptyList()).filter { c ->
            c.packageName != appCtx.packageName && !c.metadata?.getString(MediaMetadata.METADATA_KEY_TITLE).isNullOrBlank()
        }
        val chosen = valid.firstOrNull { it.playbackState?.state == PlaybackState.STATE_PLAYING }
            ?: valid.firstOrNull()

        if (chosen?.sessionToken != activeController?.sessionToken) {
            try {
                activeController?.unregisterCallback(controllerCallback)
            } catch (_: Throwable) {}
            activeController = chosen
            try {
                chosen?.registerCallback(controllerCallback, mainHandler)
            } catch (_: Throwable) {}
        }

        if (chosen == null) {
            publish("null")
            return
        }

        val meta = chosen.metadata
        val ps = chosen.playbackState
        val title = meta?.getString(MediaMetadata.METADATA_KEY_TITLE).orEmpty()
        val artist = meta?.getString(MediaMetadata.METADATA_KEY_ARTIST)
            ?: meta?.getString(MediaMetadata.METADATA_KEY_ALBUM_ARTIST)
            ?: ""
        val album = meta?.getString(MediaMetadata.METADATA_KEY_ALBUM).orEmpty()
        val durMs = meta?.getLong(MediaMetadata.METADATA_KEY_DURATION)?.coerceAtLeast(0L) ?: 0L
        val posMs = ps?.position?.coerceAtLeast(0L) ?: 0L
        val playing = ps?.state == PlaybackState.STATE_PLAYING
        val speed = ps?.playbackSpeed?.takeIf { it > 0f } ?: 1.0f
        val canSeek = ((ps?.actions ?: 0L) and PlaybackState.ACTION_SEEK_TO) != 0L && durMs > 0L

        val bmp = meta?.getBitmap(MediaMetadata.METADATA_KEY_ALBUM_ART)
            ?: meta?.getBitmap(MediaMetadata.METADATA_KEY_ART)
            ?: meta?.getBitmap(MediaMetadata.METADATA_KEY_DISPLAY_ICON)
        val artId = if (bmp != null) cacheBitmap(bmp) else ""

        val appLabel = appLabel(chosen.packageName)
        val obj = JSONObject().apply {
            put("phone", true)
            put("app", appLabel)
            put("title", title)
            put("artist", artist)
            put("album", album)
            put("playing", playing)
            put("posMs", posMs)
            put("durMs", durMs)
            put("playbackRate", speed.toDouble())
            put("canSeek", canSeek)
            if (artId.isNotEmpty()) put("artId", artId)
        }
        publish(obj.toString())
    }

    private fun cacheBitmap(src: Bitmap): String {
        val scaled = if (src.width > 320 || src.height > 320) {
            val scale = 320f / maxOf(src.width, src.height)
            Bitmap.createScaledBitmap(
                src,
                (src.width * scale).toInt().coerceAtLeast(1),
                (src.height * scale).toInt().coerceAtLeast(1),
                true
            )
        } else {
            src
        }
        val baos = ByteArrayOutputStream()
        scaled.compress(Bitmap.CompressFormat.JPEG, 82, baos)
        val bytes = baos.toByteArray()
        val digest = MessageDigest.getInstance("SHA-256").digest(bytes)
        val id = digest.take(8).joinToString("") { "%02x".format(it) }
        val dataUri = "data:image/jpeg;base64," + Base64.encodeToString(bytes, Base64.NO_WRAP)
        synchronized(artCache) {
            if (artCache.size >= 8) {
                val oldest = artCache.keys.firstOrNull()
                if (oldest != null) artCache.remove(oldest)
            }
            artCache[id] = dataUri
        }
        return id
    }

    private fun appLabel(pkg: String): String {
        return try {
            val pm = appCtx.packageManager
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

    private fun publish(json: String) {
        if (json == lastJson) return
        lastJson = json
        mainHandler.post { onChanged(json) }
    }
}
