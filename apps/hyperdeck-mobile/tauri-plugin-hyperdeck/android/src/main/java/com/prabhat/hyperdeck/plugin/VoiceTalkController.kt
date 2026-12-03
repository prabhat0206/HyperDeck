package com.prabhat.hyperdeck.plugin

import android.Manifest
import android.app.Activity
import android.content.Context
import android.content.pm.PackageManager
import android.media.AudioAttributes
import android.media.AudioDeviceCallback
import android.media.AudioDeviceInfo
import android.media.AudioFocusRequest
import android.media.AudioFormat
import android.media.AudioManager
import android.media.AudioRecord
import android.media.AudioTrack
import android.media.MediaRecorder
import android.media.audiofx.AcousticEchoCanceler
import android.media.audiofx.NoiseSuppressor
import android.os.Build
import android.os.Handler
import android.os.Looper
import android.os.Process
import android.util.Log
import androidx.core.app.ActivityCompat
import androidx.core.content.ContextCompat
import org.json.JSONArray
import org.json.JSONObject
import java.lang.ref.WeakReference
import java.util.concurrent.atomic.AtomicLong
import kotlin.math.sqrt

class VoiceTalkController(
    private val activity: Activity,
    private val onVoiceEventJson: (String) -> Unit
) {
    companion object {
        const val REQ_VOICE_RECORD_AUDIO = 4103
        const val DEFAULT_SAMPLE_RATE = 24_000
        private const val FRAME_MS = 20
        private const val MAX_PLAYBACK_QUEUE_FRAMES = 1500

        @Volatile
        private var activeInstance: WeakReference<VoiceTalkController>? = null

        fun current(): VoiceTalkController? = activeInstance?.get()
    }

    private val appCtx = activity.applicationContext
    private val audioManager = appCtx.getSystemService(Context.AUDIO_SERVICE) as? AudioManager
    private val mainHandler = Handler(Looper.getMainLooper())

    private val lifecycleLock = Any()
    private val flushLock = Any()
    private val playQueueLock = Object()

    @Volatile
    private var voiceSessionActive = false

    @Volatile
    private var phoneMicActive = false

    @Volatile
    private var captureRunning = false

    @Volatile
    private var captureSampleRateHz = DEFAULT_SAMPLE_RATE

    @Volatile
    private var playbackRunning = false

    @Volatile
    var appPaused = false

    private var recordThread: Thread? = null
    private var audioRecord: AudioRecord? = null
    private var aec: AcousticEchoCanceler? = null
    private var ns: NoiseSuppressor? = null

    @Volatile
    private var aecActive = false

    @Volatile
    private var nsActive = false

    private var playThread: Thread? = null
    private var audioTrack: AudioTrack? = null
    private val playQueue = ArrayDeque<Pair<Long, ByteArray>>()
    private val playbackEpoch = AtomicLong(0)

    @Volatile
    private var lastPlaybackAudioAtMs = 0L

    @Volatile
    private var lastOutputRms = 0f

    @Volatile
    private var audioModeActive = false

    @Volatile
    private var focusHeld = false

    @Volatile
    private var savedAudioMode = AudioManager.MODE_NORMAL
    private var focusRequest: AudioFocusRequest? = null

    @Volatile
    private var desiredRoute = "auto"

    @Volatile
    private var activeRoute = "speaker"

    @Volatile
    private var activeDeviceId = "speaker"

    @Volatile
    private var bluetoothScoStarted = false
    private var deviceCallbackRegistered = false

    @Volatile
    private var localMuted = false

    @Volatile
    private var serverState = "idle"

    @Volatile
    private var playbackTarget = "phone"

    @Volatile
    private var vadBargeIn = true

    @Volatile
    private var interruptOnSpeech = true

    @Volatile
    private var micLevel = 0f

    @Volatile
    private var outputLevel = 0f

    @Volatile
    private var liveOutputRms = 0f

    @Volatile
    private var lastServerStatusJson: JSONObject? = null

    @Volatile
    private var lastError: String? = null

    @Volatile
    private var lastMicEmitAtMs = 0L

    @Volatile
    private var lastOutputEmitAtMs = 0L

    private var speechFrameCount = 0
    private var lastLocalBargeInAtMs = 0L

    private var pendingKind: String? = null
    private var pendingOptionsJson: String = "{}"
    private var pendingSampleRateHz: Int = DEFAULT_SAMPLE_RATE

    private val transientDrainCheck = Runnable {
        synchronized(lifecycleLock) {
            if (!voiceSessionActive && playbackRunning) {
                val empty = synchronized(playQueueLock) { playQueue.isEmpty() }
                if (empty && System.currentTimeMillis() - lastPlaybackAudioAtMs >= 1400L) {
                    stopPlaybackLocked()
                    releaseAudioSessionLocked()
                }
            }
        }
    }

    private val focusChangeListener = AudioManager.OnAudioFocusChangeListener { change ->
        when (change) {
            AudioManager.AUDIOFOCUS_LOSS -> {
                if (voiceSessionActive) {
                    stopVoice("detach")
                } else if (phoneMicActive) {
                    stopPhoneMic()
                } else {
                    flushPlayback()
                }
            }
            AudioManager.AUDIOFOCUS_LOSS_TRANSIENT -> {
                flushPlayback()
            }
        }
    }

    private val audioDeviceCallback = object : AudioDeviceCallback() {
        override fun onAudioDevicesAdded(addedDevices: Array<out AudioDeviceInfo>?) {
            if (audioModeActive) {
                synchronized(lifecycleLock) {
                    applyAudioRouteLocked()
                }
            }
            emitDevicesEvent()
        }

        override fun onAudioDevicesRemoved(removedDevices: Array<out AudioDeviceInfo>?) {
            if (audioModeActive) {
                synchronized(lifecycleLock) {
                    applyAudioRouteLocked()
                }
            }
            emitDevicesEvent()
        }
    }

    init {
        activeInstance = WeakReference(this)
        try {
            audioManager?.registerAudioDeviceCallback(audioDeviceCallback, mainHandler)
            deviceCallbackRegistered = true
        } catch (_: Throwable) {}
    }

    fun available(): Boolean {
        val hasMicFeature = appCtx.packageManager.hasSystemFeature(PackageManager.FEATURE_MICROPHONE)
        val minBuf = try {
            AudioRecord.getMinBufferSize(
                DEFAULT_SAMPLE_RATE,
                AudioFormat.CHANNEL_IN_MONO,
                AudioFormat.ENCODING_PCM_16BIT
            )
        } catch (_: Throwable) {
            AudioRecord.ERROR
        }
        return (hasMicFeature || minBuf > 0) && minBuf > 0
    }

    fun hasRecordPermission(): Boolean =
        ContextCompat.checkSelfPermission(activity, Manifest.permission.RECORD_AUDIO) ==
            PackageManager.PERMISSION_GRANTED

    fun startVoice(optionsJson: String): Boolean {
        val cleanOpts = optionsJson.trim().ifEmpty { "{}" }
        if (!hasRecordPermission()) {
            synchronized(lifecycleLock) {
                pendingKind = "voice"
                pendingOptionsJson = cleanOpts
            }
            emitLocalError("Microphone permission is required", "permission")
            ActivityCompat.requestPermissions(
                activity,
                arrayOf(Manifest.permission.RECORD_AUDIO),
                REQ_VOICE_RECORD_AUDIO
            )
            return false
        }

        val parsed = try {
            JSONObject(cleanOpts)
        } catch (_: Throwable) {
            emitLocalError("Invalid voice start options", "bad_json")
            return false
        }
        val reqTarget = parsed.optString("playbackTarget", "").trim()

        synchronized(lifecycleLock) {
            if (phoneMicActive) {
                stopPhoneMicLocked()
            }
            if (captureRunning) {
                stopCaptureLocked()
            }
            voiceSessionActive = true
            pendingKind = null
            serverState = "connecting"
            lastError = null
            localMuted = false
            speechFrameCount = 0
            if (reqTarget in listOf("phone", "mac", "both")) {
                playbackTarget = reqTarget
            }

            acquireAudioSessionLocked(duplex = true)
            if (!startCaptureLocked(DEFAULT_SAMPLE_RATE, forPhoneMic = false)) {
                voiceSessionActive = false
                serverState = "error"
                lastError = "Unable to open microphone"
                stopPlaybackLocked()
                releaseAudioSessionLocked()
                emitLocalError("Unable to open microphone", "mic_open_failed")
                return false
            }
            ensurePlaybackStartedLocked()
            VoiceTalkService.start(appCtx, "HyperDeck Voice Talk", "Connecting...", localMuted)
        }

        val started = HyperDeckNative.nativeVoiceStart(cleanOpts)
        Log.i("HyperDeckVoice", "startVoice nativeVoiceStart=$started captureRunning=$captureRunning aec=$aecActive ns=$nsActive")
        if (!started) {
            synchronized(lifecycleLock) {
                voiceSessionActive = false
                serverState = "error"
                stopCaptureLocked()
                stopPlaybackLocked()
                releaseAudioSessionLocked()
                VoiceTalkService.stop(appCtx)
            }
            return false
        }
        emitStateEvent("voice.state")
        return true
    }

    fun stopVoice(disposition: String): Boolean {
        val cleanDisp = disposition.trim().ifEmpty { "detach" }
        synchronized(lifecycleLock) {
            voiceSessionActive = false
            if (pendingKind == "voice") pendingKind = null
            serverState = "idle"
            micLevel = 0f
            outputLevel = 0f
            speechFrameCount = 0
            flushPlayback()
            stopPlaybackLocked()
            if (!phoneMicActive) {
                stopCaptureLocked()
                releaseAudioSessionLocked()
                VoiceTalkService.stop(appCtx)
            }
        }
        val ok = HyperDeckNative.nativeVoiceStop(cleanDisp)
        Log.i("HyperDeckVoice", "stopVoice disposition=$cleanDisp ok=$ok")
        emitStateEvent("voice.state")
        return ok
    }

    fun sendCommand(cmdJson: String): Boolean {
        val doc = try {
            JSONObject(cmdJson)
        } catch (_: Throwable) {
            emitLocalError("Invalid voice command JSON", "bad_json")
            return false
        }
        val type = doc.optString("type", "").trim()
        if (type.isEmpty()) {
            emitLocalError("Voice command missing 'type'", "bad_command")
            return false
        }

        when (type) {
            "start" -> return startVoice(cmdJson)
            "stop" -> return stopVoice(doc.optString("disposition", "detach"))
            "audio.route", "route", "device" -> {
                val route = doc.optString("deviceId", "")
                    .ifBlank { doc.optString("route", "") }
                    .ifBlank { "auto" }
                setAudioRoute(route)
                return true
            }
            "interrupt" -> {
                flushPlayback()
                if (serverState == "speaking" || serverState == "thinking") {
                    serverState = "listening"
                }
            }
            "mute" -> {
                if (doc.has("muted")) {
                    val m = doc.optBoolean("muted", false)
                    localMuted = m
                    if (m) flushPlayback()
                    updateForegroundNotification()
                }
            }
            "target" -> {
                val t = doc.optString("playbackTarget", "").trim()
                if (t in listOf("phone", "mac", "both")) {
                    playbackTarget = t
                    if (t == "mac") flushPlayback()
                }
            }
        }

        return HyperDeckNative.nativeVoiceCommand(cmdJson)
    }

    fun startPhoneMic(sampleRateHz: Int): Boolean {
        val hz = (if (sampleRateHz > 0) sampleRateHz else DEFAULT_SAMPLE_RATE).coerceIn(8_000, 48_000)
        if (!hasRecordPermission()) {
            synchronized(lifecycleLock) {
                pendingKind = "phonemic"
                pendingSampleRateHz = hz
            }
            emitLocalError("Microphone permission is required", "permission")
            ActivityCompat.requestPermissions(
                activity,
                arrayOf(Manifest.permission.RECORD_AUDIO),
                REQ_VOICE_RECORD_AUDIO
            )
            return false
        }

        synchronized(lifecycleLock) {
            if (voiceSessionActive) {
                voiceSessionActive = false
                stopPlaybackLocked()
                releaseAudioSessionLocked()
            }
            if (captureRunning) {
                stopCaptureLocked()
            }
            pendingKind = null
            lastError = null
            localMuted = false
            phoneMicActive = true
            if (!startCaptureLocked(hz, forPhoneMic = true)) {
                phoneMicActive = false
                emitLocalError("Unable to open microphone", "mic_open_failed")
                return false
            }
            VoiceTalkService.start(appCtx, "HyperDeck Phone Mic", "Streaming mic (${hz} Hz)", localMuted)
        }
        HyperDeckNative.nativeVoiceStop("detach")
        if (!HyperDeckNative.nativePhoneMicStart(hz)) {
            synchronized(lifecycleLock) {
                phoneMicActive = false
                stopCaptureLocked()
                VoiceTalkService.stop(appCtx)
            }
            emitLocalError("No paired or USB computer connected", "offline")
            return false
        }
        emitStateEvent("phoneMic.state")
        return true
    }

    fun stopPhoneMic(): Boolean {
        val ok: Boolean
        synchronized(lifecycleLock) {
            ok = stopPhoneMicLocked()
        }
        emitStateEvent("phoneMic.state")
        return ok
    }

    private fun stopPhoneMicLocked(): Boolean {
        phoneMicActive = false
        if (pendingKind == "phonemic") pendingKind = null
        micLevel = 0f
        if (!voiceSessionActive) {
            stopCaptureLocked()
            VoiceTalkService.stop(appCtx)
        }
        return HyperDeckNative.nativePhoneMicStop()
    }

    fun stateJson(): String = buildStateObject().toString()

    fun devicesJson(): String {
        val list = queryOutputDevices()
        val devicesArr = JSONArray()
        var hasHeadset = false
        var hasBluetooth = false
        for (d in list) {
            if (d.type == "wired") hasHeadset = true
            if (d.type == "bluetooth") hasBluetooth = true
            devicesArr.put(JSONObject().apply {
                put("id", d.id)
                put("name", d.name)
                put("type", d.type)
                put("androidType", d.androidType)
                put("active", d.id == activeDeviceId)
            })
        }
        return JSONObject().apply {
            put("activeId", activeDeviceId)
            put("route", activeRoute)
            put("desiredRoute", desiredRoute)
            put("speakerphone", activeRoute == "speaker")
            put("hasHeadset", hasHeadset)
            put("hasBluetooth", hasBluetooth)
            put("devices", devicesArr)
        }.toString()
    }

    fun setAudioRoute(routeOrDeviceId: String) {
        val clean = routeOrDeviceId.trim().ifEmpty { "auto" }
        desiredRoute = clean
        synchronized(lifecycleLock) {
            applyAudioRouteLocked()
        }
        emitDevicesEvent()
    }

    fun onPermissionResult(granted: Boolean) {
        val kind: String?
        val opts: String
        val hz: Int
        synchronized(lifecycleLock) {
            kind = pendingKind
            opts = pendingOptionsJson
            hz = pendingSampleRateHz
            pendingKind = null
        }
        if (kind == null) return
        if (granted) {
            mainHandler.post {
                if (kind == "voice") {
                    startVoice(opts)
                } else if (kind == "phonemic") {
                    startPhoneMic(hz)
                }
            }
        } else {
            val permanentlyDenied = !ActivityCompat.shouldShowRequestPermissionRationale(
                activity,
                Manifest.permission.RECORD_AUDIO
            )
            emitLocalError(
                "Microphone permission is required",
                if (permanentlyDenied) "permission-blocked" else "permission"
            )
        }
    }

    fun handleServerEvent(json: String) {
        val obj = try {
            JSONObject(json)
        } catch (_: Throwable) {
            onVoiceEventJson(json)
            return
        }

        val type = obj.optString("type", "")
        val status = obj.optJSONObject("status")
        if (status != null) {
            val stName = status.optString("state", serverState)
            val ignoreInitialIdle = type == "voice.status" && voiceSessionActive && stName == "idle"
            if (!ignoreInitialIdle) {
                lastServerStatusJson = status
                serverState = stName
            }
            localMuted = status.optBoolean("muted", localMuted)
            playbackTarget = status.optString("playbackTarget", playbackTarget)
            vadBargeIn = status.optBoolean("vadBargeIn", vadBargeIn)
            interruptOnSpeech = status.optBoolean("interruptOnSpeech", interruptOnSpeech)
            outputLevel = status.optDouble("outputLevel", outputLevel.toDouble()).toFloat()
            lastError = if (!status.isNull("lastError")) {
                status.optString("lastError", "").takeIf { it.isNotBlank() }
            } else if (type != "voice.error") {
                null
            } else {
                lastError
            }
        }

        when (type) {
            "clear", "voice.interrupted" -> {
                flushPlayback()
                speechFrameCount = 0
                if (serverState == "speaking") serverState = "listening"
                updateForegroundNotification()
            }
            "voice.muted" -> {
                if (localMuted) flushPlayback()
                updateForegroundNotification()
            }
            "voice.target" -> {
                if (playbackTarget == "mac") flushPlayback()
            }
            "session.started", "session.ready" -> {
                Log.i("HyperDeckVoice", "event=$type serverState=$serverState active=$voiceSessionActive capturing=$captureRunning")
                if (voiceSessionActive && (serverState == "idle" || serverState == "connecting")) {
                    serverState = "listening"
                }
                updateForegroundNotification()
            }
            "voice.state", "output.audio.started", "turn.started", "turn.ended" -> {
                updateForegroundNotification()
            }
            "output.audio.done" -> {
                outputLevel = 0f
                liveOutputRms = 0f
                lastOutputRms = 0f
                updateForegroundNotification()
                if (!voiceSessionActive && playbackRunning) {
                    mainHandler.removeCallbacks(transientDrainCheck)
                    mainHandler.postDelayed(transientDrainCheck, 1500L)
                }
            }
            "session.closed" -> {
                Log.i("HyperDeckVoice", "event=session.closed active=$voiceSessionActive")
                synchronized(lifecycleLock) {
                    if (voiceSessionActive) {
                        voiceSessionActive = false
                        serverState = "idle"
                        micLevel = 0f
                        outputLevel = 0f
                        liveOutputRms = 0f
                        flushPlayback()
                        stopPlaybackLocked()
                        if (!phoneMicActive) {
                            stopCaptureLocked()
                            releaseAudioSessionLocked()
                            VoiceTalkService.stop(appCtx)
                        }
                    }
                }
            }
            "voice.error" -> {
                val errMsg = obj.optJSONObject("data")?.optString("error")?.takeIf { it.isNotBlank() }
                    ?: status?.optString("lastError")?.takeIf { it.isNotBlank() }
                if (errMsg != null) {
                    lastError = errMsg
                }
                Log.w("HyperDeckVoice", "event=voice.error err=$errMsg serverState=$serverState")
                if (serverState == "idle" || serverState == "error" || status == null) {
                    serverState = "error"
                    synchronized(lifecycleLock) {
                        if (voiceSessionActive) {
                            voiceSessionActive = false
                            micLevel = 0f
                            outputLevel = 0f
                            liveOutputRms = 0f
                            flushPlayback()
                            stopPlaybackLocked()
                            if (!phoneMicActive) {
                                stopCaptureLocked()
                                releaseAudioSessionLocked()
                                VoiceTalkService.stop(appCtx)
                            }
                        }
                    }
                }
            }
        }

        onVoiceEventJson(json)
    }

    fun enqueuePlaybackAudio(pcm: ByteArray) {
        if (pcm.isEmpty() || localMuted || playbackTarget == "mac") return
        if (!playbackRunning) {
            synchronized(lifecycleLock) {
                if (!playbackRunning) {
                    if (!audioModeActive) {
                        acquireAudioSessionLocked(duplex = false)
                    }
                    ensurePlaybackStartedLocked()
                }
            }
        }
        mainHandler.removeCallbacks(transientDrainCheck)
        lastPlaybackAudioAtMs = System.currentTimeMillis()
        lastOutputRms = computePcm16Rms(pcm)
        val epoch = playbackEpoch.get()
        synchronized(playQueueLock) {
            while (playQueue.size >= MAX_PLAYBACK_QUEUE_FRAMES) {
                playQueue.removeFirst()
            }
            playQueue.addLast(epoch to pcm)
            playQueueLock.notifyAll()
        }
    }

    fun flushPlayback() {
        playbackEpoch.incrementAndGet()
        synchronized(playQueueLock) {
            playQueue.clear()
            playQueueLock.notifyAll()
        }
        lastPlaybackAudioAtMs = 0L
        lastOutputRms = 0f
        outputLevel = 0f
        liveOutputRms = 0f
        val t = audioTrack ?: return
        synchronized(flushLock) {
            try {
                t.pause()
                t.flush()
                if (playbackRunning) {
                    t.play()
                }
            } catch (_: Throwable) {}
        }
    }

    fun toggleMuteFromNotification() {
        val next = !localMuted
        localMuted = next
        if (next) {
            flushPlayback()
        }
        updateForegroundNotification()
        if (voiceSessionActive) {
            HyperDeckNative.nativeVoiceCommand(
                JSONObject().apply {
                    put("type", "mute")
                    put("muted", next)
                }.toString()
            )
        }
        emitStateEvent("voice.muted")
    }

    fun stopFromNotification() {
        if (voiceSessionActive) {
            stopVoice("detach")
        } else if (phoneMicActive) {
            stopPhoneMic()
        }
    }

    fun destroy() {
        if (deviceCallbackRegistered) {
            try {
                audioManager?.unregisterAudioDeviceCallback(audioDeviceCallback)
            } catch (_: Throwable) {}
            deviceCallbackRegistered = false
        }
        mainHandler.removeCallbacks(transientDrainCheck)
        val wasVoice = voiceSessionActive
        val wasPhoneMic = phoneMicActive
        synchronized(lifecycleLock) {
            voiceSessionActive = false
            phoneMicActive = false
            flushPlayback()
            stopCaptureLocked()
            stopPlaybackLocked()
            releaseAudioSessionLocked()
            VoiceTalkService.stop(appCtx)
        }
        if (wasVoice) HyperDeckNative.nativeVoiceStop("detach")
        if (wasPhoneMic) HyperDeckNative.nativePhoneMicStop()
    }

    private fun startCaptureLocked(sampleRateHz: Int, forPhoneMic: Boolean): Boolean {
        val frameBytes = (sampleRateHz * FRAME_MS / 1000) * 2
        val minBuf = AudioRecord.getMinBufferSize(
            sampleRateHz,
            AudioFormat.CHANNEL_IN_MONO,
            AudioFormat.ENCODING_PCM_16BIT
        )
        if (minBuf <= 0) return false
        val bufBytes = maxOf(minBuf, frameBytes * 4)

        val preferredSource = if (forPhoneMic) {
            MediaRecorder.AudioSource.VOICE_RECOGNITION
        } else {
            MediaRecorder.AudioSource.VOICE_COMMUNICATION
        }

        var rec = createAudioRecord(preferredSource, sampleRateHz, bufBytes)
        if (rec == null && preferredSource != MediaRecorder.AudioSource.MIC) {
            rec = createAudioRecord(MediaRecorder.AudioSource.MIC, sampleRateHz, bufBytes)
        }
        if (rec == null) return false

        aecActive = false
        nsActive = false
        if (!forPhoneMic && AcousticEchoCanceler.isAvailable()) {
            try {
                aec = AcousticEchoCanceler.create(rec.audioSessionId)?.apply { enabled = true }
                aecActive = aec?.enabled == true
            } catch (_: Throwable) {}
        }
        if (NoiseSuppressor.isAvailable()) {
            try {
                ns = NoiseSuppressor.create(rec.audioSessionId)?.apply { enabled = true }
                nsActive = ns?.enabled == true
            } catch (_: Throwable) {}
        }

        try {
            rec.startRecording()
        } catch (_: Throwable) {
            releaseEffectsLocked()
            try { rec.release() } catch (_: Throwable) {}
            return false
        }

        audioRecord = rec
        captureSampleRateHz = sampleRateHz
        captureRunning = true

        val thread = Thread({
            Process.setThreadPriority(Process.THREAD_PRIORITY_URGENT_AUDIO)
            val frame = ByteArray(frameBytes)
            while (captureRunning) {
                var offset = 0
                while (offset < frameBytes && captureRunning) {
                    val read = try {
                        rec.read(frame, offset, frameBytes - offset)
                    } catch (_: Throwable) {
                        -1
                    }
                    if (read > 0) {
                        offset += read
                    } else if (read == 0) {
                        try { Thread.sleep(2) } catch (_: InterruptedException) { break }
                    } else {
                        break
                    }
                }
                if (!captureRunning || offset < frameBytes) break
                processCapturedFrame(frame, forPhoneMic)
            }
        }, "HyperDeckVoiceRec")
        recordThread = thread
        thread.start()
        return true
    }

    private fun createAudioRecord(source: Int, sampleRateHz: Int, bufBytes: Int): AudioRecord? {
        return try {
            val rec = AudioRecord.Builder()
                .setAudioSource(source)
                .setAudioFormat(
                    AudioFormat.Builder()
                        .setEncoding(AudioFormat.ENCODING_PCM_16BIT)
                        .setSampleRate(sampleRateHz)
                        .setChannelMask(AudioFormat.CHANNEL_IN_MONO)
                        .build()
                )
                .setBufferSizeInBytes(bufBytes)
                .build()
            if (rec.state == AudioRecord.STATE_INITIALIZED) {
                rec
            } else {
                rec.release()
                null
            }
        } catch (_: SecurityException) {
            null
        } catch (_: Throwable) {
            null
        }
    }

    private fun stopCaptureLocked() {
        captureRunning = false
        val rec = audioRecord
        audioRecord = null
        try { rec?.stop() } catch (_: Throwable) {}
        val th = recordThread
        recordThread = null
        if (th != null && th !== Thread.currentThread()) {
            try { th.join(400) } catch (_: InterruptedException) {}
        }
        releaseEffectsLocked()
        try { rec?.release() } catch (_: Throwable) {}
        micLevel = 0f
    }

    private fun releaseEffectsLocked() {
        try { aec?.release() } catch (_: Throwable) {}
        try { ns?.release() } catch (_: Throwable) {}
        aec = null
        ns = null
        aecActive = false
        nsActive = false
    }

    private fun ensurePlaybackStartedLocked() {
        if (playbackRunning && audioTrack != null) return
        val frameBytes = (DEFAULT_SAMPLE_RATE * FRAME_MS / 1000) * 2
        val minBuf = AudioTrack.getMinBufferSize(
            DEFAULT_SAMPLE_RATE,
            AudioFormat.CHANNEL_OUT_MONO,
            AudioFormat.ENCODING_PCM_16BIT
        )
        if (minBuf <= 0) return
        val bufBytes = maxOf(minBuf, frameBytes * 4)

        val attrs = AudioAttributes.Builder()
            .setUsage(AudioAttributes.USAGE_VOICE_COMMUNICATION)
            .setContentType(AudioAttributes.CONTENT_TYPE_SPEECH)
            .build()
        val fmt = AudioFormat.Builder()
            .setEncoding(AudioFormat.ENCODING_PCM_16BIT)
            .setSampleRate(DEFAULT_SAMPLE_RATE)
            .setChannelMask(AudioFormat.CHANNEL_OUT_MONO)
            .build()
        val builder = AudioTrack.Builder()
            .setAudioAttributes(attrs)
            .setAudioFormat(fmt)
            .setBufferSizeInBytes(bufBytes)
            .setTransferMode(AudioTrack.MODE_STREAM)
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
            builder.setPerformanceMode(AudioTrack.PERFORMANCE_MODE_LOW_LATENCY)
        }

        val track = try {
            builder.build()
        } catch (_: Throwable) {
            return
        }
        if (track.state != AudioTrack.STATE_INITIALIZED) {
            try { track.release() } catch (_: Throwable) {}
            return
        }
        try {
            track.play()
        } catch (_: Throwable) {
            try { track.release() } catch (_: Throwable) {}
            return
        }

        audioTrack = track
        playbackRunning = true
        val thread = Thread({
            Process.setThreadPriority(Process.THREAD_PRIORITY_URGENT_AUDIO)
            var transientPosted = false
            while (playbackRunning) {
                var drained = false
                val item: Pair<Long, ByteArray>? = synchronized(playQueueLock) {
                    while (playbackRunning && playQueue.isEmpty()) {
                        if (liveOutputRms > 0f) {
                            // Queue ran dry: leave the lock first, then tell the UI playback went silent.
                            liveOutputRms = 0f
                            drained = true
                            return@synchronized null
                        }
                        if (!voiceSessionActive && lastPlaybackAudioAtMs > 0L &&
                            System.currentTimeMillis() - lastPlaybackAudioAtMs >= 1500L &&
                            !transientPosted
                        ) {
                            transientPosted = true
                            mainHandler.post(transientDrainCheck)
                        }
                        try {
                            playQueueLock.wait(250)
                        } catch (_: InterruptedException) {
                            return@synchronized null
                        }
                    }
                    if (!playbackRunning) null else playQueue.removeFirstOrNull()
                }
                if (drained && !appPaused) {
                    lastOutputEmitAtMs = System.currentTimeMillis()
                    onVoiceEventJson(JSONObject().apply {
                        put("type", "voice.level")
                        put("micLevel", micLevel.toDouble())
                        put("outputLevel", 0.0)
                        put("capturing", captureRunning)
                    }.toString())
                }
                val (epoch, bytes) = item ?: continue
                transientPosted = false
                if (epoch != playbackEpoch.get() || localMuted) continue

                var off = 0
                while (off < bytes.size && playbackRunning && epoch == playbackEpoch.get() && !localMuted) {
                    val step = minOf(960, bytes.size - off)
                    val chunkRms = computePcm16Rms(bytes, off, step)
                    liveOutputRms = (liveOutputRms * 0.3f + chunkRms * 0.7f).coerceIn(0f, 1f)
                    val written = try {
                        track.write(bytes, off, step, AudioTrack.WRITE_BLOCKING)
                    } catch (_: Throwable) {
                        -1
                    }
                    if (written <= 0) break
                    val nowPlay = System.currentTimeMillis()
                    if (!appPaused && nowPlay - lastOutputEmitAtMs >= 55L) {
                        lastOutputEmitAtMs = nowPlay
                        val lvl = maxOf(outputLevel, liveOutputRms)
                        onVoiceEventJson(JSONObject().apply {
                            put("type", "voice.level")
                            put("micLevel", micLevel.toDouble())
                            put("outputLevel", lvl.toDouble())
                            put("capturing", captureRunning)
                        }.toString())
                    }
                    off += written
                }
            }
        }, "HyperDeckVoicePlay")
        playThread = thread
        thread.start()
    }

    private fun stopPlaybackLocked() {
        playbackRunning = false
        playbackEpoch.incrementAndGet()
        synchronized(playQueueLock) {
            playQueue.clear()
            playQueueLock.notifyAll()
        }
        val t = audioTrack
        audioTrack = null
        if (t != null) {
            synchronized(flushLock) {
                try { t.pause() } catch (_: Throwable) {}
                try { t.flush() } catch (_: Throwable) {}
                try { t.stop() } catch (_: Throwable) {}
            }
        }
        val th = playThread
        playThread = null
        if (th != null && th !== Thread.currentThread()) {
            try { th.join(450) } catch (_: InterruptedException) {}
        }
        try { t?.release() } catch (_: Throwable) {}
        lastPlaybackAudioAtMs = 0L
        lastOutputRms = 0f
        outputLevel = 0f
        liveOutputRms = 0f
    }

    private fun processCapturedFrame(frame: ByteArray, forPhoneMic: Boolean) {
        val rms = computePcm16Rms(frame)
        micLevel = (micLevel * 0.35f + rms * 0.65f).coerceIn(0f, 1f)

        val now = System.currentTimeMillis()
        if (!appPaused && now - lastMicEmitAtMs >= 80L) {
            lastMicEmitAtMs = now
            val outLvl = maxOf(outputLevel, liveOutputRms)
            onVoiceEventJson(JSONObject().apply {
                put("type", "voice.level")
                put("micLevel", micLevel.toDouble())
                put("outputLevel", outLvl.toDouble())
                put("capturing", true)
            }.toString())
        }

        if (localMuted) {
            speechFrameCount = 0
            return
        }

        if (forPhoneMic) {
            HyperDeckNative.nativePhoneMicSendPcm(frame)
            return
        }

        val queueHasAudio = synchronized(playQueueLock) { playQueue.isNotEmpty() }
        val aiSpeaking = serverState == "speaking" || queueHasAudio || (now - lastPlaybackAudioAtMs < 350L)
        val isSpeakerRoute = activeRoute == "speaker"
        val vadThreshold = if (isSpeakerRoute) maxOf(0.085f, lastOutputRms * 0.45f) else 0.045f
        val requiredFrames = if (isSpeakerRoute) 7 else 5

        if (aiSpeaking && vadBargeIn && interruptOnSpeech) {
            if (rms >= vadThreshold) {
                speechFrameCount++
                if (speechFrameCount >= requiredFrames && now - lastLocalBargeInAtMs > 800L) {
                    lastLocalBargeInAtMs = now
                    speechFrameCount = 0
                    flushPlayback()
                    if (serverState == "speaking" || serverState == "thinking") {
                        serverState = "listening"
                    }
                    HyperDeckNative.nativeVoiceCommand(JSONObject().apply {
                        put("type", "interrupt")
                        put("reason", "vad-barge-in")
                    }.toString())
                }
            } else {
                speechFrameCount = 0
            }
        } else {
            speechFrameCount = 0
        }

        // Echo gating when hardware AEC is unavailable on speakerphone playback
        if (!aecActive && isSpeakerRoute && aiSpeaking && rms < vadThreshold) {
            return
        }

        HyperDeckNative.nativeVoiceSendPcm(frame)
    }

    private fun acquireAudioSessionLocked(duplex: Boolean) {
        val am = audioManager ?: return
        if (!focusHeld) {
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
                val attrs = AudioAttributes.Builder()
                    .setUsage(AudioAttributes.USAGE_VOICE_COMMUNICATION)
                    .setContentType(AudioAttributes.CONTENT_TYPE_SPEECH)
                    .build()
                val req = AudioFocusRequest.Builder(AudioManager.AUDIOFOCUS_GAIN_TRANSIENT)
                    .setAudioAttributes(attrs)
                    .setAcceptsDelayedFocusGain(false)
                    .setOnAudioFocusChangeListener(focusChangeListener, mainHandler)
                    .build()
                focusRequest = req
                try {
                    focusHeld = am.requestAudioFocus(req) == AudioManager.AUDIOFOCUS_REQUEST_GRANTED
                } catch (_: Throwable) {}
            } else {
                @Suppress("DEPRECATION")
                try {
                    focusHeld = am.requestAudioFocus(
                        focusChangeListener,
                        AudioManager.STREAM_VOICE_CALL,
                        AudioManager.AUDIOFOCUS_GAIN_TRANSIENT
                    ) == AudioManager.AUDIOFOCUS_REQUEST_GRANTED
                } catch (_: Throwable) {}
            }
        }

        if (duplex && !audioModeActive) {
            try {
                savedAudioMode = am.mode
                am.mode = AudioManager.MODE_IN_COMMUNICATION
                audioModeActive = true
            } catch (_: Throwable) {}
        }
        applyAudioRouteLocked()
    }

    private fun releaseAudioSessionLocked() {
        val am = audioManager ?: return
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
            try { am.clearCommunicationDevice() } catch (_: Throwable) {}
        } else {
            releaseLegacyAudioRouting(am)
        }
        if (audioModeActive) {
            try {
                am.mode = savedAudioMode
            } catch (_: Throwable) {}
            audioModeActive = false
        }
        if (focusHeld) {
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
                focusRequest?.let {
                    try { am.abandonAudioFocusRequest(it) } catch (_: Throwable) {}
                }
                focusRequest = null
            } else {
                @Suppress("DEPRECATION")
                try { am.abandonAudioFocus(focusChangeListener) } catch (_: Throwable) {}
            }
            focusHeld = false
        }
    }

    @Suppress("DEPRECATION")
    private fun releaseLegacyAudioRouting(am: AudioManager) {
        if (bluetoothScoStarted) {
            try { am.isBluetoothScoOn = false } catch (_: Throwable) {}
            try { am.stopBluetoothSco() } catch (_: Throwable) {}
            bluetoothScoStarted = false
        }
        try { am.isSpeakerphoneOn = false } catch (_: Throwable) {}
    }

    private fun applyAudioRouteLocked() {
        val am = audioManager ?: return
        val devices = queryOutputDevices()
        val chosen = selectTargetDevice(devices, desiredRoute)
        activeRoute = chosen?.type ?: "speaker"
        activeDeviceId = chosen?.id ?: "speaker"

        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
            val commDevices = try {
                am.availableCommunicationDevices
            } catch (_: Throwable) {
                emptyList()
            }
            val match = when {
                chosen == null -> commDevices.firstOrNull { it.type == AudioDeviceInfo.TYPE_BUILTIN_SPEAKER }
                chosen.androidId != null -> commDevices.firstOrNull { it.id == chosen.androidId }
                else -> commDevices.firstOrNull { it.type == chosen.androidType }
            }
            if (match != null) {
                try {
                    am.setCommunicationDevice(match)
                } catch (_: Throwable) {}
            }
        } else {
            applyLegacyAudioRouting(am, activeRoute)
        }
    }

    @Suppress("DEPRECATION")
    private fun applyLegacyAudioRouting(am: AudioManager, route: String) {
        if (route == "bluetooth") {
            try { am.isSpeakerphoneOn = false } catch (_: Throwable) {}
            if (!bluetoothScoStarted) {
                try { am.startBluetoothSco() } catch (_: Throwable) {}
                try { am.isBluetoothScoOn = true } catch (_: Throwable) {}
                bluetoothScoStarted = true
            }
        } else {
            if (bluetoothScoStarted) {
                try { am.isBluetoothScoOn = false } catch (_: Throwable) {}
                try { am.stopBluetoothSco() } catch (_: Throwable) {}
                bluetoothScoStarted = false
            }
            try {
                am.isSpeakerphoneOn = (route == "speaker")
            } catch (_: Throwable) {}
        }
    }

    private data class VoiceDeviceItem(
        val id: String,
        val name: String,
        val type: String,
        val androidType: Int,
        val androidId: Int?
    )

    private fun queryOutputDevices(): List<VoiceDeviceItem> {
        val am = audioManager ?: return listOf(
            VoiceDeviceItem("speaker", "Speaker", "speaker", AudioDeviceInfo.TYPE_BUILTIN_SPEAKER, null)
        )
        val rawDevices = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
            try {
                am.availableCommunicationDevices.ifEmpty {
                    am.getDevices(AudioManager.GET_DEVICES_OUTPUTS).toList()
                }
            } catch (_: Throwable) {
                am.getDevices(AudioManager.GET_DEVICES_OUTPUTS).toList()
            }
        } else {
            am.getDevices(AudioManager.GET_DEVICES_OUTPUTS).toList()
        }

        val out = ArrayList<VoiceDeviceItem>()
        val seenIds = HashSet<String>()
        for (d in rawDevices) {
            val typeStr = classifyDeviceType(d.type) ?: continue
            val itemId = when (typeStr) {
                "speaker" -> "speaker"
                "earpiece" -> "earpiece"
                else -> "dev-${d.id}"
            }
            if (!seenIds.add(itemId)) continue
            val label = when (typeStr) {
                "speaker" -> "Speaker"
                "earpiece" -> "Earpiece"
                "wired" -> d.productName?.toString()?.trim()?.takeIf { it.isNotEmpty() } ?: "Wired Headset"
                "bluetooth" -> d.productName?.toString()?.trim()?.takeIf { it.isNotEmpty() } ?: "Bluetooth Audio"
                else -> d.productName?.toString()?.trim()?.takeIf { it.isNotEmpty() } ?: "Audio Device"
            }
            out.add(VoiceDeviceItem(itemId, label, typeStr, d.type, d.id))
        }
        if (out.none { it.id == "speaker" }) {
            out.add(VoiceDeviceItem("speaker", "Speaker", "speaker", AudioDeviceInfo.TYPE_BUILTIN_SPEAKER, null))
        }
        return out
    }

    private fun classifyDeviceType(androidType: Int): String? {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
            if (androidType == AudioDeviceInfo.TYPE_BLE_HEADSET ||
                androidType == AudioDeviceInfo.TYPE_BLE_SPEAKER
            ) {
                return "bluetooth"
            }
        }
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.P &&
            androidType == AudioDeviceInfo.TYPE_HEARING_AID
        ) {
            return "bluetooth"
        }
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O &&
            androidType == AudioDeviceInfo.TYPE_USB_HEADSET
        ) {
            return "wired"
        }
        return when (androidType) {
            AudioDeviceInfo.TYPE_BUILTIN_SPEAKER -> "speaker"
            AudioDeviceInfo.TYPE_BUILTIN_EARPIECE -> "earpiece"
            AudioDeviceInfo.TYPE_WIRED_HEADSET,
            AudioDeviceInfo.TYPE_WIRED_HEADPHONES,
            AudioDeviceInfo.TYPE_USB_DEVICE -> "wired"
            AudioDeviceInfo.TYPE_BLUETOOTH_SCO -> "bluetooth"
            else -> null
        }
    }

    private fun selectTargetDevice(devices: List<VoiceDeviceItem>, route: String): VoiceDeviceItem? {
        return when (route) {
            "auto" -> devices.firstOrNull { it.type == "bluetooth" }
                ?: devices.firstOrNull { it.type == "wired" }
                ?: devices.firstOrNull { it.type == "speaker" }
                ?: devices.firstOrNull()
            "speaker", "earpiece", "bluetooth", "wired" ->
                devices.firstOrNull { it.type == route }
                    ?: devices.firstOrNull { it.type == "speaker" }
                    ?: devices.firstOrNull()
            else -> devices.firstOrNull { it.id == route }
                ?: devices.firstOrNull { it.type == "speaker" }
                ?: devices.firstOrNull()
        }
    }

    private fun updateForegroundNotification() {
        if (voiceSessionActive) {
            val sub = when (serverState) {
                "connecting" -> "Connecting..."
                "listening" -> "Listening"
                "thinking" -> "Thinking..."
                "speaking" -> "Speaking"
                "error" -> lastError ?: "Voice error"
                else -> "Active"
            }
            VoiceTalkService.update(appCtx, "HyperDeck Voice Talk", sub, localMuted)
        } else if (phoneMicActive) {
            VoiceTalkService.update(
                appCtx,
                "HyperDeck Phone Mic",
                "Streaming mic (${captureSampleRateHz} Hz)",
                localMuted
            )
        }
    }

    private fun buildStateObject(): JSONObject {
        val base = lastServerStatusJson?.let { JSONObject(it.toString()) } ?: JSONObject()
        if (!base.has("enabled")) base.put("enabled", true)
        if (!base.has("state")) base.put("state", serverState)
        if (voiceSessionActive && base.optString("state", "idle") == "idle") {
            base.put("state", if (serverState == "idle") "connecting" else serverState)
        }
        base.put("available", available())
        base.put("active", voiceSessionActive)
        base.put("capturing", captureRunning)
        base.put("phoneMicActive", phoneMicActive)
        base.put("permissionGranted", hasRecordPermission())
        base.put("muted", localMuted)
        base.put("micLevel", if (captureRunning) micLevel.toDouble() else base.optDouble("micLevel", 0.0))
        base.put("outputLevel", maxOf(outputLevel, liveOutputRms).toDouble())
        base.put("playbackTarget", playbackTarget)
        base.put("audioRoute", activeRoute)
        base.put("activeDeviceId", activeDeviceId)
        base.put("aecEnabled", aecActive)
        base.put("nsEnabled", nsActive)
        base.put("sampleRateHz", captureSampleRateHz)
        if (lastError != null) {
            base.put("lastError", lastError)
        }
        return base
    }

    private fun emitStateEvent(eventType: String) {
        val status = buildStateObject()
        val payload = JSONObject().apply {
            put("type", eventType)
            put("status", status)
            put("phoneMicActive", phoneMicActive)
        }.toString()
        onVoiceEventJson(payload)
    }

    private fun emitDevicesEvent() {
        val payload = JSONObject().apply {
            put("type", "voice.devices")
            put("devices", JSONObject(devicesJson()))
        }.toString()
        onVoiceEventJson(payload)
    }

    private fun emitLocalError(message: String, code: String? = null) {
        lastError = message
        val data = JSONObject().apply {
            put("error", message)
            if (!code.isNullOrBlank()) put("code", code)
        }
        val payload = JSONObject().apply {
            put("type", "voice.error")
            put("status", buildStateObject())
            put("data", data)
        }.toString()
        onVoiceEventJson(payload)
    }

    private fun computePcm16Rms(bytes: ByteArray, offset: Int = 0, len: Int = bytes.size): Float {
        val end = minOf(bytes.size, offset + len)
        if (end - offset < 2) return 0f
        var sumSq = 0.0
        var i = offset
        var count = 0
        while (i + 1 < end) {
            val lo = bytes[i].toInt() and 0xFF
            val hi = bytes[i + 1].toInt()
            val sample = (hi shl 8) or lo
            val norm = sample / 32768.0
            sumSq += norm * norm
            i += 2
            count++
        }
        return if (count > 0) sqrt(sumSq / count).toFloat().coerceIn(0f, 1f) else 0f
    }
}
