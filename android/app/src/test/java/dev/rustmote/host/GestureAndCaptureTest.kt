package dev.rustmote.host

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class CaptureGeometryTest {
    @Test
    fun evenAndClampProduceEncoderSafeDimensions() {
        assertEquals(2, CaptureGeometry.even(0))
        assertEquals(2, CaptureGeometry.even(1))
        assertEquals(1080, CaptureGeometry.even(1081))
        assertEquals(2400, CaptureGeometry.even(2400))
        assertEquals(240, CaptureGeometry.clampDimension(100))
        assertEquals(3840, CaptureGeometry.clampDimension(9000))
        assertEquals(1080, CaptureGeometry.clampDimension(1081))
    }

    @Test
    fun rotationSwapsPortraitAndLandscape() {
        assertEquals(1080 to 2400, CaptureGeometry.targetSize(1080, 2400, 0, 0, 0))
        assertEquals(2400 to 1080, CaptureGeometry.targetSize(1080, 2400, 90, 0, 0))
        assertEquals(1080 to 2400, CaptureGeometry.targetSize(1080, 2400, 180, 0, 0))
        assertEquals(2400 to 1080, CaptureGeometry.targetSize(1080, 2400, 270, 0, 0))
    }

    @Test
    fun maxDimensionsFitPreservingAspectAndEvenness() {
        val (w, h) = CaptureGeometry.targetSize(1080, 2400, 0, 720, 1280)
        assertEquals(576, w)
        assertEquals(1280, h)
        val landscape = CaptureGeometry.fitMax(2400, 1080, 1280, 720)
        assertEquals(1280, landscape.first)
        assertEquals(576, landscape.second)
    }

    @Test
    fun rotatedFitSwapsStaleViewerCapsInsteadOfShrinking() {
        // Full-quality caps captured while the phone was portrait.
        assertEquals(3040 to 1440, CaptureGeometry.fitMax(3040, 1440, 1440, 3040))
        // Saver caps (portrait 606x1280) rotate to landscape 1280x606.
        val (w, h) = CaptureGeometry.fitMax(3040, 1440, 606, 1280)
        assertEquals(1280, w)
        assertEquals(606, h)
        // Once the viewer recomputes landscape caps, fit stays identical.
        assertEquals(1920 to 908, CaptureGeometry.fitMax(3040, 1440, 1920, 910))
    }

    @Test
    fun oddContentDimensionsAreRoundedEven() {
        val (w, h) = CaptureGeometry.fitMax(2401, 1081, 0, 0)
        assertEquals(2400, w)
        assertEquals(1080, h)
    }

    @Test
    fun bitrateDpiRotationAndRefreshAreBounded() {
        assertEquals(500, CaptureGeometry.clampBitrate(10))
        assertEquals(50_000, CaptureGeometry.clampBitrate(999_999))
        assertEquals(8000, CaptureGeometry.clampBitrate(8000))
        assertEquals(1.5f, CaptureGeometry.dpiScale(240) * 1f, 0.001f)
        assertEquals(2.5f, CaptureGeometry.dpiScale(400))
        assertEquals(0.5f, CaptureGeometry.dpiScale(10))
        assertEquals(8f, CaptureGeometry.dpiScale(4000))
        assertEquals(0, CaptureGeometry.rotationDegrees(0))
        assertEquals(90, CaptureGeometry.rotationDegrees(1))
        assertEquals(180, CaptureGeometry.rotationDegrees(2))
        assertEquals(270, CaptureGeometry.rotationDegrees(3))
        assertEquals(60_000, CaptureGeometry.refreshMhz(60f))
        assertEquals(120_000, CaptureGeometry.refreshMhz(120f))
        assertEquals(60_000, CaptureGeometry.refreshMhz(-1f))
    }
}

