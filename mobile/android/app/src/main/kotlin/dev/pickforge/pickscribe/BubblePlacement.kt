package dev.pickforge.pickscribe

import kotlin.math.roundToInt

/**
 * Where the bubble rests: against the left or right edge, at a [fraction] of the way down the
 * room it has. A side and a fraction stay right when the screen rotates or a foldable opens,
 * where saved pixels would not.
 */
data class BubblePlacement(val right: Boolean, val fraction: Float) {
    /** The pixels the bubble may rest on: the screen without its bars, cutout, and edge margin. */
    data class Area(val left: Int, val top: Int, val right: Int, val bottom: Int)

    /** The left of a bubble of [size] pixels resting in [area]. */
    fun x(size: Int, area: Area): Int = if (right) maxOf(area.left, area.right - size) else area.left

    /** The top of a bubble of [size] pixels resting in [area]. */
    fun y(size: Int, area: Area): Int = area.top + (fraction * room(size, area)).roundToInt()

    companion object {
        val DEFAULT = BubblePlacement(right = true, fraction = 0.42f)

        /** The edge nearest to a bubble dropped with its top left corner at ([x], [y]). */
        fun nearest(x: Int, y: Int, size: Int, area: Area): BubblePlacement {
            val room = room(size, area)
            val fraction = if (room == 0) 0f else ((y - area.top).toFloat() / room).coerceIn(0f, 1f)
            return BubblePlacement(right = 2 * x + size >= area.left + area.right, fraction = fraction)
        }

        // The distance the top of the bubble can travel inside the area.
        private fun room(size: Int, area: Area) = maxOf(0, area.bottom - area.top - size)
    }
}
