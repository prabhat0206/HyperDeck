package com.prabhat.hyperdeck.plugin

import android.Manifest
import android.content.ComponentName
import android.content.Intent
import android.content.pm.ApplicationInfo
import android.content.pm.PackageManager
import android.graphics.Color
import android.graphics.Typeface
import android.graphics.drawable.GradientDrawable
import android.os.Build
import android.os.Bundle
import android.provider.Settings
import android.text.TextUtils
import android.view.Gravity
import android.view.ViewGroup
import android.widget.Button
import android.widget.CheckBox
import android.widget.LinearLayout
import android.widget.ScrollView
import android.widget.Switch
import android.widget.TextView
import android.widget.Toast
import androidx.appcompat.app.AppCompatActivity
import androidx.core.app.ActivityCompat
import androidx.core.content.ContextCompat
import org.json.JSONArray
import org.json.JSONObject

class BridgeSettingsActivity : AppCompatActivity() {
    companion object {
        private const val REQ_CONTACTS = 5201
        private const val REQ_NOTIF_POST = 5202
    }

    private val bgColor = Color.parseColor("#0B111E")
    private val cardColor = Color.parseColor("#131D30")
    private val strokeColor = Color.parseColor("#23324D")
    private val accentColor = Color.parseColor("#14B8A6")
    private val textColor = Color.parseColor("#F1F5F9")
    private val mutedColor = Color.parseColor("#94A3B8")
    private val goodColor = Color.parseColor("#22C55E")
    private val warnColor = Color.parseColor("#F59E0B")

