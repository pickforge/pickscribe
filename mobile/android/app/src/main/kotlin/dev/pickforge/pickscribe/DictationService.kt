package dev.pickforge.pickscribe

import android.Manifest
import android.accessibilityservice.AccessibilityService
import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.content.IntentFilter
import android.content.SharedPreferences
import android.content.res.Configuration
import android.content.pm.PackageManager
import android.os.Build
import android.os.Handler
import android.os.Looper
import android.os.PowerManager
import android.util.Log
import android.view.WindowManager
import android.view.accessibility.AccessibilityEvent
import android.view.accessibility.AccessibilityNodeInfo
import android.view.accessibility.AccessibilityWindowInfo
import io.flutter.embedding.engine.FlutterEngineCache
import io.flutter.plugin.common.MethodChannel

/**
 * Shows the bubble while a text field has the keyboard, records when the bubble is tapped,
 * hands the audio to the Dart pipeline, and puts the result in the field.
 */
class DictationService : AccessibilityService(), Bubble.Actions {
    private enum class State { IDLE, LISTENING, THINKING }

    private lateinit var prefs: BubblePrefs
    private lateinit var bubble: Bubble
    private lateinit var caption: Caption
    private lateinit var pipeline: MethodChannel
    private lateinit var thermal: ThermalMonitor
    private val recorder = Recorder()
    private val main = Handler(Looper.getMainLooper())
    private var screenReceiverRegistered = false
    private var screenOn = true
    private var currentEventMask = -1
    private val refreshTask = Runnable { refresh() }
    private val screenReceiver = object : BroadcastReceiver() {
        override fun onReceive(context: Context, intent: Intent) {
            when (intent.action) {
                Intent.ACTION_SCREEN_OFF -> {
                    screenOn = false
                    main.removeCallbacks(refreshTask)
                    if (state == State.IDLE) {
                        bubble.hide()
                        setEventMask(EVENTS_SCREEN_OFF)
                        pipeline.invokeMethod("rest", null)
                    }
                }
                Intent.ACTION_SCREEN_ON -> {
                    screenOn = true
                    if (state == State.IDLE) {
                        setEventMask(EVENTS_IDLE)
                        scheduleRefresh(REFRESH_FAST_MS)
                    }
                }
            }
        }
    }

    // Sends the audio to the pipeline while the user speaks, so a streaming model keeps up and
    // Whisper can transcribe finished parts.
    private val streamAudio = object : Runnable {
        override fun run() {
            if (state != State.LISTENING) return
            val pcm = recorder.takeNew()
            if (pcm.isNotEmpty()) {
                pipeline.invokeMethod(
                    "audio",
                    mapOf("session" to session, "pcm" to pcm, "thermal" to thermal.status),
                )
            }
            main.postDelayed(this, STREAM_MS)
        }
    }
    private var state = State.IDLE
    private var raw = false
    private var field: AccessibilityNodeInfo? = null

    // The app the bubble was last shown over, for "Always in this app" after focus moves.
    private var bubbleApp: String? = null

    // Each dictation gets a number, so a result that arrives after a cancel is dropped.
    private var session = 0

    // After a cold start, Dart keeps only the newest message until its pipeline listens. So
    // nothing else goes out before Dart answers "begin", and the recorder keeps the audio.
    private var begun = false
    private var finishWhenBegun: (() -> Unit)? = null
    private var lastVisibility: String? = null
    private val prefsListener = SharedPreferences.OnSharedPreferenceChangeListener { _, _ ->
        bubble.applyPrefs()
        refresh()
    }

