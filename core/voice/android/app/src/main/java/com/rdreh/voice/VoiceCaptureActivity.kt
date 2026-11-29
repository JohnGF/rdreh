package com.rdreh.voice

import android.Manifest
import android.animation.ObjectAnimator
import android.animation.ValueAnimator
import android.content.Intent
import android.content.pm.PackageManager
import android.graphics.Color
import android.graphics.drawable.GradientDrawable
import android.os.Bundle
import android.speech.RecognitionListener
import android.speech.RecognizerIntent
import android.speech.SpeechRecognizer
import android.speech.tts.TextToSpeech
import android.speech.tts.UtteranceProgressListener
import android.view.Gravity
import android.view.View
import android.view.WindowManager
import android.widget.Button
import android.widget.FrameLayout
import android.widget.LinearLayout
import android.widget.TextView
import androidx.appcompat.app.AppCompatActivity
import androidx.core.content.ContextCompat
import org.json.JSONArray
import org.json.JSONObject
import java.util.Locale
import kotlin.concurrent.thread

class VoiceCaptureActivity : AppCompatActivity(), TextToSpeech.OnInitListener {
    private lateinit var pulseDot: View
    private lateinit var levelBar: View
    private lateinit var statusView: TextView
    private var pulseAnim: ObjectAnimator? = null
    private var recognizer: SpeechRecognizer? = null
    private var tts: TextToSpeech? = null
    private var ttsReady = false
    private var autoContinue = true
    private var pendingTranscript: String? = null
    private var activeWorkspace: Int? = null
    private var selectedPane: Int? = null

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        window.setLayout(WindowManager.LayoutParams.MATCH_PARENT, WindowManager.LayoutParams.MATCH_PARENT)

        pulseDot = View(this).apply {
            background = GradientDrawable().apply {
                shape = GradientDrawable.OVAL
                setColor(Color.parseColor("#38BDF8"))
            }
            layoutParams = LinearLayout.LayoutParams(42, 42).apply {
                gravity = Gravity.CENTER_HORIZONTAL
                bottomMargin = 16
            }
        }

        levelBar = View(this).apply {
            background = GradientDrawable().apply {
                cornerRadius = 12f
                setColor(Color.parseColor("#22C55E"))
            }
            layoutParams = LinearLayout.LayoutParams(220, 12).apply {
                gravity = Gravity.CENTER_HORIZONTAL
                bottomMargin = 20
            }
            scaleX = 0.2f
        }

        statusView = TextView(this).apply {
            text = "Starting mic..."
            textSize = 17f
            setTextColor(Color.WHITE)
            gravity = Gravity.CENTER
            setPadding(16, 4, 16, 20)
        }

