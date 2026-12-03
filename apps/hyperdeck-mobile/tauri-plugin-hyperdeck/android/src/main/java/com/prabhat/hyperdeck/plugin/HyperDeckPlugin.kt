package com.prabhat.hyperdeck.plugin

import android.app.Activity
import android.content.Intent
import android.content.pm.PackageManager
import android.net.ConnectivityManager
import android.net.LinkProperties
import android.os.Handler
import android.os.Looper
import android.util.Base64
import android.view.KeyEvent
import android.webkit.WebResourceRequest
import android.webkit.WebResourceResponse
import android.webkit.WebView
import android.webkit.WebViewClient
import androidx.webkit.WebViewCompat
import androidx.webkit.WebViewFeature
import app.tauri.annotation.Command
import app.tauri.annotation.InvokeArg
import app.tauri.annotation.TauriPlugin
import app.tauri.plugin.Invoke
import app.tauri.plugin.JSArray
import app.tauri.plugin.JSObject
import app.tauri.plugin.Plugin
import org.json.JSONArray
import org.json.JSONObject
import java.io.ByteArrayInputStream
import java.lang.ref.WeakReference
import java.net.Inet4Address
import java.nio.ByteBuffer
import java.security.SecureRandom
import java.util.Locale
import java.util.concurrent.Executors

@InvokeArg
internal class PcIdInvokeArgs {
    lateinit var id: String
}

@InvokeArg
internal class PairLinkInvokeArgs {
    lateinit var link: String
}

@InvokeArg
internal class PairManualInvokeArgs {
    lateinit var host: String
    var port: Int = 8766
    lateinit var fingerprint: String
    lateinit var code: String
}

@InvokeArg
internal class DiscoverInvokeArgs {
    var port: Int? = null
}

@InvokeArg
internal class BridgePrefsInvokeArgs {
    var clipboardEnabled: Boolean? = null
    var notificationsEnabled: Boolean? = null
    var allApps: Boolean? = null
    var allowedApps: List<String>? = null
    var phoneMediaEnabled: Boolean? = null
}

@TauriPlugin
class HyperDeckPlugin(private val activity: Activity) : Plugin(activity) {
    companion object {
        @Volatile
        private var instance: WeakReference<HyperDeckPlugin>? = null

        fun current(): HyperDeckPlugin? = instance?.get()
    }

    private val mainHandler = Handler(Looper.getMainLooper())
    private val ioExecutor = Executors.newSingleThreadExecutor()
    private val bridgeKey: String = run {
        val b = ByteArray(24)
        SecureRandom().nextBytes(b)
        Base64.encodeToString(b, Base64.URL_SAFE or Base64.NO_WRAP or Base64.NO_PADDING)
    }

    private lateinit var standby: StandbyController
    private lateinit var sensors: SensorMonitor
    private lateinit var dictation: DictationController
    private lateinit var mediaMonitor: PhoneMediaMonitor
    private lateinit var voice: VoiceTalkController
    private var webViewRef: WeakReference<WebView>? = null

