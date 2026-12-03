package com.prabhat.hyperdeck.plugin

import android.Manifest
import android.content.ClipboardManager
import android.content.Context
import android.content.pm.PackageManager
import android.graphics.Color
import android.graphics.Typeface
import android.graphics.drawable.GradientDrawable
import android.net.ConnectivityManager
import android.net.LinkProperties
import android.os.Bundle
import android.text.InputType
import android.util.Size
import android.view.Gravity
import android.view.View
import android.view.ViewGroup
import android.widget.Button
import android.widget.EditText
import android.widget.LinearLayout
import android.widget.ScrollView
import android.widget.TextView
import android.widget.Toast
import androidx.appcompat.app.AppCompatActivity
import androidx.camera.core.CameraSelector
import androidx.camera.core.ImageAnalysis
import androidx.camera.core.ImageProxy
import androidx.camera.core.Preview
import androidx.camera.lifecycle.ProcessCameraProvider
import androidx.camera.view.PreviewView
import androidx.core.app.ActivityCompat
import androidx.core.content.ContextCompat
import com.google.zxing.BarcodeFormat
import com.google.zxing.BinaryBitmap
import com.google.zxing.DecodeHintType
import com.google.zxing.MultiFormatReader
import com.google.zxing.PlanarYUVLuminanceSource
import com.google.zxing.common.HybridBinarizer
import org.json.JSONArray
import org.json.JSONObject
import java.net.Inet4Address
import java.util.concurrent.Executors

class PairingScannerActivity : AppCompatActivity() {
    companion object {
        const val EXTRA_PAIR_LINK = "pair_link"
        private const val REQ_CAMERA = 5101
    }

    private val bgColor = Color.parseColor("#0B111E")
    private val cardColor = Color.parseColor("#131D30")
    private val strokeColor = Color.parseColor("#23324D")
    private val accentColor = Color.parseColor("#14B8A6")
    private val textColor = Color.parseColor("#F1F5F9")
    private val mutedColor = Color.parseColor("#94A3B8")
    private val dangerColor = Color.parseColor("#EF4444")

    private lateinit var statusView: TextView
    private lateinit var pcsContainer: LinearLayout
    private lateinit var discoveredContainer: LinearLayout
    private lateinit var previewBox: PreviewView
    private lateinit var scanToggleBtn: Button
    private lateinit var linkInput: EditText
    private lateinit var hostInput: EditText
    private lateinit var portInput: EditText
    private lateinit var fpInput: EditText
    private lateinit var codeInput: EditText

    private val cameraExecutor = Executors.newSingleThreadExecutor()
    private val ioExecutor = Executors.newSingleThreadExecutor()
    private var cameraActive = false
    private var handlingScan = false

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        HyperDeckNative.ensureInitialized(this)
        buildUi()
        refreshPcs()

