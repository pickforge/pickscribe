package dev.pickforge.pickscribe

import android.content.Context
import android.graphics.Color
import android.graphics.PixelFormat
import android.graphics.Rect
import android.graphics.drawable.GradientDrawable
import android.text.StaticLayout
import android.view.Gravity
import android.view.View
import android.view.WindowManager
import android.widget.TextView

/**
 * Shows the text so far beside the bubble while a streaming model transcribes. It looks like
 * the bubble's hints, shows the end of the text, and never takes touches or focus.
 */
class Caption(private val context: Context) {
    private val windows = context.getSystemService(WindowManager::class.java)
    private val density = context.resources.displayMetrics.density
    private val params = WindowManager.LayoutParams(
        WindowManager.LayoutParams.WRAP_CONTENT,
        WindowManager.LayoutParams.WRAP_CONTENT,
        WindowManager.LayoutParams.TYPE_ACCESSIBILITY_OVERLAY,
        WindowManager.LayoutParams.FLAG_NOT_FOCUSABLE or
            WindowManager.LayoutParams.FLAG_NOT_TOUCHABLE or
            WindowManager.LayoutParams.FLAG_LAYOUT_NO_LIMITS,
        PixelFormat.TRANSLUCENT,
    ).apply { gravity = Gravity.TOP or Gravity.START }
    private var label: TextView? = null

    private fun dp(value: Int) = (value * density).toInt()

    /** Shows [text] beside [bubble], or removes the caption when the text is empty. */
    fun show(text: String, bubble: Rect) {
        if (text.isBlank()) {
            remove()
            return
        }
        val view = label ?: create()
        val screen = context.resources.displayMetrics
        val gap = dp(10)
        val left = bubble.left - 2 * gap
        val right = screen.widthPixels - bubble.right - 2 * gap
        val onLeft = left > right
        val width = minOf(dp(MAX_WIDTH_DP), maxOf(left, right)).coerceAtLeast(dp(MIN_WIDTH_DP))
        view.maxWidth = width
        view.text = tail(view, text, width - view.paddingLeft - view.paddingRight)
        view.measure(
            View.MeasureSpec.makeMeasureSpec(width, View.MeasureSpec.AT_MOST),
            View.MeasureSpec.makeMeasureSpec(0, View.MeasureSpec.UNSPECIFIED),
        )
        val x = if (onLeft) bubble.left - gap - view.measuredWidth else bubble.right + gap
        params.x = x.coerceIn(0, maxOf(0, screen.widthPixels - view.measuredWidth))
        params.y = (bubble.centerY() - view.measuredHeight / 2)
            .coerceIn(0, maxOf(0, screen.heightPixels - view.measuredHeight))
        if (label == null) {
            windows.addView(view, params)
            label = view
        } else {
            windows.updateViewLayout(view, params)
        }
    }

    fun remove() {
        label?.let(windows::removeView)
        label = null
    }

    // The same look as the hints in Bubble.say.
    private fun create() = TextView(context).apply {
        textSize = 14f
        setTextColor(TEXT)
        setPadding(dp(14), dp(9), dp(14), dp(9))
        maxLines = MAX_LINES
        background = GradientDrawable().apply {
            cornerRadius = dp(18).toFloat()
            setColor(PANEL)
            setStroke(dp(1), BORDER)
        }
    }

    // A TextView ellipsizes the start of a single line only, so the start of a longer text is
    // cut here until the end fits in MAX_LINES lines.
    private fun tail(view: TextView, text: String, width: Int): String {
        var shown = text
        while (true) {
            val layout = StaticLayout.Builder.obtain(shown, 0, shown.length, view.paint, width).build()
            if (layout.lineCount <= MAX_LINES) return shown
            // At least two characters, so the text gets shorter even after adding the ellipsis.
            val cut = layout.getLineStart(layout.lineCount - MAX_LINES).coerceAtLeast(2)
            shown = "…" + shown.substring(cut).trimStart()
        }
    }

    companion object {
        private const val MAX_LINES = 3
        private const val MAX_WIDTH_DP = 280
        private const val MIN_WIDTH_DP = 120
        private val TEXT = Color.parseColor("#F2F2F3")
        private val PANEL = Color.parseColor("#F2141417")
        private val BORDER = Color.parseColor("#1FF2F2F3")
    }
}
