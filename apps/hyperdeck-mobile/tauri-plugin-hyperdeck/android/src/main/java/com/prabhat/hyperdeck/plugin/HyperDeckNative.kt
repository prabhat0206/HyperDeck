package com.prabhat.hyperdeck.plugin

import android.content.Context
import android.content.pm.PackageManager
import android.os.Build
import android.os.Handler
import android.os.Looper
import android.webkit.WebView
import androidx.webkit.WebViewCompat
import java.io.File
import java.security.SecureRandom
import android.util.Base64

object HyperDeckPrefs {
    private const val PREF_USB = "hyperdeck_usb"
    private const val PREF_UI = "hyperdeck_ui"
    private const val KEY_USB_SECRET = "usb_key"
    private const val KEY_USB_PIN = "usb_pin"
    private const val KEY_VOLUME_KEYS = "volume_keys"
    private const val KEY_PINNED = "pinned"
    private const val KEY_HOME_SCREEN = "home_screen"
    private const val KEY_ORIENTATION = "orientation"
    private const val KEY_STANDBY_MODE = "standby_mode"
    private const val KEY_STANDBY_GRACE = "standby_grace_sec"
    private const val KEY_LANGUAGE = "language"
    private const val KEY_LAST_ERR = "last_bridge_error"

    fun getOrCreateUsbKey(context: Context): String {
        val prefs = context.applicationContext.getSharedPreferences(PREF_USB, Context.MODE_PRIVATE)
        val existing = prefs.getString(KEY_USB_SECRET, null)
        if (!existing.isNullOrBlank() && existing.length >= 32) {
            return existing
        }
        val bytes = ByteArray(32)
        SecureRandom().nextBytes(bytes)
        val created = Base64.encodeToString(bytes, Base64.URL_SAFE or Base64.NO_WRAP or Base64.NO_PADDING)
        prefs.edit().putString(KEY_USB_SECRET, created).apply()
        return created
    }

    fun getUsbPin(context: Context): String {
        return context.applicationContext
            .getSharedPreferences(PREF_USB, Context.MODE_PRIVATE)
            .getString(KEY_USB_PIN, "")
            .orEmpty()
    }

    fun setUsbPin(context: Context, fp: String) {
        val clean = fp.trim().lowercase()
        if (clean.length == 64 && clean.all { it in '0'..'9' || it in 'a'..'f' }) {
            context.applicationContext
                .getSharedPreferences(PREF_USB, Context.MODE_PRIVATE)
                .edit()
                .putString(KEY_USB_PIN, clean)
                .apply()
        }
    }

    private fun uiPrefs(context: Context) =
        context.applicationContext.getSharedPreferences(PREF_UI, Context.MODE_PRIVATE)

    fun setVolumeKeys(context: Context, enabled: Boolean) =
        uiPrefs(context).edit().putBoolean(KEY_VOLUME_KEYS, enabled).apply()

    fun getVolumeKeys(context: Context): Boolean =
        uiPrefs(context).getBoolean(KEY_VOLUME_KEYS, true)

    fun setPinned(context: Context, enabled: Boolean) =
        uiPrefs(context).edit().putBoolean(KEY_PINNED, enabled).apply()

    fun getPinned(context: Context): Boolean =
        uiPrefs(context).getBoolean(KEY_PINNED, false)

    fun setHomeScreen(context: Context, enabled: Boolean) =
        uiPrefs(context).edit().putBoolean(KEY_HOME_SCREEN, enabled).apply()

    fun getHomeScreen(context: Context): Boolean =
        uiPrefs(context).getBoolean(KEY_HOME_SCREEN, false)

    fun setOrientation(context: Context, mode: String) =
        uiPrefs(context).edit().putString(KEY_ORIENTATION, mode).apply()

    fun getOrientation(context: Context): String =
        uiPrefs(context).getString(KEY_ORIENTATION, "landscape") ?: "landscape"

    fun setStandby(context: Context, mode: String, graceSec: Int) {
        uiPrefs(context).edit()
            .putString(KEY_STANDBY_MODE, mode)
            .putInt(KEY_STANDBY_GRACE, graceSec.coerceIn(3, 600))
            .apply()
    }

    fun getStandbyMode(context: Context): String =
        uiPrefs(context).getString(KEY_STANDBY_MODE, "off") ?: "off"

    fun getStandbyGraceSec(context: Context): Int =
        uiPrefs(context).getInt(KEY_STANDBY_GRACE, 30)

    fun setLanguage(context: Context, lang: String) =
        uiPrefs(context).edit().putString(KEY_LANGUAGE, lang).apply()

    fun getLanguage(context: Context): String =
        uiPrefs(context).getString(KEY_LANGUAGE, "auto") ?: "auto"

    fun setLastError(context: Context, err: String?) {
        uiPrefs(context).edit().putString(KEY_LAST_ERR, err ?: "").apply()
    }

    fun getLastError(context: Context): String =
        uiPrefs(context).getString(KEY_LAST_ERR, "") ?: ""
}

object HyperDeckNative {
    @Volatile
    private var loaded = false

    @Volatile
    private var initialized = false

    @Volatile
    var streamDispatcher: ((String, String) -> Unit)? = null

