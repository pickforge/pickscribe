package dev.pickforge.pickscribe

/**
 * Where the bubble rests: against the left or right edge, at a height that is a fraction of the
 * room it has. A side and a fraction stay right when the screen rotates or a foldable opens,
 * where saved pixels would not.
 */
data class BubblePlacement(val right: Boolean, val height: Float) {
    /** The left of a bubble of [size] pixels on a screen [width] pixels wide. */
    fun x(size: Int, width: Int, margin: Int): Int =
        if (right) maxOf(margin, width - size - margin) else margin

    /** The top of a bubble of [size] pixels on a screen [screenHeight] pixels high. */
    fun y(size: Int, screenHeight: Int, margin: Int): Int =
        margin + (height * room(size, screenHeight, margin)).toInt()

    companion object {
        val DEFAULT = BubblePlacement(right = true, height = 0.42f)

        /** The edge nearest to a bubble dropped with its top left corner at ([x], [y]). */
        fun nearest(x: Int, y: Int, size: Int, width: Int, screenHeight: Int, margin: Int): BubblePlacement {
            val room = room(size, screenHeight, margin)
            val height = if (room == 0) 0f else ((y - margin).toFloat() / room).coerceIn(0f, 1f)
            return BubblePlacement(right = x + size / 2 >= width / 2, height = height)
        }

        // The distance the top of the bubble can travel between the top and bottom margins.
        private fun room(size: Int, screenHeight: Int, margin: Int) =
            maxOf(0, screenHeight - size - 2 * margin)
    }
}