        val btnRow = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = Gravity.CENTER_HORIZONTAL
            addView(Button(this@VoiceCaptureActivity).apply {
                text = "Listen"
                setOnClickListener { restartListening() }
            })
            addView(Button(this@VoiceCaptureActivity).apply {
                text = "Dashboard"
                setOnClickListener {
                    startActivity(Intent(this@VoiceCaptureActivity, MainActivity::class.java))
                    finish()
                }
            })
            addView(Button(this@VoiceCaptureActivity).apply {
                text = "Dismiss"
                setOnClickListener { finish() }
            })
        }

        val safetyBtn = Button(this).apply {
            fun refresh() {
                val on = Prefs.getSafetyMode(this@VoiceCaptureActivity)
                text = if (on) "Safety: ON (confirm)" else "Safety: OFF"
                setTextColor(if (on) Color.parseColor("#38BDF8") else Color.parseColor("#94A3B8"))
            }
            refresh()
            textSize = 12f
            setBackgroundColor(Color.TRANSPARENT)
            setOnClickListener {
                val next = !Prefs.getSafetyMode(this@VoiceCaptureActivity)
                Prefs.setSafetyMode(this@VoiceCaptureActivity, next)
                refresh()
            }
        }

        val bubbleCard = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            gravity = Gravity.CENTER_HORIZONTAL
            setPadding(44, 36, 44, 32)
            background = GradientDrawable().apply {
                cornerRadius = 48f
                setColor(Color.parseColor("#E60F172A"))
                setStroke(2, Color.parseColor("#334155"))
            }
            layoutParams = FrameLayout.LayoutParams(
                FrameLayout.LayoutParams.MATCH_PARENT,
                FrameLayout.LayoutParams.WRAP_CONTENT,
                Gravity.BOTTOM,
            ).apply {
                setMargins(32, 32, 32, 96)
            }
            setOnClickListener { /* keep clicks inside bubble */ }
            addView(pulseDot)
            addView(levelBar)
            addView(statusView)
            addView(btnRow)
            addView(safetyBtn)
        }

        val backdrop = FrameLayout(this).apply {
            setBackgroundColor(Color.TRANSPARENT)
            setOnClickListener { finish() }
            addView(bubbleCard)
        }
        setContentView(backdrop)

        tts = TextToSpeech(this, this)
        if (ContextCompat.checkSelfPermission(this, Manifest.permission.RECORD_AUDIO)
            != PackageManager.PERMISSION_GRANTED
        ) {
            statusView.text = "Microphone permission required. Open rdreh-voice to grant."
            return
        }
        startPulseAnimation()
        startListening()
    }

    private fun startPulseAnimation() {
        pulseAnim = ObjectAnimator.ofFloat(pulseDot, View.ALPHA, 1f, 0.25f).apply {
            duration = 550
            repeatCount = ValueAnimator.INFINITE
            repeatMode = ValueAnimator.REVERSE
            start()
        }
    }

    private fun stopPulseAnimation(colorHex: String) {
        pulseAnim?.cancel()
        pulseDot.alpha = 1f
        (pulseDot.background as? GradientDrawable)?.setColor(Color.parseColor(colorHex))
    }

    override fun onInit(status: Int) {
        if (status == TextToSpeech.SUCCESS) {
            tts?.language = Locale.US
            tts?.setSpeechRate(1.08f)
            tts?.setOnUtteranceProgressListener(object : UtteranceProgressListener() {
                override fun onStart(utteranceId: String?) {}
                override fun onDone(utteranceId: String?) {
                    if (autoContinue && utteranceId == "cmd-reply") {
                        runOnUiThread {
                            statusView.postDelayed({
                                if (!isFinishing && !isDestroyed) restartListening()
                            }, 350)
                        }
                    }
                }
                @Deprecated("Deprecated in Java")
                override fun onError(utteranceId: String?) {}
            })
            ttsReady = true
        }
    }

    private fun restartListening() {
        startPulseAnimation()
        startListening()
    }

    private fun startListening() {
        BluetoothAudioHelper.enableBluetoothMic(this)
        if (recognizer == null) {
            recognizer = SpeechRecognizer.createSpeechRecognizer(this).apply {
                setRecognitionListener(object : RecognitionListener {
                override fun onReadyForSpeech(params: Bundle?) {
                    (pulseDot.background as? GradientDrawable)?.setColor(Color.parseColor("#22C55E"))
                    statusView.text = "Listening — speak now"
                }

                override fun onBeginningOfSpeech() {
                    statusView.text = "Hearing you..."
                }

                override fun onRmsChanged(rmsdB: Float) {
                    val norm = ((rmsdB + 2f) / 12f).coerceIn(0.15f, 1.0f)
                    levelBar.scaleX = norm
                }

                override fun onBufferReceived(buffer: ByteArray?) {}
                override fun onEndOfSpeech() {
                    levelBar.scaleX = 0.2f
                    (pulseDot.background as? GradientDrawable)?.setColor(Color.parseColor("#FBBF24"))
                    statusView.text = "Processing..."
                }

                override fun onError(error: Int) {
                    BluetoothAudioHelper.disableBluetoothMic(this@VoiceCaptureActivity)
                    when (error) {
                        SpeechRecognizer.ERROR_NO_MATCH,
                        SpeechRecognizer.ERROR_SPEECH_TIMEOUT -> {
                            stopPulseAnimation("#38BDF8")
                            statusView.text = "Tap Listen to speak"
                        }
                        SpeechRecognizer.ERROR_RECOGNIZER_BUSY,
                        11 /* ERROR_SERVER_DISCONNECTED */ -> {
                            if (error == 11) {
                                recognizer?.destroy()
                                recognizer = null
                            }
                            stopPulseAnimation("#FBBF24")
                            statusView.text = "Reconnecting mic..."
                            statusView.postDelayed({
                                if (!isFinishing && !isDestroyed) restartListening()
                            }, 500)
                        }
                        else -> {
                            stopPulseAnimation("#EF4444")
                            statusView.text = "Speech error ($error) — tap Listen"
                        }
                    }
                }

                override fun onResults(results: Bundle) {
                    stopPulseAnimation("#38BDF8")
                    BluetoothAudioHelper.disableBluetoothMic(this@VoiceCaptureActivity)
                    val matches = results.getStringArrayList(SpeechRecognizer.RESULTS_RECOGNITION)
                        ?.map { it.trim() }
                        ?.filter { it.isNotEmpty() }
                        .orEmpty()
                    val text = matches.firstOrNull().orEmpty()
                    if (text.isEmpty()) {
                        statusView.text = "Nothing heard."
                        return
                    }
                    val pending = pendingTranscript
                    if (pending != null) {
                        val reply = text.lowercase().trimEnd('.', '!', '?')
                        if (reply in setOf("yes", "yep", "yeah", "confirm", "ok", "okay", "send", "send it")) {
                            pendingTranscript = null
                            statusView.text = "Confirmed: $pending"
                            dispatchCommand(pending, confirmed = true)
                            return
                        }
                        if (reply in setOf("no", "nope", "cancel", "stop", "never mind", "nevermind")) {
                            pendingTranscript = null
                            statusView.text = "Cancelled."
                            if (ttsReady) {
                                tts?.speak("Cancelled.", TextToSpeech.QUEUE_FLUSH, null, "cmd-reply")
                            }
                            return
                        }
                        pendingTranscript = null
                    }
                    val scores = results.getFloatArray(SpeechRecognizer.CONFIDENCE_SCORES)
                    val confidence = scores?.firstOrNull()?.takeIf { it >= 0f }
                    val confLabel = confidence?.let {
                        val pct = (it * 100).toInt()
                        if (it < 0.65f) " ($pct% low)" else " ($pct%)"
                    }.orEmpty()
                    statusView.text = "Heard$confLabel: $text"
                    dispatchCommand(text, confidence, matches.take(5))
                }

                override fun onPartialResults(partialResults: Bundle?) {
                    val partial = partialResults?.getStringArrayList(SpeechRecognizer.RESULTS_RECOGNITION)
                        ?.firstOrNull()
                        ?.trim()
                    if (!partial.isNullOrEmpty()) {
                        statusView.text = partial
                    }
                }

                override fun onEvent(eventType: Int, params: Bundle?) {}
                })
            }
        }
        val intent = Intent(RecognizerIntent.ACTION_RECOGNIZE_SPEECH).apply {
            putExtra(RecognizerIntent.EXTRA_LANGUAGE_MODEL, RecognizerIntent.LANGUAGE_MODEL_FREE_FORM)
            putExtra(RecognizerIntent.EXTRA_LANGUAGE, "en-US")
            putExtra(RecognizerIntent.EXTRA_MAX_RESULTS, 5)
            putExtra(RecognizerIntent.EXTRA_PARTIAL_RESULTS, true)
            putExtra(RecognizerIntent.EXTRA_SPEECH_INPUT_COMPLETE_SILENCE_LENGTH_MILLIS, 2500L)
            putExtra(RecognizerIntent.EXTRA_SPEECH_INPUT_POSSIBLY_COMPLETE_SILENCE_LENGTH_MILLIS, 2000L)
        }
        recognizer?.startListening(intent)
    }

    private fun dispatchCommand(
        transcript: String,
        confidence: Float? = null,
        alternatives: List<String> = emptyList(),
        confirmed: Boolean = false,
    ) {
        val url = Prefs.getUrl(this)
        val token = Prefs.getToken(this)
        val payload = JSONObject()
            .put("transcript", transcript)
            .put("view_mode", if (activeWorkspace == null) "agents" else "workspace")
            .put("active_workspace", activeWorkspace)
            .put("default_pane", selectedPane)
            .put("safety_mode", Prefs.getSafetyMode(this))
        if (confidence != null) {
            payload.put("confidence", confidence.toDouble())
        }
        if (alternatives.isNotEmpty()) {
            payload.put("alternatives", JSONArray(alternatives))
        }
        if (confirmed) {
            payload.put("confirmed", true)
        }
        thread {
            val res = runCatching {
                RdrApiClient.postJson(
                    url,
                    token,
                    "/api/command",
                    payload,
                )
            }.getOrElse { JSONObject().put("error", it.message ?: "Request failed") }

            val action = res.optString("action", "")
            val spoken = res.optString("spoken", "").ifEmpty { res.optString("error", "Done.") }
            runOnUiThread {
                if (res.optBoolean("ok") && action == "switch_view") {
                    activeWorkspace = if (res.has("workspace_index")) res.getInt("workspace_index") else null
                    selectedPane = if (res.has("pane")) res.getInt("pane") else null
                } else if (res.optBoolean("ok") && action == "focus") {
                    selectedPane = res.optInt("pane")
                }
                if (action == "confirm") {
                    pendingTranscript = res.optString("pending_transcript").ifEmpty { transcript }
                }
                statusView.text = spoken
                if (ttsReady) {
                    tts?.speak(spoken, TextToSpeech.QUEUE_FLUSH, null, "cmd-reply")
                } else if (autoContinue && !isFinishing && !isDestroyed) {
                    statusView.postDelayed({ if (!isFinishing && !isDestroyed) restartListening() }, 800)
                }
            }
        }
    }

    override fun onDestroy() {
        pulseAnim?.cancel()
        BluetoothAudioHelper.disableBluetoothMic(this)
        recognizer?.destroy()
        tts?.shutdown()
        super.onDestroy()
    }
}
