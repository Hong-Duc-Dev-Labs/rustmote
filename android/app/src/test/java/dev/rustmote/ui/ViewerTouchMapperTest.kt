package dev.rustmote.ui

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class ViewerTouchMapperTest {
    @Test
    fun normalizeCoversFullViewportAndClampsOutliers() {
        assertEquals(0f to 0f, ViewerTouchMapper.normalize(0f, 0f, 1080, 2400))
        assertEquals(1f to 1f, ViewerTouchMapper.normalize(1079f, 2399f, 1080, 2400))
        assertEquals(0.5f to 0.5f, ViewerTouchMapper.normalize(539.5f, 1199.5f, 1080, 2400))
        val clamped = ViewerTouchMapper.normalize(9999f, -50f, 1080, 2400)
        assertEquals(1f, clamped.first)
        assertEquals(0f, clamped.second)
        val nan = ViewerTouchMapper.normalize(Float.NaN, Float.NaN, 1080, 2400)
        assertEquals(0f to 0f, nan)
    }

    @Test
    fun trackpadCursorAccumulatesRelativeMovementAndClamps() {
        val cursor = ViewerTouchMapper.TrackpadCursor()
        val moved = cursor.moveBy(270f, 600f, 1080, 2400, sensitivity = 2f)
        assertEquals(0.5f + 0.5f, moved.first, 0.0001f)
        assertEquals(0.5f + 0.5f, moved.second, 0.0001f)
        val clamped = cursor.moveBy(99999f, -99999f, 1080, 2400)
        assertEquals(1f, clamped.first)
        assertEquals(0f, clamped.second)
        cursor.set(-1f, 2f)
        assertEquals(0f, cursor.u)
        assertEquals(1f, cursor.v)
    }

    @Test
    fun twoFingerDragMapsToWheelNotchesWithNaturalDirection() {
        val scroll = ViewerTouchMapper.scrollFromDrag(0f, 180f)
        assertNotNull(scroll)
        assertEquals(0f, scroll!!.dx)
        assertEquals(-2f, scroll.dy, 0.0001f)
        val horizontal = ViewerTouchMapper.scrollFromDrag(-90f, 0f)!!
        assertEquals(1f, horizontal.dx, 0.0001f)
        assertNull(ViewerTouchMapper.scrollFromDrag(0.1f, 0.1f))
        assertNull(ViewerTouchMapper.scrollFromDrag(Float.NaN, 10f))
    }

    @Test
    fun tapVersusDragClassification() {
        assertTrue(ViewerTouchMapper.isTap(150, 4f, 3f))
        assertFalse(ViewerTouchMapper.isTap(400, 4f, 3f))
        assertFalse(ViewerTouchMapper.isTap(120, 40f, 0f))
        assertTrue(ViewerTouchMapper.isTwoFingerTap(180, 10f, 10f))
        assertFalse(ViewerTouchMapper.isTwoFingerTap(180, 60f, 60f))
        assertTrue(ViewerTouchMapper.movedBeyondSlop(20f, 20f))
        assertFalse(ViewerTouchMapper.movedBeyondSlop(2f, 2f))
    }
}