class GesturePlannerTest {
    @Test
    fun normalizedCoordinatesMapAcrossFullDisplayAndClamp() {
        val origin = GesturePlanner.toPixels(0f, 0f, 1080, 2400)
        assertEquals(0f, origin.x)
        assertEquals(0f, origin.y)
        val end = GesturePlanner.toPixels(1f, 1f, 1080, 2400)
        assertEquals(1079f, end.x)
        assertEquals(2399f, end.y)
        val clamped = GesturePlanner.toPixels(5f, -3f, 1080, 2400)
        assertEquals(1079f, clamped.x)
        assertEquals(0f, clamped.y)
        val nan = GesturePlanner.toPixels(Float.NaN, Float.POSITIVE_INFINITY, 1080, 2400)
        assertEquals(0f, nan.x)
        assertEquals(0f, nan.y)
    }

    @Test
    fun altShortcutsMapToAndroidGlobalActions() {
        assertEquals(
            GesturePlanner.GlobalAction.BACK,
            GesturePlanner.globalActionFor(dev.rustmote.bridge.HidUsage.LEFT, alt = true),
        )
        assertEquals(
            GesturePlanner.GlobalAction.HOME,
            GesturePlanner.globalActionFor(dev.rustmote.bridge.HidUsage.H, alt = true),
        )
        assertEquals(
            GesturePlanner.GlobalAction.RECENTS,
            GesturePlanner.globalActionFor(dev.rustmote.bridge.HidUsage.R, alt = true),
        )
        assertEquals(
            GesturePlanner.GlobalAction.NOTIFICATIONS,
            GesturePlanner.globalActionFor(dev.rustmote.bridge.HidUsage.N, alt = true),
        )
        assertEquals(
            GesturePlanner.GlobalAction.QUICK_SETTINGS,
            GesturePlanner.globalActionFor(dev.rustmote.bridge.HidUsage.Q, alt = true),
        )
        assertNull(GesturePlanner.globalActionFor(dev.rustmote.bridge.HidUsage.LEFT, alt = false))
        assertNull(GesturePlanner.globalActionFor(dev.rustmote.bridge.HidUsage.LEFT, alt = true, ctrl = true))
        assertNull(GesturePlanner.globalActionFor(dev.rustmote.bridge.HidUsage.A, alt = true))
    }

    @Test
    fun scrollPathSwipesOppositeTheWheelDirectionAndClamps() {
        val down = GesturePlanner.scrollPath(1080, 2400, 0f, 1f)
        // Wheel down (dy > 0) -> finger travels upward.
        assertNotNull(down)
        assertTrue(down!![1].y < down[0].y)
        val horizontal = GesturePlanner.scrollPath(1080, 2400, 1f, 0f)
        assertNotNull(horizontal)
        assertTrue(horizontal!![1].x < horizontal[0].x)
        val huge = GesturePlanner.scrollPath(1080, 2400, 1000f, 1000f)
        assertNotNull(huge)
        assertTrue(huge!!.all { it.x in 0f..1079f && it.y in 0f..2399f })
        // Non-finite deltas are rejected instead of dispatching a center tap.
        assertNull(GesturePlanner.scrollPath(1080, 2400, Float.NaN, Float.NaN))
    }
}

class ImeTextOpsTest {
    @Test
    fun deletesWholeVietnameseCodePoints() {
        val text = "Tiếng Việt có dấu ă â đ ê ô ơ ư"
        assertEquals(9, ImeTextOps.utf16UnitsToDelete(text, 9))
        assertEquals(text.length, ImeTextOps.utf16UnitsToDelete(text, 100))
        assertEquals(0, ImeTextOps.utf16UnitsToDelete(text, 0))
        assertEquals(0, ImeTextOps.utf16UnitsToDelete(text, -5))
        assertEquals(0, ImeTextOps.utf16UnitsToDelete("", 3))
    }

    @Test
    fun astralCharactersCountAsTwoUtf16Units() {
        val text = "a🚀"
        assertEquals(3, ImeTextOps.utf16UnitsToDelete(text, 2))
        assertEquals(2, ImeTextOps.utf16UnitsToDelete(text, 1))
    }
}
