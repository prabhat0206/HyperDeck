package com.prabhat.hyperdeck.plugin

import android.Manifest
import android.app.Activity
import android.content.Intent
import android.content.pm.PackageManager
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.speech.RecognitionListener
import android.speech.RecognizerIntent
import android.speech.SpeechRecognizer
import androidx.core.app.ActivityCompat
import androidx.core.content.ContextCompat
import java.util.concurrent.atomic.AtomicInteger

class DictationController(
    private val activity: Activity,
    private val onSpeech: (kind: String, text: String, sessionId: Int) -> Unit
) {
    private val mainHandler = Handler(Looper.getMainLooper())
    private val nextId = AtomicInteger(1)

    private var recognizer: SpeechRecognizer? = null
    private var activeSession = 0
    private var pendingLang: String = ""
    private var pendingOffline: Boolean = false
    private var pendingSession: Int = 0

    companion object {
        const val REQ_RECORD_AUDIO = 4102
    }

    fun available(): Boolean = SpeechRecognizer.isRecognitionAvailable(activity)

    fun start(language: String, offline: Boolean): Int {
        if (!available()) {
            val id = nextId.getAndIncrement()
            mainHandler.post { onSpeech("error", "unavailable", id) }
            return id
        }

        val granted = ContextCompat.checkSelfPermission(
            activity,
            Manifest.permission.RECORD_AUDIO
        ) == PackageManager.PERMISSION_GRANTED

        val id = nextId.getAndIncrement()
        if (!granted) {
            if (ActivityCompat.shouldShowRequestPermissionRationale(activity, Manifest.permission.RECORD_AUDIO)) {
                pendingLang = language
                pendingOffline = offline
                pendingSession = id
                ActivityCompat.requestPermissions(
                    activity,
                    arrayOf(Manifest.permission.RECORD_AUDIO),
                    REQ_RECORD_AUDIO
                )
            } else {
                pendingLang = language
                pendingOffline = offline
                pendingSession = id
                ActivityCompat.requestPermissions(
                    activity,
                    arrayOf(Manifest.permission.RECORD_AUDIO),
                    REQ_RECORD_AUDIO
                )
            }
            return id
        }

        mainHandler.post { beginInternal(id, language, offline) }
        return id
    }

    fun onPermissionResult(granted: Boolean) {
        val sid = pendingSession
        pendingSession = 0
        if (sid <= 0) return
        if (granted) {
            mainHandler.post { beginInternal(sid, pendingLang, pendingOffline) }
        } else {
            val permanentlyDenied = !ActivityCompat.shouldShowRequestPermissionRationale(
                activity,
                Manifest.permission.RECORD_AUDIO
            )
            onSpeech("error", if (permanentlyDenied) "permission-blocked" else "permission", sid)
        }
    }

    fun stop(sessionId: Int) {
        mainHandler.post {
            if (activeSession == sessionId) {
                recognizer?.stopListening()
            }
        }
    }

    fun cancel(sessionId: Int) {
        mainHandler.post {
            if (activeSession == sessionId || sessionId <= 0) {
                val prev = activeSession
                activeSession = 0
                recognizer?.cancel()
                recognizer?.destroy()
                recognizer = null
                if (prev > 0) {
                    onSpeech("error", "cancelled", prev)
                }
            }
        }
    }

    fun destroy() {
        mainHandler.post {
            activeSession = 0
            recognizer?.cancel()
            recognizer?.destroy()
            recognizer = null
        }
    }

    private fun beginInternal(sessionId: Int, language: String, offline: Boolean) {
        if (activeSession > 0 && activeSession != sessionId) {
            val old = activeSession
            activeSession = 0
            recognizer?.cancel()
            recognizer?.destroy()
            recognizer = null
            onSpeech("error", "cancelled", old)
        }

        activeSession = sessionId
        val sr = SpeechRecognizer.createSpeechRecognizer(activity.applicationContext)
        recognizer = sr
        sr.setRecognitionListener(object : RecognitionListener {
            override fun onReadyForSpeech(params: Bundle?) {
                if (activeSession == sessionId) onSpeech("ready", "", sessionId)
            }

            override fun onBeginningOfSpeech() {}
            override fun onRmsChanged(rmsdB: Float) {}
            override fun onBufferReceived(buffer: ByteArray?) {}
            override fun onEndOfSpeech() {}

            override fun onError(error: Int) {
                if (activeSession != sessionId) return
                activeSession = 0
                sr.destroy()
                if (recognizer === sr) recognizer = null
                val code = when (error) {
                    SpeechRecognizer.ERROR_LANGUAGE_NOT_SUPPORTED,
                    SpeechRecognizer.ERROR_LANGUAGE_UNAVAILABLE -> "offline-unsupported"
                    SpeechRecognizer.ERROR_NETWORK,
                    SpeechRecognizer.ERROR_NETWORK_TIMEOUT -> if (offline) "offline-unavailable" else error.toString()
                    else -> error.toString()
                }
                onSpeech("error", code, sessionId)
            }

            override fun onResults(results: Bundle?) {
                if (activeSession != sessionId) return
                activeSession = 0
                val text = results
                    ?.getStringArrayList(SpeechRecognizer.RESULTS_RECOGNITION)
                    ?.firstOrNull()
                    .orEmpty()
                sr.destroy()
                if (recognizer === sr) recognizer = null
                onSpeech("final", text, sessionId)
            }

            override fun onPartialResults(partialResults: Bundle?) {
                if (activeSession != sessionId) return
                val text = partialResults
                    ?.getStringArrayList(SpeechRecognizer.RESULTS_RECOGNITION)
                    ?.firstOrNull()
                    .orEmpty()
                if (text.isNotEmpty()) {
                    onSpeech("partial", text, sessionId)
                }
            }

            override fun onEvent(eventType: Int, params: Bundle?) {}
        })

        val intent = Intent(RecognizerIntent.ACTION_RECOGNIZE_SPEECH).apply {
            putExtra(RecognizerIntent.EXTRA_LANGUAGE_MODEL, RecognizerIntent.LANGUAGE_MODEL_FREE_FORM)
            putExtra(RecognizerIntent.EXTRA_PARTIAL_RESULTS, true)
            putExtra(RecognizerIntent.EXTRA_MAX_RESULTS, 1)
            if (language.isNotBlank()) {
                putExtra(RecognizerIntent.EXTRA_LANGUAGE, language)
                putExtra(RecognizerIntent.EXTRA_LANGUAGE_PREFERENCE, language)
            }
            if (offline) {
                putExtra(RecognizerIntent.EXTRA_PREFER_OFFLINE, true)
            }
        }
        try {
            sr.startListening(intent)
        } catch (_: Throwable) {
            activeSession = 0
            sr.destroy()
            recognizer = null
            onSpeech("error", "unavailable", sessionId)
        }
    }
}