    override fun onServiceConnected() {
        prefs = BubblePrefs(this)
        bubble = Bubble(this, prefs, this)
        val wrap = WindowManager.LayoutParams.WRAP_CONTENT
        caption = Caption(this, bubble.overlayParams(wrap, wrap))
        // The caption follows a drag, the slide to the edge, a rotation, and a fold.
        bubble.onMoved = { caption.place(bubble.frame, bubble.area) }
        prefs.listen(prefsListener)
        thermal = ThermalMonitor(this).also { it.start() }
        screenOn = getSystemService(PowerManager::class.java)?.isInteractive ?: true
        val screenFilter = IntentFilter().apply {
            addAction(Intent.ACTION_SCREEN_OFF)
            addAction(Intent.ACTION_SCREEN_ON)
        }
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
            registerReceiver(screenReceiver, screenFilter, Context.RECEIVER_NOT_EXPORTED)
        } else {
            registerReceiver(screenReceiver, screenFilter)
        }
        screenReceiverRegistered = true
        val engine = FlutterEngineCache.getInstance().get(PickScribeApplication.ENGINE_ID)
            ?: error("the Flutter engine starts with the application")
        pipeline = MethodChannel(engine.dartExecutor.binaryMessenger, PIPELINE_CHANNEL)
        pipeline.setMethodCallHandler { call, result ->
            if (call.method == "partial") {
                showPartial(call.argument<Int>("session"), call.argument<String>("text"))
                result.success(null)
            } else {
                result.notImplemented()
            }
        }
        refresh()
    }

    override fun onAccessibilityEvent(event: AccessibilityEvent) {
        if (state != State.IDLE || !screenOn) return
        val type = event.eventType
        if (bubble.isShown &&
            (type == AccessibilityEvent.TYPE_VIEW_TEXT_SELECTION_CHANGED ||
                type == AccessibilityEvent.TYPE_VIEW_CLICKED)
        ) {
            return
        }
        val delay = if (type == AccessibilityEvent.TYPE_WINDOWS_CHANGED ||
            type == AccessibilityEvent.TYPE_WINDOW_STATE_CHANGED
        ) {
            REFRESH_FAST_MS
        } else {
            REFRESH_DEBOUNCE_MS
        }
        scheduleRefresh(delay)
    }

    private fun scheduleRefresh(delayMs: Long) {
        main.removeCallbacks(refreshTask)
        main.postDelayed(refreshTask, delayMs)
    }

    // Updates Android's accessibility filter only when the desired mask changes, keeping the
    // process asleep (and frozen by Samsung Freecess) when the keyboard is closed or screen off.
    private fun setEventMask(mask: Int) {
        if (mask == currentEventMask) return
        val info = serviceInfo ?: return
        info.eventTypes = mask
        serviceInfo = info
        currentEventMask = mask
    }

    override fun onInterrupt() = Unit

    override fun onConfigurationChanged(newConfig: Configuration) {
        super.onConfigurationChanged(newConfig)
        if (::bubble.isInitialized) bubble.applyPrefs()
    }

    override fun onDestroy() {
        // A result that arrives after this point must not touch the clipboard or the windows.
        main.removeCallbacks(refreshTask)
        if (state != State.IDLE) stopWork()
        session++
        state = State.IDLE
        field = null
        finishWhenBegun = null
        // The system can unbind the service before it connects.
        if (screenReceiverRegistered) {
            unregisterReceiver(screenReceiver)
            screenReceiverRegistered = false
        }
        if (::thermal.isInitialized) thermal.stop()
        if (::prefs.isInitialized) prefs.stopListening(prefsListener)
        if (::pipeline.isInitialized) pipeline.setMethodCallHandler(null)
        if (::caption.isInitialized) caption.remove()
        if (::bubble.isInitialized) bubble.destroy()
        super.onDestroy()
    }

    /** Shows the bubble over a focused, editable, non-password field while the keyboard is up. */
    private fun refresh() {
        if (state != State.IDLE) return
        if (!screenOn) {
            bubble.hide()
            setEventMask(EVENTS_SCREEN_OFF)
            pipeline.invokeMethod("rest", null)
            return
        }
        if (!keyboardVisible()) {
            logVisibility(null, "the keyboard is closed")
            bubble.hide()
            setEventMask(EVENTS_IDLE)
            return
        }
        val focused = findFocus(AccessibilityNodeInfo.FOCUS_INPUT)
        val app = focused?.packageName?.toString()
        val hiddenBecause = when {
            focused == null -> "no field has input focus"
            !focused.isEditable -> "the focused view is not editable"
            focused.isPassword -> "the field is a password"
            !prefs.allows(app) -> "the bubble is snoozed or blocked here"
            else -> null
        }
        logVisibility(app, hiddenBecause)
        if (hiddenBecause == null) {
            bubbleApp = app
            setEventMask(EVENTS_BUBBLE_SHOWN)
            // The model loads now, so the first tap does not wait for it.
            if (bubble.show()) pipeline.invokeMethod("warm", null)
        } else {
            bubble.hide()
            setEventMask(EVENTS_KEYBOARD_OPEN_HIDDEN)
        }
    }

    // Logs only the app and the reason, never field contents, and only when they change.
    private fun logVisibility(app: String?, hiddenBecause: String?) {
        val line = if (hiddenBecause == null) "bubble shown in $app" else "bubble hidden in $app: $hiddenBecause"
        if (line == lastVisibility) return
        lastVisibility = line
        Log.d(TAG, line)
    }

    private fun keyboardVisible() =
        windows.any { it.type == AccessibilityWindowInfo.TYPE_INPUT_METHOD }

    override fun onTap() {
        when (state) {
            State.IDLE -> start(raw = false)
            State.LISTENING -> stop()
            State.THINKING -> cancel()
        }
    }

    override fun onLongPress() {
        if (state == State.IDLE) start(raw = true)
    }

    override fun onDropped() {
        if (state == State.IDLE) bubble.showSnoozeMenu() else cancel()
    }

    override fun onSnooze(choice: Bubble.Snooze) {
        when (choice) {
            Bubble.Snooze.MINUTES_15 -> prefs.snooze(15)
            Bubble.Snooze.HOUR -> prefs.snooze(60)
            Bubble.Snooze.TOMORROW -> prefs.snoozeUntilTomorrow()
            Bubble.Snooze.ALWAYS_HERE -> bubbleApp?.let(prefs::block)
        }
        refresh()
    }

    private fun start(raw: Boolean) {
        if (checkSelfPermission(Manifest.permission.RECORD_AUDIO) != PackageManager.PERMISSION_GRANTED) {
            say(R.string.microphone_needed)
            return
        }
        field = findFocus(AccessibilityNodeInfo.FOCUS_INPUT)
        try {
            recorder.start()
        } catch (error: IllegalStateException) {
            say(R.string.microphone_unavailable)
            return
        }
        this.raw = raw
        session++
        state = State.LISTENING
        main.removeCallbacks(refreshTask)
        // No accessibility IPC is needed while recording or thinking.
        setEventMask(EVENTS_SCREEN_OFF)
        begun = false
        finishWhenBegun = null
        val mine = session
        // The pipeline loads the model now, while the user speaks.
        pipeline.invokeMethod(
            "begin",
            mapOf("session" to session, "thermal" to thermal.status),
            object : MethodChannel.Result {
                override fun success(result: Any?) {
                    if (mine != session || state == State.IDLE) return
                    begun = true
                    val send = finishWhenBegun
                    finishWhenBegun = null
                    if (state == State.LISTENING) main.post(streamAudio) else send?.invoke()
                }

                // Such as no model to transcribe with, which the user should learn before speaking.
                override fun error(code: String, message: String?, details: Any?) {
                    if (mine == session) cancel(message)
                }

                override fun notImplemented() {
                    if (mine == session) cancel()
                }
            },
        )
        bubble.view.listening(raw) { recorder.level }
    }

    private fun stop() {
        main.removeCallbacks(streamAudio)
        val rest = recorder.stop()
        val mine = session
        val problem = when {
            recorder.silenced -> R.string.microphone_unavailable
            recorder.length < Recorder.RATE / 4 -> R.string.too_short
            else -> null
        }
        if (problem != null) {
            pipeline.invokeMethod("cancel", null)
            say(problem)
            finish()
            return
        }
        state = State.THINKING
        bubble.view.thinking()
        val app = field?.packageName?.toString()
        val send = {
            pipeline.invokeMethod(
                "finish",
                mapOf(
                    "session" to mine,
                    "pcm" to rest,
                    "raw" to raw,
                    "app" to app,
                    "thermal" to thermal.status,
                ),
                object : MethodChannel.Result {
                    override fun success(result: Any?) {
                        if (mine == session) deliver(result as? Map<*, *>)
                    }

                    override fun error(code: String, message: String?, details: Any?) {
                        if (mine != session) return
                        say(message ?: code)
                        finish()
                    }

                    override fun notImplemented() {
                        if (mine == session) finish()
                    }
                },
            )
        }
        if (begun) send() else finishWhenBegun = send
    }

    /**
     * Stops a recording or drops the transcription in progress, without inserting anything, and
     * says [reason] or that it was cancelled.
     */
    private fun cancel(reason: String? = null) {
        if (state == State.IDLE) return
        stopWork()
        session++
        say(reason ?: getString(R.string.cancelled))
        finish()
    }

    // Parts of a recording may be transcribing while it is still going, so both states cancel.
    private fun stopWork() {
        if (state == State.LISTENING) {
            main.removeCallbacks(streamAudio)
            recorder.stop()
        }
        pipeline.invokeMethod("cancel", null)
    }

    // The text so far from a streaming model, for the current dictation only.
    private fun showPartial(forSession: Int?, text: String?) {
        if (forSession != session || (state != State.LISTENING && state != State.THINKING)) return
        bubble.removeHint()
        caption.show(text.orEmpty(), bubble.frame, bubble.area)
    }

    private fun deliver(result: Map<*, *>?) {
        val text = result?.get("text") as? String
        val id = result?.get("id") as? String
        if (text.isNullOrBlank()) {
            say(R.string.nothing_heard)
        } else {
            keep(id, TextInserter.insert(this, field, text))
        }
        finish()
    }

    // History takes the text only now, so a cancelled dictation is never stored. The answer
    // says whether History kept it.
    private fun keep(id: String?, inserted: Boolean) {
        val mine = session
        val report = { saved: Boolean ->
            if (!inserted && mine == session) {
                say(if (saved) R.string.paste_failed else R.string.paste_failed_unsaved)
            }
        }
        if (id == null) {
            report(false)
            return
        }
        pipeline.invokeMethod(
            "delivered",
            mapOf("id" to id, "ok" to inserted),
            object : MethodChannel.Result {
                override fun success(result: Any?) = report(result == true)

                override fun error(code: String, message: String?, details: Any?) = report(false)

                override fun notImplemented() = report(false)
            },
        )
    }

    private fun finish() {
        caption.remove()
        field = null
        finishWhenBegun = null
        state = State.IDLE
        bubble.view.idle()
        refresh()
    }

    private fun say(message: Int) = say(getString(message))

    // A hint and the caption share the space beside the bubble.
    private fun say(message: String) {
        caption.remove()
        bubble.say(message)
    }

    companion object {
        const val PIPELINE_CHANNEL = "pickscribe/pipeline"
        private const val STREAM_MS = 100L
        private const val REFRESH_FAST_MS = 60L
        private const val REFRESH_DEBOUNCE_MS = 120L
        private const val EVENTS_SCREEN_OFF = 0
        private const val EVENTS_IDLE = AccessibilityEvent.TYPE_WINDOWS_CHANGED
        private const val EVENTS_BUBBLE_SHOWN =
            AccessibilityEvent.TYPE_WINDOWS_CHANGED or
                AccessibilityEvent.TYPE_WINDOW_STATE_CHANGED or
                AccessibilityEvent.TYPE_VIEW_FOCUSED
        private const val EVENTS_KEYBOARD_OPEN_HIDDEN =
            EVENTS_BUBBLE_SHOWN or
                AccessibilityEvent.TYPE_VIEW_CLICKED or
                AccessibilityEvent.TYPE_VIEW_TEXT_SELECTION_CHANGED
        private const val TAG = "PickScribe"
    }
}
