package dev.rustmote.ui

import dev.rustmote.bridge.MonitorInfo
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test

class StreamQualityTest {
    private fun monitor(width: Int, height: Int) = MonitorInfo(
        monitorId = 1,
        name = "Test monitor",
        x = 0,
        y = 0,
        width = width,
        height = height,
        dpiScale = 1f,
        refreshMhz = 60_000,
        isPrimary = true,
        isVirtual = false,
    )

    @Test
    fun full_fits_monitor_into_phone_display_without_upscaling() {
        val sel = StreamQuality.selection(
            StreamQuality.FULL,
            monitor(3840, 2160),
            Pair(2400, 1080),
        )
        // Fit 16:9 inside 2400x1080 -> 1920x1080.
        assertEquals(1920, sel.maxWidth)
        assertEquals(1080, sel.maxHeight)
        assertEquals(60, sel.targetFps)
        assertEquals(8000, sel.targetBitrateKbps)

        val native = StreamQuality.selection(
            StreamQuality.FULL,
            monitor(1280, 720),
            Pair(3040, 1440),
        )
        assertEquals(1280, native.maxWidth)
        assertEquals(720, native.maxHeight)
    }

    @Test
    fun balanced_and_saver_apply_long_edge_caps() {
        val balanced = StreamQuality.selection(
            StreamQuality.BALANCED,
            monitor(3840, 2160),
            Pair(3840, 2160),
        )
        assertEquals(1920, balanced.maxWidth)
        assertEquals(1080, balanced.maxHeight)
        assertEquals(30, balanced.targetFps)
        assertEquals(4000, balanced.targetBitrateKbps)

        val saver = StreamQuality.selection(
            StreamQuality.SAVER,
            monitor(3840, 2160),
            Pair(3840, 2160),
        )
        assertEquals(1280, saver.maxWidth)
        assertEquals(720, saver.maxHeight)
        assertEquals(15, saver.targetFps)
        assertEquals(1500, saver.targetBitrateKbps)

        val small = StreamQuality.selection(
            StreamQuality.SAVER,
            monitor(1024, 768),
            Pair(3040, 1440),
        )
        assertEquals(1024, small.maxWidth)
        assertEquals(768, small.maxHeight)
    }

    @Test
    fun portrait_monitor_and_unknown_topology_fallbacks_are_even() {
        val portrait = StreamQuality.selection(
            StreamQuality.BALANCED,
            monitor(1080, 1920),
            Pair(2400, 1080),
        )
        assertEquals(606, portrait.maxWidth)
        assertEquals(1080, portrait.maxHeight)

        val unknown = StreamQuality.selection(
            StreamQuality.SAVER,
            null,
            Pair(3040, 1440),
        )
        assertEquals(1280, unknown.maxWidth)
        assertEquals(606, unknown.maxHeight)

        val tiny = StreamQuality.selection(StreamQuality.FULL, null, Pair(0, 0))
        assertEquals(2, tiny.maxWidth)
        assertEquals(2, tiny.maxHeight)
        assertTrue(tiny.maxWidth % 2 == 0 && tiny.maxHeight % 2 == 0)
    }

    @Test
    fun next_cycles_through_all_presets() {
        assertEquals(StreamQuality.BALANCED, StreamQuality.FULL.next())
        assertEquals(StreamQuality.SAVER, StreamQuality.BALANCED.next())
        assertEquals(StreamQuality.FULL, StreamQuality.SAVER.next())
    }
}
