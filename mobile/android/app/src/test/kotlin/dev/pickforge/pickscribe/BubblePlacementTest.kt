package dev.pickforge.pickscribe

import dev.pickforge.pickscribe.BubblePlacement.Area
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class BubblePlacementTest {
    private val size = 100

    // A 1000 x 2000 screen with a 10 pixel margin.
    private val phone = Area(left = 10, top = 10, right = 990, bottom = 1990)

    private fun dropped(x: Int, y: Int, area: Area = phone) = BubblePlacement.nearest(x, y, size, area)

    @Test
    fun aDropGoesToTheSideItsCenterIsOn() {
        assertFalse(dropped(x = 449, y = 500).right)
        assertTrue(dropped(x = 450, y = 500).right)
        assertFalse(dropped(x = -80, y = 500).right)
        assertTrue(dropped(x = 2000, y = 500).right)
    }

    @Test
    fun theBubbleRestsAgainstItsEdgeOfTheArea() {
        assertEquals(10, BubblePlacement(right = false, fraction = 0f).x(size, phone))
        assertEquals(890, BubblePlacement(right = true, fraction = 0f).x(size, phone))
    }

    @Test
    fun theHeightStaysInsideTheArea() {
        assertEquals(10, dropped(x = 0, y = -300).y(size, phone))
        assertEquals(1890, dropped(x = 0, y = 5000).y(size, phone))
        assertEquals(950, dropped(x = 0, y = 950).y(size, phone))
        assertEquals(951, dropped(x = 0, y = 951).y(size, phone))
    }

    @Test
    fun theSideAndRelativeHeightSurviveAnotherScreen() {
        val placement = dropped(x = 900, y = 950)
        // Unfolded: wider and a little shorter.
        val unfolded = Area(left = 10, top = 10, right = 1990, bottom = 1810)
        assertEquals(1890, placement.x(size, unfolded))
        assertEquals(860, placement.y(size, unfolded))
    }

    @Test
    fun barsAndACutoutMoveTheRestingSpots() {
        // Landscape with a status bar on top, a cutout on the left, and buttons on the right.
        val landscape = Area(left = 90, top = 60, right = 1850, bottom = 990)
        assertEquals(90, BubblePlacement(right = false, fraction = 0f).x(size, landscape))
        assertEquals(1750, BubblePlacement(right = true, fraction = 0f).x(size, landscape))
        assertEquals(60, dropped(x = 0, y = 0, area = landscape).y(size, landscape))
        assertEquals(890, dropped(x = 0, y = 5000, area = landscape).y(size, landscape))
        assertFalse(dropped(x = 919, y = 0, area = landscape).right)
        assertTrue(dropped(x = 920, y = 0, area = landscape).right)
    }

    @Test
    fun anAreaSmallerThanTheBubbleKeepsItAtTheTopLeft() {
        val tiny = Area(left = 10, top = 10, right = 70, bottom = 80)
        val placement = dropped(x = 0, y = 40, area = tiny)
        assertEquals(0f, placement.fraction)
        assertEquals(10, placement.y(size, tiny))
        assertEquals(10, BubblePlacement(right = true, fraction = 1f).x(size, tiny))
    }
}