    private lateinit var accessStatus: TextView
    private lateinit var connStatus: TextView
    private lateinit var clipSwitch: Switch
    private lateinit var notifSwitch: Switch
    private lateinit var allAppsSwitch: Switch
    private lateinit var mediaSwitch: Switch
    private lateinit var appsBox: LinearLayout

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        HyperDeckNative.ensureInitialized(this)
        buildUi()
    }

    override fun onResume() {
        super.onResume()
        refreshState()
    }

    private fun dp(v: Int): Int = (v * resources.displayMetrics.density).toInt()

    private fun cardDrawable(fill: Int = cardColor, stroke: Int = strokeColor, radiusDp: Int = 16): GradientDrawable {
        return GradientDrawable().apply {
            setColor(fill)
            setStroke(dp(1), stroke)
            cornerRadius = dp(radiusDp).toFloat()
        }
    }

    private fun styledBtn(label: String, primary: Boolean = false, onClick: () -> Unit): Button {
        return Button(this).apply {
            text = label
            isAllCaps = false
            setTextColor(if (primary) Color.parseColor("#042F2E") else textColor)
            textSize = 14f
            typeface = Typeface.DEFAULT_BOLD
            background = cardDrawable(if (primary) accentColor else Color.parseColor("#1B2840"), strokeColor, 12)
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

        val headerRow = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
        }
        headerRow.addView(TextView(this).apply {
            text = "Phone Bridge"
            setTextColor(textColor)
            textSize = 20f
            typeface = Typeface.DEFAULT_BOLD
            layoutParams = LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f)
        })
        headerRow.addView(styledBtn("Done") { finish() })
        root.addView(headerRow)

        connStatus = TextView(this).apply {
            setTextColor(mutedColor)
            textSize = 13f
            setPadding(0, dp(8), 0, dp(12))
        }
        root.addView(connStatus)

        // Clipboard Card
        val clipCard = makeCard("Clipboard Sync")
        clipSwitch = Switch(this).apply {
            text = "Share clipboard with paired Mac"
            setTextColor(textColor)
            textSize = 14f
            setOnCheckedChangeListener { _, checked ->
                updateBridgePref("clipboardEnabled", checked)
                if (checked && Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
                    if (ContextCompat.checkSelfPermission(this@BridgeSettingsActivity, Manifest.permission.POST_NOTIFICATIONS) != PackageManager.PERMISSION_GRANTED) {
                        ActivityCompat.requestPermissions(this@BridgeSettingsActivity, arrayOf(Manifest.permission.POST_NOTIFICATIONS), REQ_NOTIF_POST)
                    }
                }
                syncClipboardService(checked)
            }
        }
        clipCard.addView(clipSwitch)
        clipCard.addView(TextView(this).apply {
            text = "Runs a persistent background service so copying text on your phone or Mac syncs both ways."
            setTextColor(mutedColor)
            textSize = 12f
            setPadding(0, dp(6), 0, 0)
        })
        root.addView(clipCard)

        // Notifications Card
        val notifCard = makeCard("Notifications & Phone Media")
        accessStatus = TextView(this).apply {
            textSize = 13f
            setPadding(0, 0, 0, dp(8))
        }
        notifCard.addView(accessStatus)

        notifCard.addView(styledBtn("Open Notification Access Settings", primary = true) {
            try {
                startActivity(Intent(Settings.ACTION_NOTIFICATION_LISTENER_SETTINGS))
            } catch (_: Throwable) {
                startActivity(Intent(Settings.ACTION_SETTINGS))
            }
        }.apply {
            layoutParams = LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT,
                ViewGroup.LayoutParams.WRAP_CONTENT
            ).apply { bottomMargin = dp(10) }
        })

        notifSwitch = Switch(this).apply {
            text = "Forward phone notifications to Mac"
            setTextColor(textColor)
            textSize = 14f
            setOnCheckedChangeListener { _, checked -> updateBridgePref("notificationsEnabled", checked) }
        }
        mediaSwitch = Switch(this).apply {
            text = "Share phone Now Playing with panel"
            setTextColor(textColor)
            textSize = 14f
            setPadding(0, dp(10), 0, 0)
            setOnCheckedChangeListener { _, checked -> updateBridgePref("phoneMediaEnabled", checked) }
        }
        notifCard.addView(notifSwitch)
        notifCard.addView(mediaSwitch)

        notifCard.addView(styledBtn("Allow Contacts for Caller Names") {
            val granted = ContextCompat.checkSelfPermission(this, Manifest.permission.READ_CONTACTS) == PackageManager.PERMISSION_GRANTED
            if (granted) {
                Toast.makeText(this, "Contacts permission already granted", Toast.LENGTH_SHORT).show()
            } else {
                ActivityCompat.requestPermissions(this, arrayOf(Manifest.permission.READ_CONTACTS), REQ_CONTACTS)
            }
        }.apply {
            layoutParams = LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT,
                ViewGroup.LayoutParams.WRAP_CONTENT
            ).apply { topMargin = dp(10) }
        })
        root.addView(notifCard)

        // App filter card
        val appsCard = makeCard("App Notification Filter")
        allAppsSwitch = Switch(this).apply {
            text = "Forward from all apps"
            setTextColor(textColor)
            textSize = 14f
            setOnCheckedChangeListener { _, checked ->
                updateBridgePref("allApps", checked)
                appsBox.visibility = if (checked) ViewGroup.GONE else ViewGroup.VISIBLE
            }
        }
        appsCard.addView(allAppsSwitch)
        appsBox = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(0, dp(8), 0, 0)
        }
        appsCard.addView(appsBox)
        root.addView(appsCard)
    }

    private fun makeCard(titleText: String): LinearLayout {
        return LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            background = cardDrawable()
            setPadding(dp(14), dp(14), dp(14), dp(14))
            layoutParams = LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT,
                ViewGroup.LayoutParams.WRAP_CONTENT
            ).apply { bottomMargin = dp(14) }
            addView(TextView(context).apply {
                text = titleText
                setTextColor(textColor)
                textSize = 15f
                typeface = Typeface.DEFAULT_BOLD
                setPadding(0, 0, 0, dp(8))
            })
        }
    }

    private fun notificationAccessGranted(): Boolean {
        val enabled = Settings.Secure.getString(contentResolver, "enabled_notification_listeners").orEmpty()
        val target = ComponentName(packageName, "$packageName.PhoneNotificationListener").flattenToString()
        val shortTarget = ComponentName(packageName, ".PhoneNotificationListener").flattenToString()
        return enabled.split(':').any { TextUtils.equals(it, target) || TextUtils.equals(it, shortTarget) }
    }

    private fun refreshState() {
        val snap = try { JSONObject(HyperDeckNative.nativeGetConnectionSnapshot()) } catch (_: Throwable) { JSONObject() }
        val tr = snap.optString("transport", "none")
        val activeName = if (snap.isNull("activePcName")) "" else snap.optString("activePcName", "")
        val err = HyperDeckPrefs.getLastError(this)
        connStatus.text = buildString {
            append(
                when (tr) {
                    "usb" -> "Connected via USB"
                    "wifi" -> if (activeName.isNotBlank()) "Connected via Wi-Fi ($activeName)" else "Connected via Wi-Fi"
                    else -> "Offline — pair via USB or Wi-Fi"
                }
            )
            if (err.isNotBlank()) append(" · Last notice: $err")
        }

        val granted = notificationAccessGranted()
        accessStatus.text = if (granted) "Notification access: Enabled" else "Notification access: Disabled (required for notifications & media)"
        accessStatus.setTextColor(if (granted) goodColor else warnColor)

        val prefs = try { JSONObject(HyperDeckNative.nativeGetBridgePrefs()) } catch (_: Throwable) { JSONObject() }
        clipSwitch.setOnCheckedChangeListener(null)
        notifSwitch.setOnCheckedChangeListener(null)
        allAppsSwitch.setOnCheckedChangeListener(null)
        mediaSwitch.setOnCheckedChangeListener(null)

        clipSwitch.isChecked = prefs.optBoolean("clipboardEnabled", false)
        notifSwitch.isChecked = prefs.optBoolean("notificationsEnabled", false)
        allAppsSwitch.isChecked = prefs.optBoolean("allApps", true)
        mediaSwitch.isChecked = prefs.optBoolean("phoneMediaEnabled", true)

        clipSwitch.setOnCheckedChangeListener { _, checked ->
            updateBridgePref("clipboardEnabled", checked)
            syncClipboardService(checked)
        }
        notifSwitch.setOnCheckedChangeListener { _, checked -> updateBridgePref("notificationsEnabled", checked) }
        allAppsSwitch.setOnCheckedChangeListener { _, checked ->
            updateBridgePref("allApps", checked)
            appsBox.visibility = if (checked) ViewGroup.GONE else ViewGroup.VISIBLE
        }
        mediaSwitch.setOnCheckedChangeListener { _, checked -> updateBridgePref("phoneMediaEnabled", checked) }

        appsBox.visibility = if (allAppsSwitch.isChecked) ViewGroup.GONE else ViewGroup.VISIBLE
        populateApps(prefs.optJSONArray("allowedApps"))
    }

    private fun populateApps(allowedArr: JSONArray?) {
        appsBox.removeAllViews()
        val allowed = HashSet<String>()
        if (allowedArr != null) {
            for (i in 0 until allowedArr.length()) allowed.add(allowedArr.optString(i))
        }
        val pm = packageManager
        val installed = try {
            @Suppress("DEPRECATION")
            pm.getInstalledApplications(0)
        } catch (_: Throwable) {
            emptyList<ApplicationInfo>()
        }
        val userApps = installed
            .filter { it.packageName != packageName && (it.flags and ApplicationInfo.FLAG_SYSTEM) == 0 }
            .sortedBy { pm.getApplicationLabel(it).toString().lowercase() }
            .take(80)

        for (app in userApps) {
            val cb = CheckBox(this).apply {
                text = "${pm.getApplicationLabel(app)} (${app.packageName})"
                setTextColor(textColor)
                textSize = 13f
                isChecked = allowed.contains(app.packageName)
                setOnCheckedChangeListener { _, checked ->
                    if (checked) allowed.add(app.packageName) else allowed.remove(app.packageName)
                    val arr = JSONArray(allowed.toList())
                    HyperDeckNative.nativeSetBridgePrefs(JSONObject().apply {
                        put("allowedApps", arr)
                    }.toString())
                }
            }
            appsBox.addView(cb)
        }
    }

    private fun updateBridgePref(key: String, value: Boolean) {
        HyperDeckNative.nativeSetBridgePrefs(JSONObject().apply {
            put(key, value)
        }.toString())
    }

    private fun syncClipboardService(enabled: Boolean) {
        try {
            val cls = Class.forName("$packageName.ClipboardService")
            val intent = Intent(this, cls)
            if (enabled) {
                ContextCompat.startForegroundService(this, intent)
            } else {
                stopService(intent)
            }
        } catch (_: Throwable) {}
    }

    override fun onRequestPermissionsResult(requestCode: Int, permissions: Array<out String>, grantResults: IntArray) {
        super.onRequestPermissionsResult(requestCode, permissions, grantResults)
        if (requestCode == REQ_CONTACTS) {
            val ok = grantResults.firstOrNull() == PackageManager.PERMISSION_GRANTED
            Toast.makeText(this, if (ok) "Contacts access enabled" else "Contacts access denied", Toast.LENGTH_SHORT).show()
        }
    }
}
