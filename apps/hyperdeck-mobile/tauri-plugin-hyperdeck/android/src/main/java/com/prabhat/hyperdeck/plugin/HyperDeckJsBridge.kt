package com.prabhat.hyperdeck.plugin

import android.app.Activity
import android.content.Intent
import android.net.Uri
import android.os.Build
import android.os.VibrationEffect
import android.os.Vibrator
import android.os.VibratorManager
import android.text.format.DateFormat
import android.view.HapticFeedbackConstants
import android.webkit.JavascriptInterface
import android.webkit.WebView
import org.json.JSONObject
import java.nio.charset.StandardCharsets
import java.security.MessageDigest

class HyperDeckJsBridge(
    private val activity: Activity,
    private val webView: WebView,
    private val bridgeKey: String,
    private val standby: StandbyController,
    private val sensors: SensorMonitor,
    private val dictation: DictationController,
    private val media: PhoneMediaMonitor,
    private val voice: VoiceTalkController,
    private val openBridgeFn: () -> Unit,
    private val openConnectionFn: () -> Unit
) {
    private fun authorized(key: String?): Boolean {
        if (key == null) return false
        return MessageDigest.isEqual(
            key.toByteArray(StandardCharsets.UTF_8),
            bridgeKey.toByteArray(StandardCharsets.UTF_8)
        )
    }

    @JavascriptInterface
    fun battery(key: String?): String =
        if (!authorized(key)) "{}" else standby.batteryJson()

    @JavascriptInterface
    fun buzz(key: String?, pattern: String?) {
        if (!authorized(key) || pattern.isNullOrBlank()) return
        val timings = pattern.split(',')
            .mapNotNull { it.trim().toLongOrNull()?.coerceAtLeast(0L) }
            .toLongArray()
        if (timings.isEmpty()) return
        val vib = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
            (activity.getSystemService(Activity.VIBRATOR_MANAGER_SERVICE) as? VibratorManager)?.defaultVibrator
        } else {
            @Suppress("DEPRECATION")
            activity.getSystemService(Activity.VIBRATOR_SERVICE) as? Vibrator
        } ?: return
        try {
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
                vib.vibrate(VibrationEffect.createWaveform(timings, -1))
            } else {
                @Suppress("DEPRECATION")
                vib.vibrate(timings, -1)
            }
        } catch (_: Throwable) {}
    }

    @JavascriptInterface
    fun haptic(key: String?) {
        if (!authorized(key)) return
        webView.post {
            webView.performHapticFeedback(
                HapticFeedbackConstants.VIRTUAL_KEY,
                HapticFeedbackConstants.FLAG_IGNORE_GLOBAL_SETTING
            )
        }
    }

    @JavascriptInterface
    fun is24Hour(key: String?): Boolean =
        if (!authorized(key)) true else DateFormat.is24HourFormat(activity)

    @JavascriptInterface
    fun pcs(key: String?): String =
        if (!authorized(key)) "[]" else HyperDeckNative.nativeGetPcsPanelJson()

    @JavascriptInterface
    fun connectionSettings(key: String?) {
        if (!authorized(key)) return
        openConnectionFn()
    }

    @JavascriptInterface
    fun selectPc(key: String?, id: String?) {
        if (!authorized(key) || id.isNullOrBlank()) return
        HyperDeckNative.nativeSelectPc(id)
    }

    @JavascriptInterface
    fun forgetPc(key: String?, id: String?) {
        if (!authorized(key) || id.isNullOrBlank()) return
        HyperDeckNative.nativeForgetPc(id)
    }

    @JavascriptInterface
    fun setBrightness(key: String?, value: Double) {
        if (!authorized(key)) return
        standby.setBrightness(value.toFloat())
    }

    @JavascriptInterface
    fun setHomeScreen(key: String?, enabled: Boolean) {
        if (!authorized(key)) return
        standby.setHomeScreen(enabled)
    }

    @JavascriptInterface
    fun setOrientation(key: String?, mode: String?) {
        if (!authorized(key)) return
        standby.setOrientation(mode ?: "landscape")
    }

    @JavascriptInterface
    fun setPinned(key: String?, enabled: Boolean) {
        if (!authorized(key)) return
        standby.setPinned(enabled)
    }

    @JavascriptInterface
    fun setVolumeKeys(key: String?, enabled: Boolean) {
        if (!authorized(key)) return
        HyperDeckPrefs.setVolumeKeys(activity, enabled)
    }

    @JavascriptInterface
    fun setStandby(key: String?, mode: String?, graceSec: Int) {
        if (!authorized(key)) return
        standby.setStandby(mode ?: "off", graceSec)
    }

    @JavascriptInterface
    fun setLanguage(key: String?, lang: String?) {
        if (!authorized(key)) return
        HyperDeckPrefs.setLanguage(activity, lang ?: "auto")
    }

    @JavascriptInterface
    fun transport(key: String?): String =
        if (!authorized(key)) "" else HyperDeckNative.nativeGetTransport()

    @JavascriptInterface
    fun sensors(key: String?): String =
        if (!authorized(key)) "{}" else sensors.snapshotJson()

    @JavascriptInterface
    fun version(key: String?): String {
        if (!authorized(key)) return ""
        return try {
            activity.packageManager.getPackageInfo(activity.packageName, 0).versionName ?: "0.10.4"
        } catch (_: Throwable) {
            "0.10.4"
        }
    }

    @JavascriptInterface
    fun canListen(key: String?): Boolean =
        if (!authorized(key)) false else dictation.available()

    @JavascriptInterface
    fun listen(key: String?, lang: String?, offline: Boolean): Int =
        if (!authorized(key)) 0 else dictation.start(lang ?: "", offline)

    @JavascriptInterface
    fun stopListening(key: String?, sessionId: Int) {
        if (!authorized(key)) return
        dictation.stop(sessionId)
    }

    @JavascriptInterface
    fun cancelListening(key: String?, sessionId: Int) {
        if (!authorized(key)) return
        dictation.cancel(sessionId)
    }

    @JavascriptInterface
    fun trackpad(key: String?, kind: String?, dx: Double, dy: Double, delta: Double) {
        if (!authorized(key) || kind.isNullOrBlank()) return
        val msg = JSONObject().apply {
            put("type", kind)
            put("dx", dx)
            put("dy", dy)
            put("delta", delta)
        }.toString()
        HyperDeckNative.nativeTrackpadSend(msg)
    }

    @JavascriptInterface
    fun canWake(key: String?): Boolean =
        if (!authorized(key)) false else HyperDeckNative.nativeCanWake()

    @JavascriptInterface
    fun wakePc(key: String?, id: String?): Boolean =
        if (!authorized(key) || id.isNullOrBlank()) false else HyperDeckNative.nativeWakePc(id)

    @JavascriptInterface
    fun openBridge(key: String?) {
        if (!authorized(key)) return
        openBridgeFn()
    }

    @JavascriptInterface
    fun phoneMedia(key: String?): String =
        if (!authorized(key)) "null" else media.currentJson()

    @JavascriptInterface
    fun phoneMediaArt(key: String?, id: String?): String =
        if (!authorized(key) || id.isNullOrBlank()) "" else media.artDataUri(id)

    @JavascriptInterface
    fun phoneMediaControl(key: String?, action: String?, ms: Long): Boolean =
        if (!authorized(key) || action.isNullOrBlank()) false else media.control(action, ms)

    @JavascriptInterface
    fun phoneAudio(key: String?): String =
        if (!authorized(key)) "null" else media.audioJson()

    @JavascriptInterface
    fun phoneVolume(key: String?, percent: Int): Boolean =
        if (!authorized(key)) false else media.setVolume(percent)

    @JavascriptInterface
    fun phoneMute(key: String?): Boolean =
        if (!authorized(key)) false else media.toggleMute()

    @JavascriptInterface
    fun openGitHubPullRequest(key: String?, repo: String?, number: Int) {
        if (!authorized(key) || repo.isNullOrBlank() || number <= 0) return
        if (!Regex("^[A-Za-z0-9._-]+/[A-Za-z0-9._-]+$").matches(repo.trim())) return
        val uri = Uri.parse("https://github.com/${repo.trim()}/pull/$number")
        activity.startActivity(Intent(Intent.ACTION_VIEW, uri))
    }

    @JavascriptInterface
    fun voiceAvailable(key: String?): Boolean =
        if (!authorized(key)) false else voice.available()

    @JavascriptInterface
    fun voiceStart(key: String?): Boolean =
        voiceStart(key, "{}")

    @JavascriptInterface
    fun voiceStart(key: String?, optionsJson: String?): Boolean =
        if (!authorized(key)) false else voice.startVoice(optionsJson ?: "{}")

    @JavascriptInterface
    fun voiceStop(key: String?): Boolean =
        voiceStop(key, "detach")

    @JavascriptInterface
    fun voiceStop(key: String?, disposition: String?): Boolean =
        if (!authorized(key)) false else voice.stopVoice(disposition ?: "detach")

    @JavascriptInterface
    fun voiceCommand(key: String?, cmdJson: String?): Boolean =
        if (!authorized(key) || cmdJson.isNullOrBlank()) false else voice.sendCommand(cmdJson)

    @JavascriptInterface
    fun voiceState(key: String?): String =
        if (!authorized(key)) "{}" else voice.stateJson()

    @JavascriptInterface
    fun voiceDevices(key: String?): String =
        if (!authorized(key)) "{}" else voice.devicesJson()

    @JavascriptInterface
    fun phoneMicStart(key: String?): Boolean =
        phoneMicStart(key, VoiceTalkController.DEFAULT_SAMPLE_RATE)

    @JavascriptInterface
    fun phoneMicStart(key: String?, sampleRateHz: Int): Boolean =
        if (!authorized(key)) false else voice.startPhoneMic(sampleRateHz)

    @JavascriptInterface
    fun phoneMicStop(key: String?): Boolean =
        if (!authorized(key)) false else voice.stopPhoneMic()
}