    @Volatile
    var bridgeEventDispatcher: ((String, String) -> Unit)? = null

    @Volatile
    var voiceEventDispatcher: ((String) -> Unit)? = null

    @Volatile
    var voiceAudioDispatcher: ((ByteArray) -> Unit)? = null

    private val mainHandler = Handler(Looper.getMainLooper())

    fun ensureLoaded() {
        if (!loaded) {
            synchronized(this) {
                if (!loaded) {
                    System.loadLibrary("hyperdeck_mobile_lib")
                    loaded = true
                }
            }
        }
    }

    fun ensureInitialized(context: Context, webView: WebView? = null) {
        ensureLoaded()
        if (initialized) return
        synchronized(this) {
            if (initialized) return
            val appCtx = context.applicationContext
            val dataDir = File(appCtx.filesDir, "hyperdeck").apply { mkdirs() }.absolutePath
            val usbKey = HyperDeckPrefs.getOrCreateUsbKey(appCtx)
            val usbPin = HyperDeckPrefs.getUsbPin(appCtx)
            val appVersion = try {
                if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
                    appCtx.packageManager.getPackageInfo(
                        appCtx.packageName,
                        PackageManager.PackageInfoFlags.of(0)
                    ).versionName ?: "0.10.4"
                } else {
                    @Suppress("DEPRECATION")
                    appCtx.packageManager.getPackageInfo(appCtx.packageName, 0).versionName ?: "0.10.4"
                }
            } catch (_: Throwable) {
                "0.10.4"
            }
            val model = listOfNotNull(
                Build.MANUFACTURER?.takeIf { it.isNotBlank() },
                Build.MODEL?.takeIf { it.isNotBlank() }
            ).joinToString(" ").ifBlank { "Android" }

            val wvPkg = try {
                WebViewCompat.getCurrentWebViewPackage(appCtx)
            } catch (_: Throwable) {
                null
            }
            val webViewVer = if (wvPkg != null) {
                "${wvPkg.packageName}/${wvPkg.versionName ?: "0"}"
            } else {
                webView?.settings?.userAgentString?.let { ua ->
                    Regex("Chrome/([0-9.]+)").find(ua)?.groupValues?.getOrNull(1)?.let { "com.android.webview/$it" }
                } ?: "com.android.webview/0"
            }

            nativeInit(dataDir, usbKey, usbPin, appVersion, model, webViewVer)
            initialized = true
        }
    }

    fun onUsbPinUpdated(context: Context, pin: String) {
        HyperDeckPrefs.setUsbPin(context, pin)
        if (loaded && initialized) {
            nativeSetUsbPin(pin)
        }
    }

    @JvmStatic
    fun onNativeStreamEvent(event: String, data: String) {
        val dispatch = streamDispatcher ?: return
        mainHandler.post { dispatch(event, data) }
    }

    @JvmStatic
    fun onNativeBridgeEvent(event: String, data: String) {
        bridgeEventDispatcher?.invoke(event, data)
    }

    @JvmStatic
    fun onNativeVoiceEvent(json: String) {
        voiceEventDispatcher?.invoke(json)
    }

    @JvmStatic
    fun onNativeVoiceAudio(pcm: ByteArray) {
        voiceAudioDispatcher?.invoke(pcm)
    }

    external fun nativeInit(
        dataDir: String,
        usbKey: String,
        usbPin: String,
        appVersion: String,
        deviceModel: String,
        webViewVersion: String
    )

    external fun nativeSetUsbPin(pin: String)

    external fun nativeProxyHttp(
        method: String,
        pathAndQuery: String,
        headersJson: String,
        body: ByteArray?
    ): ByteArray

    external fun nativeSetAppPaused(paused: Boolean)

    external fun nativeTrackpadSend(jsonMsg: String)

    external fun nativeGetConnectionSnapshot(): String

    external fun nativeGetPcsPanelJson(): String

    external fun nativeGetTransport(): String

    external fun nativeGetDeviceId(): String

    external fun nativeGetUsbKey(): String

    external fun nativeSelectPc(id: String): Boolean

    external fun nativeForgetPc(id: String): Boolean

    external fun nativeCanWake(): Boolean

    external fun nativeWakePc(id: String): Boolean

    external fun nativePairFromLink(rawLink: String): String

    external fun nativePairManual(
        host: String,
        port: Int,
        fingerprint: String,
        code: String
    ): String

    external fun nativeDiscoverLan(port: Int, localIpsCsv: String): String

    external fun nativePostBridgeClipboard(text: String): String

    external fun nativePostBridgeNotification(payloadJson: String): String

    external fun nativeGetBridgePrefs(): String

    external fun nativeSetBridgePrefs(prefsJson: String)

    external fun nativeVoiceStart(optionsJson: String): Boolean

    external fun nativeVoiceStop(disposition: String): Boolean

    external fun nativeVoiceCommand(cmdJson: String): Boolean

    external fun nativeVoiceSendPcm(pcm: ByteArray)

    external fun nativePhoneMicStart(sampleRateHz: Int): Boolean

    external fun nativePhoneMicStop(): Boolean

    external fun nativePhoneMicSendPcm(pcm: ByteArray)
}
