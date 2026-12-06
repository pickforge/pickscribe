package dev.pickforge.pickscribe

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class BubblePlacementTest {
    private val size = 100
    private val margin = 10

    private fun dropped(x: Int, y: Int, width: Int = 1000, height: Int = 2000) =
        BubblePlacement.nearest(x, y, size, width, height, margin)

    @Test
    fun aDropGoesToTheSideItsCenterIsOn() {
        assertFalse(dropped(x = 449, y = 500).right)
        assertTrue(dropped(x = 450, y = 500).right)
        assertFalse(dropped(x = -80, y = 500).right)
        assertTrue(dropped(x = 2000, y = 500).right)
    }

    @Test
    fun theBubbleRestsOneMarginFromItsEdge() {
        assertEquals(10, BubblePlacement(right = false, height = 0f).x(size, 1000, margin))
        assertEquals(890, BubblePlacement(right = true, height = 0f).x(size, 1000, margin))
    }

    @Test
    fun theHeightStaysBetweenTheMargins() {
        assertEquals(10, dropped(x = 0, y = -300).y(size, 2000, margin))
        assertEquals(1890, dropped(x = 0, y = 5000).y(size, 2000, margin))
        assertEquals(950, dropped(x = 0, y = 950).y(size, 2000, margin))
    }

    @Test
    fun theSideAndRelativeHeightSurviveAnotherScreen() {
        val placement = dropped(x = 900, y = 950)
        // Unfolded: wider and a little shorter.
        assertEquals(1890, placement.x(size, 2000, margin))
        assertEquals(860, placement.y(size, 1820, margin))
    }

    @Test
    fun aScreenShorterThanTheBubbleKeepsItAtTheTop() {
        val placement = BubblePlacement.nearest(0, 40, size, 1000, 90, margin)
        assertEquals(0f, placement.height)
        assertEquals(10, placement.y(size, 90, margin))
        assertEquals(10, BubblePlacement(right = true, height = 1f).x(size, 80, margin))
    }
}
