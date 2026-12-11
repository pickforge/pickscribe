package dev.pickforge.pickscribe

import android.animation.ValueAnimator
import android.annotation.SuppressLint
import android.content.Context
import android.graphics.Color
import android.graphics.PixelFormat
import android.graphics.Rect
import android.graphics.Typeface
import android.graphics.drawable.GradientDrawable
import android.graphics.drawable.RippleDrawable
import android.content.res.ColorStateList
import android.os.Build
import android.view.Gravity
import android.view.HapticFeedbackConstants
import android.view.MotionEvent
import android.view.View
import android.view.ViewConfiguration
import android.view.WindowInsets
import android.view.WindowManager
import android.view.animation.DecelerateInterpolator
import android.widget.LinearLayout
import android.widget.TextView
import androidx.annotation.RequiresApi
import kotlin.math.abs
import kotlin.math.hypot
import kotlin.math.roundToInt

/**
 * Owns the bubble window and its gestures. A tap goes to the service, a long press starts a raw
 * dictation, and dropping the bubble on the X at the bottom goes to the service too, which
 * cancels a dictation or opens the snooze menu. Dropped anywhere else, the bubble slides to the
 * nearest side edge, so it never rests over the text.
 */
class Bubble(
    private val context: Context,
    private val prefs: BubblePrefs,
    private val actions: Actions,
) {
    interface Actions {
        fun onTap()
        fun onLongPress()
        fun onDropped()
        fun onSnooze(choice: Snooze)
    }

    enum class Snooze { MINUTES_15, HOUR, TOMORROW, ALWAYS_HERE }

    val view = BubbleView(context)
    private val windows = context.getSystemService(WindowManager::class.java)
    // Read each time, since a foldable's two screens can differ.
    private val density get() = context.resources.displayMetrics.density
    private val params = overlayParams(sizePx(), sizePx()).apply { gravity = Gravity.TOP or Gravity.START }
    private var shown = false
    val isShown: Boolean get() = shown
    private var target: TextView? = null
    private var longPressCheck: Runnable? = null
    private var menu: View? = null
    private var hint: TextView? = null
    private val hideHint = Runnable { removeHint() }
    private var settle: ValueAnimator? = null

    init {
        migratePosition()
        attachGestures()
    }

    private fun sizePx() = (prefs.sizeDp * density).toInt()

    /** Where the bubble is on screen, for windows placed beside it. */
    val frame get() = Rect(params.x, params.y, params.x + params.width, params.y + params.height)

    /** Where the bubble may rest, which also holds the windows placed beside it. */
    val area get() = restArea().let { Rect(it.left, it.top, it.right, it.bottom) }

    /** Runs each time the bubble moves, so a window beside it can follow. */
    var onMoved: (() -> Unit)? = null

    private fun dp(value: Int) = (value * density).toInt()

    private fun moved() {
        if (shown) windows.updateViewLayout(view, params)
        onMoved?.invoke()
    }

    /** Shows the bubble. Returns true when it was hidden before. */
    fun show(): Boolean {
        if (shown || menu != null) return false
        applyPrefs()
        windows.addView(view, params)
        shown = true
        return true
    }

    fun hide() {
        if (!shown) return
        // A removed view gets no ACTION_UP, so a pending long press must not outlive it.
        longPressCheck?.let(view::removeCallbacks)
        settle?.cancel()
        hideTarget()
        windows.removeView(view)
        shown = false
    }

    /** Applies size and opacity changes from the settings screen. */
    fun applyPrefs() {
        params.width = sizePx()
        params.height = sizePx()
        view.alpha = prefs.opacity
        // A drag that starts on the bubble at the edge must move it, not go Back.
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
            view.systemGestureExclusionRects = listOf(Rect(0, 0, params.width, params.height))
        }
        placeAtRest()
    }

    // Earlier versions let the bubble rest anywhere and saved pixels. That spot moves to its
    // nearest edge once, before the service listens for changes to the settings.
    private fun migratePosition() {
        val (x, y) = prefs.legacyPosition ?: return
        val (left, top) = legacyOrigin()
        prefs.savePlacement(prefs.placement ?: nearestEdge(x + left, y + top))
    }

    // Where earlier versions counted pixels from. Android 12 and later kept the overlay clear
    // of the camera cutout, and Android 11 kept it clear of the system bars too. Before
    // Android 11 the overlays still count the old way.
    private fun legacyOrigin(): Pair<Int, Int> {
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.R) return 0 to 0
        val kept = if (Build.VERSION.SDK_INT == Build.VERSION_CODES.R) {
            WindowInsets.Type.systemBars() or WindowInsets.Type.displayCutout()
        } else {
            WindowInsets.Type.displayCutout()
        }
        return insets(kept).let { it.left to it.top }
    }

    private fun nearestEdge(x: Int, y: Int) = BubblePlacement.nearest(x, y, sizePx(), restArea())

    // The screen without the status bar, the navigation bar, the camera cutout, and a margin, so
    // the bubble never rests over the clock or the system buttons.
    private fun restArea(): BubblePlacement.Area {
        val margin = dp(EDGE_MARGIN_DP)
        val screen = screen()
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.R) {
            return BubblePlacement.Area(margin, margin, screen.right - margin, screen.bottom - margin)
        }
        val bars = insets(WindowInsets.Type.systemBars() or WindowInsets.Type.displayCutout())
        return BubblePlacement.Area(
            left = screen.left + bars.left + margin,
            top = screen.top + bars.top + margin,
            right = screen.right - bars.right - margin,
            bottom = screen.bottom - bars.bottom - margin,
        )
    }

    @RequiresApi(Build.VERSION_CODES.R)
    private fun insets(types: Int) =
        windows.currentWindowMetrics.windowInsets.getInsetsIgnoringVisibility(types)

    // The screen in the pixels the overlay windows are placed in. Before Android 11 the system
    // places them inside the system bars and the cutout, in the space the configuration gives.
    private fun screen(): Rect {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) return windows.currentWindowMetrics.bounds
        val space = context.resources.configuration
        return Rect(0, 0, dp(space.screenWidthDp), dp(space.screenHeightDp))
    }

    // The saved edge and height on the current screen, which changes when the phone rotates or
    // a foldable opens.
    private fun restPosition(): Pair<Int, Int> {
        val placement = prefs.placement ?: BubblePlacement.DEFAULT
        val area = restArea()
        return placement.x(params.width, area) to placement.y(params.height, area)
    }

    private fun placeAtRest() {
        settle?.cancel()
        val (x, y) = restPosition()
        params.x = x
        params.y = y
        moved()
    }

    /** Slides the bubble from ([x], [y]), where it was dropped or stopped, to its edge. */
    private fun settleFrom(x: Int, y: Int) {
        settle?.cancel()
        if (!shown) return
        val (restX, restY) = restPosition()
        // The window may still be where the last move left it, even when the slide has no way
        // to go.
        params.x = x
        params.y = y
        moved()
        if (x == restX && y == restY) return
        settle = ValueAnimator.ofFloat(0f, 1f).apply {
            duration = SETTLE_MS
            interpolator = DecelerateInterpolator(2f)
            addUpdateListener {
                val progress = it.animatedValue as Float
                params.x = x + ((restX - x) * progress).roundToInt()
                params.y = y + ((restY - y) * progress).roundToInt()
                moved()
            }
            start()
        }
    }

    /** Shows a short message beside the bubble, since toasts from a background app are hidden. */
    fun say(message: String) {
        removeHint()
        val label = TextView(context).apply {
            text = message
            textSize = 14f
            setTextColor(TEXT)
            setPadding(dp(14), dp(9), dp(14), dp(9))
            maxWidth = dp(260)
            background = GradientDrawable().apply {
                cornerRadius = dp(18).toFloat()
                setColor(PANEL)
                setStroke(dp(1), BORDER)
            }
        }
        label.measure(
            View.MeasureSpec.makeMeasureSpec(dp(260), View.MeasureSpec.AT_MOST),
            View.MeasureSpec.makeMeasureSpec(0, View.MeasureSpec.UNSPECIFIED),
        )
        val screen = screen()
        val gap = dp(10)
        val onRight = params.x + params.width / 2 > screen.centerX()
        val layout = overlayParams(
            WindowManager.LayoutParams.WRAP_CONTENT,
            WindowManager.LayoutParams.WRAP_CONTENT,
        ).apply {
            gravity = Gravity.TOP or Gravity.START
            x = if (onRight) params.x - label.measuredWidth - gap else params.x + params.width + gap
            x = x.coerceIn(gap, screen.right - label.measuredWidth - gap)
            y = params.y + (params.height - label.measuredHeight) / 2
            flags = flags or WindowManager.LayoutParams.FLAG_NOT_TOUCHABLE
        }
        windows.addView(label, layout)
        hint = label
        label.postDelayed(hideHint, HINT_MS)
    }

    fun removeHint() {
        hint?.let {
            it.removeCallbacks(hideHint)
            windows.removeView(it)
        }
        hint = null
    }

    @SuppressLint("ClickableViewAccessibility")
    private fun attachGestures() {
        val slop = ViewConfiguration.get(context).scaledTouchSlop
        val longPress = ViewConfiguration.getLongPressTimeout().toLong()
        var downX = 0f
        var downY = 0f
        var startX = 0
        var startY = 0
        var dragging = false
        var pressedLong = false
        val longPressCheck = Runnable {
            if (!shown) return@Runnable
            pressedLong = true
            view.performHapticFeedback(HapticFeedbackConstants.LONG_PRESS)
            actions.onLongPress()
        }
        this.longPressCheck = longPressCheck
        view.setOnTouchListener { _, event ->
            when (event.actionMasked) {
                MotionEvent.ACTION_DOWN -> {
                    settle?.cancel()
                    downX = event.rawX
                    downY = event.rawY
                    startX = params.x
                    startY = params.y
                    dragging = false
                    pressedLong = false
                    view.postDelayed(longPressCheck, longPress)
                }
                MotionEvent.ACTION_MOVE -> {
                    val dx = event.rawX - downX
                    val dy = event.rawY - downY
                    if (!dragging && !pressedLong && (abs(dx) > slop || abs(dy) > slop)) {
                        dragging = true
                        view.removeCallbacks(longPressCheck)
                        removeHint()
                        showTarget()
                    }
                    if (dragging && shown) {
                        params.x = startX + dx.toInt()
                        params.y = startY + dy.toInt()
                        moved()
                        highlightTarget(isOverTarget())
                    }
                }
                MotionEvent.ACTION_UP -> {
                    view.removeCallbacks(longPressCheck)
                    when {
                        dragging -> {
                            // The finger can lift past the last move that was delivered.
                            params.x = startX + (event.rawX - downX).toInt()
                            params.y = startY + (event.rawY - downY).toInt()
                            finishDrag()
                        }
                        !pressedLong -> {
                            view.performHapticFeedback(HapticFeedbackConstants.VIRTUAL_KEY)
                            actions.onTap()
                        }
                    }
                    // A touch that was not a drag may have stopped a slide on its way.
                    if (!dragging) settleFrom(params.x, params.y)
                }
                MotionEvent.ACTION_CANCEL -> {
                    view.removeCallbacks(longPressCheck)
                    // The system took the touch away, which is not a drop: the bubble goes back.
                    hideTarget()
                    settleFrom(params.x, params.y)
                }
            }
            true
        }
    }

    private fun finishDrag() {
        val overTarget = isOverTarget()
        hideTarget()
        if (overTarget) {
            placeAtRest()
            actions.onDropped()
        } else {
            val x = params.x
            val y = params.y
            // Saving places the bubble at its edge through the settings listener, so the slide
            // starts after it.
            prefs.savePlacement(nearestEdge(x, y))
            settleFrom(x, y)
        }
    }

    private fun targetCenter(): Pair<Float, Float> {
        val screen = screen()
        return screen.exactCenterX() to screen.bottom - TARGET_MARGIN_DP * density
    }

    private fun isOverTarget(): Boolean {
        val (tx, ty) = targetCenter()
        val cx = params.x + params.width / 2f
        val cy = params.y + params.height / 2f
        return hypot(cx - tx, cy - ty) < TARGET_DP * density
    }

    private fun showTarget() {
        val size = dp(TARGET_DP)
        val x = TextView(context).apply {
            text = "✕"
            textSize = 20f
            gravity = Gravity.CENTER
            setTextColor(TEXT)
        }
        val (tx, ty) = targetCenter()
        val layout = overlayParams(size, size).apply {
            gravity = Gravity.TOP or Gravity.START
            this.x = (tx - size / 2f).toInt()
            this.y = (ty - size / 2f).toInt()
            flags = flags or WindowManager.LayoutParams.FLAG_NOT_TOUCHABLE
        }
        windows.addView(x, layout)
        target = x
        highlightTarget(false)
    }

    private fun highlightTarget(over: Boolean) {
        target?.background = GradientDrawable().apply {
            shape = GradientDrawable.OVAL
            setColor(if (over) EMBER else PANEL)
            setStroke(dp(1), if (over) EMBER else BORDER)
        }
    }

    private fun hideTarget() {
        target?.let(windows::removeView)
        target = null
    }

    @SuppressLint("ClickableViewAccessibility")
    fun showSnoozeMenu() {
        hide()
        val panel = LinearLayout(context).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(dp(8), dp(16), dp(8), dp(8))
            background = GradientDrawable().apply {
                cornerRadius = dp(24).toFloat()
                setColor(PANEL)
                setStroke(dp(1), BORDER)
            }
        }
        panel.addView(
            TextView(context).apply {
                text = context.getString(R.string.snooze_title)
                setTextColor(TEXT)
                textSize = 17f
                typeface = Typeface.create(Typeface.DEFAULT, Typeface.BOLD)
                setPadding(dp(16), 0, dp(16), dp(8))
            },
        )
        val choices = listOf(
            R.string.snooze_15_minutes to Snooze.MINUTES_15,
            R.string.snooze_hour to Snooze.HOUR,
            R.string.snooze_tomorrow to Snooze.TOMORROW,
            R.string.snooze_always_here to Snooze.ALWAYS_HERE,
        )
        for ((label, choice) in choices) {
            panel.addView(menuRow(label, TEXT) { closeMenu(); actions.onSnooze(choice) })
        }
        panel.addView(menuRow(R.string.snooze_cancel, EMBER) { closeMenu(); show() })
        // This window cannot get the Back key, so a touch anywhere else keeps the bubble too.
        panel.setOnTouchListener { _, event ->
            if (event.actionMasked == MotionEvent.ACTION_OUTSIDE) {
                closeMenu()
                show()
            }
            false
        }
        val layout = overlayParams(dp(296), WindowManager.LayoutParams.WRAP_CONTENT).apply {
            gravity = Gravity.CENTER
            flags = flags or WindowManager.LayoutParams.FLAG_WATCH_OUTSIDE_TOUCH
        }
        windows.addView(panel, layout)
        menu = panel
    }

    private fun menuRow(label: Int, color: Int, onClick: () -> Unit) = TextView(context).apply {
        text = context.getString(label)
        textSize = 16f
        setTextColor(color)
        setPadding(dp(16), dp(14), dp(16), dp(14))
        val shape = GradientDrawable().apply {
            cornerRadius = dp(14).toFloat()
            setColor(Color.WHITE)
        }
        background = RippleDrawable(ColorStateList.valueOf(RIPPLE), null, shape)
        isClickable = true
        setOnClickListener { onClick() }
    }

    private fun closeMenu() {
        menu?.let(windows::removeView)
        menu = null
    }

    fun destroy() {
        removeHint()
        hideTarget()
        closeMenu()
        hide()
    }

    fun overlayParams(width: Int, height: Int) = WindowManager.LayoutParams(
        width,
        height,
        WindowManager.LayoutParams.TYPE_ACCESSIBILITY_OVERLAY,
        WindowManager.LayoutParams.FLAG_NOT_FOCUSABLE or
            WindowManager.LayoutParams.FLAG_LAYOUT_NO_LIMITS,
        PixelFormat.TRANSLUCENT,
    ).apply {
        // Positions count from the corner of the screen. Without the cutout mode, Android 14
        // counts them from beside a camera cutout when the phone lies on its side.
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            fitInsetsTypes = 0
            layoutInDisplayCutoutMode =
                WindowManager.LayoutParams.LAYOUT_IN_DISPLAY_CUTOUT_MODE_ALWAYS
        }
    }

    companion object {
        private const val TARGET_DP = 64
        private const val TARGET_MARGIN_DP = 96
        private const val EDGE_MARGIN_DP = 8
        private const val SETTLE_MS = 220L
        private const val HINT_MS = 3_000L
        private val TEXT = Color.parseColor("#F2F2F3")
        private val EMBER = Color.parseColor("#FF7A1A")
        private val PANEL = Color.parseColor("#F2141417")
        private val BORDER = Color.parseColor("#1FF2F2F3")
        private val RIPPLE = Color.parseColor("#33F2F2F3")
    }
}