    override fun load(webView: WebView) {
        super.load(webView)
        instance = WeakReference(this)
        webViewRef = WeakReference(webView)

        HyperDeckNative.ensureInitialized(activity, webView)

        standby = StandbyController(activity)
        sensors = SensorMonitor(activity) { kind, value ->
            val jsVal = if (value is Boolean) value.toString() else value.toString()
            evalJs("window.onAndroidSensor && window.onAndroidSensor(${JSONObject.quote(kind)}, $jsVal)")
        }
        dictation = DictationController(activity) { kind, text, sessionId ->
            evalJs("window.onAndroidSpeech && window.onAndroidSpeech(${JSONObject.quote(kind)}, ${JSONObject.quote(text)}, $sessionId)")
        }
        mediaMonitor = PhoneMediaMonitor(activity) { json ->
            evalJs("window.onPhoneMedia && window.onPhoneMedia(${JSONObject.quote(json)})")
        }
        voice = VoiceTalkController(activity) { json ->
            evalJs("window.onOpenClawVoice && window.onOpenClawVoice(${JSONObject.quote(json)})")
        }

        HyperDeckNative.streamDispatcher = { event, data ->
            if (event == "state") standby.noteAgentAlive()
            evalJs("window.onAgentStream && window.onAgentStream(${JSONObject.quote(event)}, ${JSONObject.quote(data)})")
        }
        HyperDeckNative.voiceEventDispatcher = { json ->
            voice.handleServerEvent(json)
        }
        HyperDeckNative.voiceAudioDispatcher = { pcm ->
            voice.enqueuePlaybackAudio(pcm)
        }

        val initJs = buildInitScript()
        if (WebViewFeature.isFeatureSupported(WebViewFeature.DOCUMENT_START_SCRIPT)) {
            WebViewCompat.addDocumentStartJavaScript(
                webView,
                initJs,
                setOf("https://tauri.localhost", "http://tauri.localhost")
            )
        }

        val jsBridge = HyperDeckJsBridge(
            activity = activity,
            webView = webView,
            bridgeKey = bridgeKey,
            standby = standby,
            sensors = sensors,
            dictation = dictation,
            media = mediaMonitor,
            voice = voice,
            openBridgeFn = { activity.startActivity(Intent(activity, BridgeSettingsActivity::class.java)) },
            openConnectionFn = { activity.startActivity(Intent(activity, PairingScannerActivity::class.java)) }
        )
        webView.addJavascriptInterface(jsBridge, "Android")

        val prevClient = WebViewCompat.getWebViewClient(webView)
        webView.webViewClient = object : WebViewClient() {
            override fun shouldInterceptRequest(view: WebView, request: WebResourceRequest): WebResourceResponse? {
                val url = request.url
                val path = url.path.orEmpty()
                if ((url.host == "tauri.localhost" || url.host == "appassets.androidplatform.net") &&
                    path.startsWith("/agent/")
                ) {
                    val pq = buildString {
                        append(path)
                        val q = url.encodedQuery
                        if (!q.isNullOrEmpty()) {
                            append('?')
                            append(q)
                        }
                    }
                    return proxyThroughRust(request.method, pq, request.requestHeaders)
                }
                return prevClient.shouldInterceptRequest(view, request)
            }

            override fun shouldOverrideUrlLoading(view: WebView, request: WebResourceRequest): Boolean {
                if (!request.isForMainFrame) return false
                val u = request.url
                val scheme = u.scheme?.lowercase().orEmpty()
                if ((scheme == "http" || scheme == "https") && u.host != "tauri.localhost") {
                    activity.startActivity(Intent(Intent.ACTION_VIEW, u))
                    return true
                }
                return prevClient.shouldOverrideUrlLoading(view, request)
            }

            override fun onPageStarted(view: WebView, url: String, favicon: android.graphics.Bitmap?) {
                prevClient.onPageStarted(view, url, favicon)
                if (url.startsWith("https://tauri.localhost") || url.startsWith("http://tauri.localhost")) {
                    view.evaluateJavascript(initJs, null)
                }
            }

            override fun onPageFinished(view: WebView, url: String) {
                prevClient.onPageFinished(view, url)
            }

            @Suppress("DEPRECATION")
            override fun onReceivedError(
                view: WebView,
                request: WebResourceRequest,
                error: android.webkit.WebResourceError
            ) {
                prevClient.onReceivedError(view, request, error)
            }

            override fun onReceivedSslError(
                view: WebView?,
                handler: android.webkit.SslErrorHandler?,
                error: android.net.http.SslError?
            ) {
                prevClient.onReceivedSslError(view, handler, error)
            }
        }

        standby.handleAgentWakeIntent(activity.intent)
        standby.setOrientation(HyperDeckPrefs.getOrientation(activity))
        standby.start()
        sensors.start()
        mediaMonitor.start()
        handleDeepLinkIntent(activity.intent)
    }

    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        if (::standby.isInitialized) {
            standby.handleAgentWakeIntent(intent)
        }
        handleDeepLinkIntent(intent)
    }

    fun onActivityResume() {
        HyperDeckNative.nativeSetAppPaused(false)
        if (::standby.isInitialized) standby.start()
        if (::sensors.isInitialized) sensors.start()
        if (::mediaMonitor.isInitialized) mediaMonitor.start()
        if (::voice.isInitialized) voice.appPaused = false
        evalJs("window.onAppPause && window.onAppPause(false)")
    }

    fun onActivityPause() {
        HyperDeckNative.nativeSetAppPaused(true)
        if (::sensors.isInitialized) sensors.stop()
        if (::standby.isInitialized) standby.stop()
        if (::voice.isInitialized) voice.appPaused = true
        evalJs("window.onAppPause && window.onAppPause(true)")
    }

    fun onActivityDestroy() {
        HyperDeckNative.voiceEventDispatcher = null
        HyperDeckNative.voiceAudioDispatcher = null
        if (::voice.isInitialized) voice.destroy()
        if (::dictation.isInitialized) dictation.destroy()
        if (::mediaMonitor.isInitialized) mediaMonitor.stop()
        ioExecutor.shutdownNow()
    }

    fun onVolumeKey(keyCode: Int): Boolean {
        if (!HyperDeckPrefs.getVolumeKeys(activity)) return false
        return when (keyCode) {
            KeyEvent.KEYCODE_VOLUME_UP -> {
                evalJs("window.onAndroidKey && window.onAndroidKey('prev')")
                true
            }
            KeyEvent.KEYCODE_VOLUME_DOWN -> {
                evalJs("window.onAndroidKey && window.onAndroidKey('next')")
                true
            }
            else -> false
        }
    }

    fun onPanelBackPressed(): Boolean {
        evalJs("window.onAndroidBack && window.onAndroidBack()")
        return true
    }

    fun onPermissionsResult(requestCode: Int, grantResults: IntArray) {
        if (requestCode == DictationController.REQ_RECORD_AUDIO && ::dictation.isInitialized) {
            dictation.onPermissionResult(grantResults.firstOrNull() == PackageManager.PERMISSION_GRANTED)
        } else if (requestCode == VoiceTalkController.REQ_VOICE_RECORD_AUDIO && ::voice.isInitialized) {
            voice.onPermissionResult(grantResults.firstOrNull() == PackageManager.PERMISSION_GRANTED)
        }
    }

    private fun handleDeepLinkIntent(intent: Intent?) {
        val data = intent?.data ?: return
        val s = data.toString()
        val isPair = s.startsWith("hyperdeck://pair") ||
            s.startsWith("phonebox://pair") ||
            (data.host == "ersinkoc.github.io" && data.path?.contains("/pair") == true)
        if (isPair) {
            activity.startActivity(
                Intent(activity, PairingScannerActivity::class.java).apply {
                    putExtra(PairingScannerActivity.EXTRA_PAIR_LINK, s)
                }
            )
        }
    }

    private fun buildInitScript(): String {
        val langs = JSONArray().apply {
            val locales = activity.resources.configuration.locales
            for (i in 0 until locales.size()) {
                val loc: Locale = locales[i]
                put(loc.toLanguageTag())
            }
        }
        return "if(window.top===window){window.__phoneboxKey=${JSONObject.quote(bridgeKey)};window.__phoneboxLanguages=${langs};}"
    }

    private fun proxyThroughRust(
        method: String,
        pathAndQuery: String,
        headers: Map<String, String>?
    ): WebResourceResponse {
        val hdrJson = JSONObject().apply {
            headers?.forEach { (k, v) -> put(k, v) }
        }.toString()
        val packed = HyperDeckNative.nativeProxyHttp(method, pathAndQuery, hdrJson, null)
        if (packed.size < 4) {
            return WebResourceResponse(
                "application/json",
                "utf-8",
                503,
                "Service Unavailable",
                emptyMap(),
                ByteArrayInputStream("""{"error":"proxy error"}""".toByteArray())
            )
        }
        val bb = ByteBuffer.wrap(packed)
        val metaLen = bb.int.coerceIn(0, packed.size - 4)
        val metaStr = String(packed, 4, metaLen, Charsets.UTF_8)
        val meta = try { JSONObject(metaStr) } catch (_: Throwable) { JSONObject() }
        val status = meta.optInt("status", 500)
        val contentType = meta.optString("contentType", "application/octet-stream")
        val mime = contentType.substringBefore(';').trim().ifEmpty { "application/octet-stream" }
        val charset = if (contentType.contains("charset=", ignoreCase = true)) {
            contentType.substringAfter("charset=").substringBefore(';').trim()
        } else {
            "utf-8"
        }

        val respHeaders = LinkedHashMap<String, String>()
        val hArr = meta.optJSONArray("headers")
        if (hArr != null) {
            for (i in 0 until hArr.length()) {
                val pair = hArr.optJSONArray(i) ?: continue
                if (pair.length() >= 2) {
                    respHeaders[pair.optString(0)] = pair.optString(1)
                }
            }
        }
        val bodyOffset = 4 + metaLen
        val bodyLen = (packed.size - bodyOffset).coerceAtLeast(0)
        val reason = when (status) {
            200 -> "OK"
            204 -> "No Content"
            400 -> "Bad Request"
            401 -> "Unauthorized"
            403 -> "Forbidden"
            404 -> "Not Found"
            409 -> "Conflict"
            503 -> "Service Unavailable"
            else -> "OK"
        }
        val stream = if (status == 204 || status == 304 || bodyLen == 0) {
            ByteArrayInputStream(ByteArray(0))
        } else {
            ByteArrayInputStream(packed, bodyOffset, bodyLen)
        }
        return WebResourceResponse(mime, charset, status, reason, respHeaders, stream)
    }

    private fun evalJs(script: String) {
        val wv = webViewRef?.get() ?: return
        mainHandler.post { wv.evaluateJavascript(script, null) }
    }

    @Command
    fun getConnectionState(invoke: Invoke) {
        val snap = JSONObject(HyperDeckNative.nativeGetConnectionSnapshot())
        invoke.resolve(JSObject(snap.toString()))
    }

    @Command
    fun getPairedPcs(invoke: Invoke) {
        val snap = JSONObject(HyperDeckNative.nativeGetConnectionSnapshot())
        val out = JSObject()
        out.put("pcs", JSArray(snap.optJSONArray("pcs")?.toString() ?: "[]"))
        invoke.resolve(out)
    }

    @Command
    fun selectPc(invoke: Invoke) {
        val args = invoke.parseArgs(PcIdInvokeArgs::class.java)
        val ok = HyperDeckNative.nativeSelectPc(args.id)
        invoke.resolve(JSObject().apply { put("ok", ok) })
    }

    @Command
    fun forgetPc(invoke: Invoke) {
        val args = invoke.parseArgs(PcIdInvokeArgs::class.java)
        val ok = HyperDeckNative.nativeForgetPc(args.id)
        invoke.resolve(JSObject().apply { put("ok", ok) })
    }

    @Command
    fun pairFromLink(invoke: Invoke) {
        val args = invoke.parseArgs(PairLinkInvokeArgs::class.java)
        ioExecutor.execute {
            val res = HyperDeckNative.nativePairFromLink(args.link)
            invoke.resolve(JSObject(res))
        }
    }

    @Command
    fun pairManual(invoke: Invoke) {
        val args = invoke.parseArgs(PairManualInvokeArgs::class.java)
        ioExecutor.execute {
            val res = HyperDeckNative.nativePairManual(args.host, args.port, args.fingerprint, args.code)
            invoke.resolve(JSObject(res))
        }
    }

    @Command
    fun discoverHosts(invoke: Invoke) {
        val args = invoke.parseArgs(DiscoverInvokeArgs::class.java)
        val port = args.port ?: 8766
        ioExecutor.execute {
            val cm = activity.getSystemService(android.content.Context.CONNECTIVITY_SERVICE) as? ConnectivityManager
            val lp: LinkProperties? = cm?.activeNetwork?.let { cm.getLinkProperties(it) }
            val ips = lp?.linkAddresses?.mapNotNull { la ->
                val a = la.address
                if (a is Inet4Address && !a.isLoopbackAddress) a.hostAddress else null
            } ?: emptyList()
            val arrJson = HyperDeckNative.nativeDiscoverLan(port, ips.joinToString(","))
            invoke.resolve(JSObject().apply { put("hosts", JSArray(arrJson)) })
        }
    }

    @Command
    fun openBridgeSettings(invoke: Invoke) {
        activity.startActivity(Intent(activity, BridgeSettingsActivity::class.java))
        invoke.resolve(JSObject().apply { put("ok", true) })
    }

    @Command
    fun openConnectionSettings(invoke: Invoke) {
        activity.startActivity(Intent(activity, PairingScannerActivity::class.java))
        invoke.resolve(JSObject().apply { put("ok", true) })
    }

    @Command
    fun getBridgePrefs(invoke: Invoke) {
        invoke.resolve(JSObject(HyperDeckNative.nativeGetBridgePrefs()))
    }

    @Command
    fun setBridgePrefs(invoke: Invoke) {
        val args = invoke.parseArgs(BridgePrefsInvokeArgs::class.java)
        val obj = JSONObject().apply {
            args.clipboardEnabled?.let { put("clipboardEnabled", it) }
            args.notificationsEnabled?.let { put("notificationsEnabled", it) }
            args.allApps?.let { put("allApps", it) }
            args.allowedApps?.let { put("allowedApps", JSONArray(it)) }
            args.phoneMediaEnabled?.let { put("phoneMediaEnabled", it) }
        }
        HyperDeckNative.nativeSetBridgePrefs(obj.toString())
        invoke.resolve(JSObject(HyperDeckNative.nativeGetBridgePrefs()))
    }
}