        val initialLink = intent?.getStringExtra(EXTRA_PAIR_LINK)
        if (!initialLink.isNullOrBlank()) {
            linkInput.setText(initialLink)
            claimLink(initialLink)
        }
    }

    override fun onDestroy() {
        super.onDestroy()
        stopCamera()
        cameraExecutor.shutdownNow()
        ioExecutor.shutdownNow()
    }

    private fun dp(v: Int): Int = (v * resources.displayMetrics.density).toInt()

    private fun cardDrawable(fill: Int = cardColor, stroke: Int = strokeColor, radiusDp: Int = 16): GradientDrawable {
        return GradientDrawable().apply {
            setColor(fill)
            setStroke(dp(1), stroke)
            cornerRadius = dp(radiusDp).toFloat()
        }
    }

    private fun styledBtn(label: String, primary: Boolean = false, danger: Boolean = false, onClick: () -> Unit): Button {
        val fill = when {
            primary -> accentColor
            danger -> Color.parseColor("#3B1620")
            else -> Color.parseColor("#1B2840")
        }
        val fg = when {
            primary -> Color.parseColor("#042F2E")
            danger -> Color.parseColor("#FDA4AF")
            else -> textColor
        }
        return Button(this).apply {
            text = label
            isAllCaps = false
            setTextColor(fg)
            textSize = 14f
            typeface = Typeface.DEFAULT_BOLD
            background = cardDrawable(fill, if (danger) dangerColor else strokeColor, 12)
            setPadding(dp(14), dp(10), dp(14), dp(10))
            setOnClickListener { onClick() }
        }
    }

    private fun buildUi() {
        val scroll = ScrollView(this).apply {
            setBackgroundColor(bgColor)
            isFillViewport = true
        }
        val root = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(dp(18), dp(28), dp(18), dp(28))
        }
        scroll.addView(root)
        setContentView(scroll)

        val topRow = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
        }
        val title = TextView(this).apply {
            text = "Wi-Fi Pairing & Computers"
            setTextColor(textColor)
            textSize = 20f
            typeface = Typeface.DEFAULT_BOLD
            layoutParams = LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f)
        }
        val closeBtn = styledBtn("Done") { finish() }
        topRow.addView(title)
        topRow.addView(closeBtn)
        root.addView(topRow)

        statusView = TextView(this).apply {
            setTextColor(mutedColor)
            textSize = 13f
            setPadding(0, dp(8), 0, dp(12))
        }
        root.addView(statusView)

        // Paired PCs card
        val pcsCard = makeSectionCard("Paired Computers")
        pcsContainer = LinearLayout(this).apply { orientation = LinearLayout.VERTICAL }
        pcsCard.addView(pcsContainer)
        root.addView(pcsCard)

        // QR Scanner & Link card
        val qrCard = makeSectionCard("Pair via QR Code or Link")
        previewBox = PreviewView(this).apply {
            layoutParams = LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT,
                dp(220)
            ).apply { bottomMargin = dp(10) }
            visibility = View.GONE
        }
        qrCard.addView(previewBox)

        val qrBtns = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
        }
        scanToggleBtn = styledBtn("Scan QR Code", primary = true) {
            if (cameraActive) stopCamera() else startQrScan()
        }.apply {
            layoutParams = LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f).apply {
                marginEnd = dp(8)
            }
        }
        val pasteBtn = styledBtn("Paste Link") {
            val cm = getSystemService(Context.CLIPBOARD_SERVICE) as? ClipboardManager
            val clip = cm?.primaryClip?.getItemAt(0)?.coerceToText(this)?.toString().orEmpty().trim()
            if (clip.isNotBlank()) {
                linkInput.setText(clip)
                claimLink(clip)
            } else {
                toast("Clipboard is empty")
            }
        }.apply {
            layoutParams = LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f)
        }
        qrBtns.addView(scanToggleBtn)
        qrBtns.addView(pasteBtn)
        qrCard.addView(qrBtns)

        linkInput = makeInput("hyperdeck://pair/#v=1&...", InputType.TYPE_CLASS_TEXT)
        qrCard.addView(linkInput)
        qrCard.addView(styledBtn("Pair with Link") {
            claimLink(linkInput.text.toString())
        }.apply {
            layoutParams = LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT,
                ViewGroup.LayoutParams.WRAP_CONTENT
            ).apply { topMargin = dp(8) }
        })
        root.addView(qrCard)

        // LAN Discovery card
        val lanCard = makeSectionCard("Discover on Local Wi-Fi")
        lanCard.addView(styledBtn("Scan Local Network (Port 8766)") {
            scanLan()
        }.apply {
            layoutParams = LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT,
                ViewGroup.LayoutParams.WRAP_CONTENT
            ).apply { bottomMargin = dp(8) }
        })
        discoveredContainer = LinearLayout(this).apply { orientation = LinearLayout.VERTICAL }
        lanCard.addView(discoveredContainer)
        root.addView(lanCard)

        // Manual Host card
        val manualCard = makeSectionCard("Manual Pairing")
        hostInput = makeInput("Host IP (e.g. 192.168.1.25)", InputType.TYPE_CLASS_TEXT)
        portInput = makeInput("Port (8766)", InputType.TYPE_CLASS_NUMBER).apply { setText("8766") }
        fpInput = makeInput("64-char TLS Fingerprint (from certificate)", InputType.TYPE_CLASS_TEXT)
        codeInput = makeInput("One-time pairing code", InputType.TYPE_CLASS_TEXT)
        manualCard.addView(hostInput)
        manualCard.addView(portInput)
        manualCard.addView(fpInput)
        manualCard.addView(codeInput)
        manualCard.addView(styledBtn("Connect & Pair", primary = true) {
            val host = hostInput.text.toString().trim()
            val port = portInput.text.toString().trim().toIntOrNull() ?: 8766
            val fp = fpInput.text.toString().trim()
            val code = codeInput.text.toString().trim()
            if (host.isBlank() || fp.length != 64 || code.isBlank()) {
                toast("Enter host, 64-char fingerprint, and pairing code")
                return@styledBtn
            }
            setStatus("Pairing with $host:$port...")
            ioExecutor.execute {
                val res = HyperDeckNative.nativePairManual(host, port, fp, code)
                handlePairResult(res)
            }
        }.apply {
            layoutParams = LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT,
                ViewGroup.LayoutParams.WRAP_CONTENT
            ).apply { topMargin = dp(10) }
        })
        root.addView(manualCard)
    }

    private fun makeSectionCard(header: String): LinearLayout {
        return LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            background = cardDrawable()
            setPadding(dp(14), dp(14), dp(14), dp(14))
            layoutParams = LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT,
                ViewGroup.LayoutParams.WRAP_CONTENT
            ).apply { bottomMargin = dp(14) }
            addView(TextView(context).apply {
                text = header
                setTextColor(textColor)
                textSize = 15f
                typeface = Typeface.DEFAULT_BOLD
                setPadding(0, 0, 0, dp(8))
            })
        }
    }

    private fun makeInput(hintText: String, inputTypeFlag: Int): EditText {
        return EditText(this).apply {
            hint = hintText
            setHintTextColor(mutedColor)
            setTextColor(textColor)
            textSize = 13.5f
            inputType = inputTypeFlag
            background = cardDrawable(Color.parseColor("#0D1524"), strokeColor, 10)
            setPadding(dp(12), dp(10), dp(12), dp(10))
            layoutParams = LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT,
                ViewGroup.LayoutParams.WRAP_CONTENT
            ).apply { topMargin = dp(8) }
        }
    }

    private fun setStatus(msg: String) {
        runOnUiThread { statusView.text = msg }
    }

    private fun toast(msg: String) {
        runOnUiThread { Toast.makeText(this, msg, Toast.LENGTH_SHORT).show() }
    }

    private fun refreshPcs() {
        val snap = try {
            JSONObject(HyperDeckNative.nativeGetConnectionSnapshot())
        } catch (_: Throwable) {
            JSONObject()
        }
        val transport = snap.optString("transport", "none")
        val activeName = if (snap.isNull("activePcName")) "" else snap.optString("activePcName", "")
        statusView.text = when (transport) {
            "usb" -> "Connected over USB (ADB reverse)${if (activeName.isNotBlank()) " · Active Wi-Fi fallback: $activeName" else ""}"
            "wifi" -> "Connected over Wi-Fi · $activeName"
            else -> "Not connected — plug in USB or scan QR code from HyperDeck Settings"
        }

        pcsContainer.removeAllViews()
        val pcs = snap.optJSONArray("pcs") ?: JSONArray()
        if (pcs.length() == 0) {
            pcsContainer.addView(TextView(this).apply {
                text = "No paired computers yet."
                setTextColor(mutedColor)
                textSize = 13f
            })
            return
        }
        for (i in 0 until pcs.length()) {
            val pc = pcs.optJSONObject(i) ?: continue
            val id = pc.optString("id")
            val name = pc.optString("name", id)
            val active = pc.optBoolean("active", false)
            val hosts = pc.optJSONArray("hosts")?.let { arr ->
                (0 until arr.length()).map { arr.optString(it) }.joinToString(", ")
            }.orEmpty()
            val port = pc.optInt("port", 8766)

            val row = LinearLayout(this).apply {
                orientation = LinearLayout.VERTICAL
                background = cardDrawable(
                    if (active) Color.parseColor("#112A32") else Color.parseColor("#0D1524"),
                    if (active) accentColor else strokeColor,
                    12
                )
                setPadding(dp(12), dp(10), dp(12), dp(10))
                layoutParams = LinearLayout.LayoutParams(
                    ViewGroup.LayoutParams.MATCH_PARENT,
                    ViewGroup.LayoutParams.WRAP_CONTENT
                ).apply { topMargin = dp(8) }
            }
            row.addView(TextView(this).apply {
                text = if (active) "$name (Active)" else name
                setTextColor(textColor)
                textSize = 14f
                typeface = Typeface.DEFAULT_BOLD
            })
            row.addView(TextView(this).apply {
                text = "$hosts:$port"
                setTextColor(mutedColor)
                textSize = 12f
                setPadding(0, dp(2), 0, dp(8))
            })
            val actions = LinearLayout(this).apply { orientation = LinearLayout.HORIZONTAL }
            if (!active) {
                actions.addView(styledBtn("Use", primary = true) {
                    HyperDeckNative.nativeSelectPc(id)
                    refreshPcs()
                }.apply {
                    layoutParams = LinearLayout.LayoutParams(
                        ViewGroup.LayoutParams.WRAP_CONTENT,
                        ViewGroup.LayoutParams.WRAP_CONTENT
                    ).apply { marginEnd = dp(8) }
                })
            }
            actions.addView(styledBtn("Wake") {
                val ok = HyperDeckNative.nativeWakePc(id)
                toast(if (ok) "Sent Wake-on-LAN packet" else "No MAC address stored for $name")
            }.apply {
                layoutParams = LinearLayout.LayoutParams(
                    ViewGroup.LayoutParams.WRAP_CONTENT,
                    ViewGroup.LayoutParams.WRAP_CONTENT
                ).apply { marginEnd = dp(8) }
            })
            actions.addView(styledBtn("Forget", danger = true) {
                HyperDeckNative.nativeForgetPc(id)
                refreshPcs()
            })
            row.addView(actions)
            pcsContainer.addView(row)
        }
    }

    private fun claimLink(raw: String) {
        val trimmed = raw.trim()
        if (trimmed.isBlank()) {
            toast("Paste or scan a pairing link first")
            return
        }
        setStatus("Pairing over Wi-Fi...")
        ioExecutor.execute {
            val res = HyperDeckNative.nativePairFromLink(trimmed)
            handlePairResult(res)
        }
    }

    private fun handlePairResult(resJson: String) {
        runOnUiThread {
            val obj = try { JSONObject(resJson) } catch (_: Throwable) { JSONObject() }
            if (obj.optBoolean("ok", false)) {
                stopCamera()
                refreshPcs()
                toast("Paired successfully!")
            } else {
                val err = obj.optString("error", "Pairing failed")
                setStatus("Pairing error: $err")
                toast(err)
            }
        }
    }

    private fun scanLan() {
        val ips = localIpv4Addresses()
        if (ips.isEmpty()) {
            toast("Connect to Wi-Fi first to scan local network")
            return
        }
        setStatus("Scanning local Wi-Fi subnet for HyperDeck...")
        ioExecutor.execute {
            val json = HyperDeckNative.nativeDiscoverLan(8766, ips.joinToString(","))
            runOnUiThread {
                discoveredContainer.removeAllViews()
                val arr = try { JSONArray(json) } catch (_: Throwable) { JSONArray() }
                if (arr.length() == 0) {
                    setStatus("No HyperDeck agents found on port 8766")
                    discoveredContainer.addView(TextView(this).apply {
                        text = "No HyperDeck servers found. Make sure Wi-Fi pairing is enabled in HyperDeck Settings."
                        setTextColor(mutedColor)
                        textSize = 12.5f
                    })
                    return@runOnUiThread
                }
                setStatus("Found ${arr.length()} HyperDeck host(s)")
                for (i in 0 until arr.length()) {
                    val item = arr.optJSONObject(i) ?: continue
                    val host = item.optString("host")
                    val port = item.optInt("port", 8766)
                    val name = item.optString("name")
                    val check = item.optString("check")
                    val fp = item.optString("fingerprint")

                    val btn = styledBtn("$name ($host) · Check: $check") {
                        hostInput.setText(host)
                        portInput.setText(port.toString())
                        fpInput.setText(fp)
                        codeInput.requestFocus()
                        toast("Filled host & fingerprint. Enter pairing code from Settings.")
                    }.apply {
                        layoutParams = LinearLayout.LayoutParams(
                            ViewGroup.LayoutParams.MATCH_PARENT,
                            ViewGroup.LayoutParams.WRAP_CONTENT
                        ).apply { topMargin = dp(6) }
                    }
                    discoveredContainer.addView(btn)
                }
            }
        }
    }

    private fun localIpv4Addresses(): List<String> {
        val cm = getSystemService(Context.CONNECTIVITY_SERVICE) as? ConnectivityManager ?: return emptyList()
        val net = cm.activeNetwork ?: return emptyList()
        val lp: LinkProperties = cm.getLinkProperties(net) ?: return emptyList()
        return lp.linkAddresses.mapNotNull { la ->
            val addr = la.address
            if (addr is Inet4Address && !addr.isLoopbackAddress) addr.hostAddress else null
        }
    }

    private fun startQrScan() {
        val granted = ContextCompat.checkSelfPermission(this, Manifest.permission.CAMERA) ==
            PackageManager.PERMISSION_GRANTED
        if (!granted) {
            ActivityCompat.requestPermissions(this, arrayOf(Manifest.permission.CAMERA), REQ_CAMERA)
            return
        }
        cameraActive = true
        handlingScan = false
        previewBox.visibility = View.VISIBLE
        scanToggleBtn.text = "Stop Camera"

        val future = ProcessCameraProvider.getInstance(this)
        future.addListener({
            val provider = try { future.get() } catch (_: Throwable) { return@addListener }
            val preview = Preview.Builder().build().also {
                it.setSurfaceProvider(previewBox.surfaceProvider)
            }
            val reader = MultiFormatReader().apply {
                setHints(mapOf(DecodeHintType.POSSIBLE_FORMATS to listOf(BarcodeFormat.QR_CODE)))
            }
            @Suppress("DEPRECATION")
            val analysis = ImageAnalysis.Builder()
                .setTargetResolution(Size(960, 720))
                .setBackpressureStrategy(ImageAnalysis.STRATEGY_KEEP_ONLY_LATEST)
                .build()
            analysis.setAnalyzer(cameraExecutor) { image ->
                decodeQrFrame(reader, image)
            }
            try {
                provider.unbindAll()
                provider.bindToLifecycle(this, CameraSelector.DEFAULT_BACK_CAMERA, preview, analysis)
            } catch (t: Throwable) {
                setStatus("Camera unavailable: ${t.message}")
                stopCamera()
            }
        }, ContextCompat.getMainExecutor(this))
    }

    private fun decodeQrFrame(reader: MultiFormatReader, image: ImageProxy) {
        try {
            if (!cameraActive || handlingScan) return
            val yPlane = image.planes.firstOrNull() ?: return
            val buf = yPlane.buffer
            val data = ByteArray(buf.remaining())
            buf.get(data)
            val src = PlanarYUVLuminanceSource(
                data,
                image.width,
                image.height,
                0,
                0,
                image.width,
                image.height,
                false
            )
            val bitmap = BinaryBitmap(HybridBinarizer(src))
            val result = reader.decodeWithState(bitmap)
            val text = result?.text.orEmpty().trim()
            if (text.contains("fp=") && text.contains("c=")) {
                handlingScan = true
                runOnUiThread {
                    linkInput.setText(text)
                    claimLink(text)
                }
            }
        } catch (_: Throwable) {
            // Frame without QR code
        } finally {
            reader.reset()
            image.close()
        }
    }

    private fun stopCamera() {
        cameraActive = false
        runOnUiThread {
            previewBox.visibility = View.GONE
            if (::scanToggleBtn.isInitialized) scanToggleBtn.text = "Scan QR Code"
            try {
                ProcessCameraProvider.getInstance(this).get().unbindAll()
            } catch (_: Throwable) {}
        }
    }

    override fun onRequestPermissionsResult(requestCode: Int, permissions: Array<out String>, grantResults: IntArray) {
        super.onRequestPermissionsResult(requestCode, permissions, grantResults)
        if (requestCode == REQ_CAMERA) {
            if (grantResults.firstOrNull() == PackageManager.PERMISSION_GRANTED) {
                startQrScan()
            } else {
                toast("Camera permission denied")
            }
        }
    }
}
