package dev.rustmote.ui

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class ExtendedDisplayModelTest {
    @Test
    fun presets_cover_20_9_mobile_native_balanced_and_tablet() {
        val presets = ExtendedDisplayPresets.fromMetrics(
            width = 2400,
            height = 1080,
            refreshMhz = 60_000,
            densityDpi = 420,
        )
        assertEquals(3, presets.size)
        val native = presets[0]
        assertEquals("Native Crisp", native.label)
        assertEquals(2400, native.width)
        assertEquals(1080, native.height)
        assertEquals(60_000, native.refreshMhz)
        assertEquals(2.0f, native.dpiScale, 0.001f)

        val balanced = presets[1]
        assertEquals("Balanced 1080p", balanced.label)
        assertEquals(1920, balanced.width)
        assertEquals(864, balanced.height)
        assertEquals(1.25f, balanced.dpiScale, 0.001f)
        // 20:9 survives downscaling exactly.
        assertEquals(balanced.width * 9, balanced.height * 20)

        val tablet = presets[2]
        assertEquals("Tablet HiDPI", tablet.label)
        assertEquals(0, tablet.width % 2)
        assertEquals(0, tablet.height % 2)
        assertEquals(1.5f, tablet.dpiScale, 0.001f)
    }

    @Test
    fun presets_support_tablet_hidpi_and_odd_panel_counts() {
        val tablet = ExtendedDisplayPresets.fromMetrics(2560, 1600, 120_000, 240)
        assertEquals(2560, tablet[0].width)
        assertEquals(1600, tablet[0].height)
        assertEquals(120_000, tablet[0].refreshMhz)
        assertEquals(1920, tablet[1].width)
        assertEquals(1200, tablet[1].height)
        assertEquals(2560, tablet[2].width)
        assertEquals(1600, tablet[2].height)

        val odd = ExtendedDisplayPresets.fromMetrics(1081, 2401, 90_000, 200)
        for (preset in odd) {
            assertEquals("${preset.label} width", 0, preset.width % 2)
            assertEquals("${preset.label} height", 0, preset.height % 2)
            assertTrue(preset.width in 640..3840)
            assertTrue(preset.height in 480..2160)
        }
        assertEquals(Pair(640, 480), ExtendedDisplayPresets.clamp(100, 100))
        assertEquals(Pair(3840, 2160), ExtendedDisplayPresets.clamp(5000, 4000))
    }

    @Test
    fun portrait_request_swaps_dimensions_and_orientation_code() {
        val machine = ExtendedDisplayMachine()
        machine.onMetrics(2400, 1080, 60_000, 420)
        machine.beginConnect()
        assertTrue(machine.onHostCaps(ExtendedDisplayPresets.CAP_VIRTUAL_DISPLAY))
        val landscape = machine.currentSpec()
        assertEquals(2400, landscape.width)
        assertEquals(1080, landscape.height)
        assertEquals(ExtendedDisplayPresets.ORIENTATION_LANDSCAPE, landscape.orientation)

        val scheduled = machine.onOrientation(
            1080,
            2400,
            ExtendedDisplayPresets.ORIENTATION_PORTRAIT,
            1_000,
        )
        assertTrue(scheduled)
        assertEquals(1_300L, machine.pendingDeadline())
        val portrait = machine.flushRequest(1_300)
        assertNotNull(portrait)
        assertEquals(1080, portrait!!.width)
        assertEquals(2400, portrait.height)
        assertEquals(ExtendedDisplayPresets.ORIENTATION_PORTRAIT, portrait.orientation)
    }

    @Test
    fun rapid_five_rotations_debounce_to_single_final_request() {
        val machine = ExtendedDisplayMachine(debounceMs = 300)
        machine.onMetrics(2400, 1080, 60_000, 420)
        machine.beginConnect()
        machine.onHostCaps(ExtendedDisplayPresets.CAP_VIRTUAL_DISPLAY)

        // Five rotations inside the 300 ms window: every step resets the deadline.
        assertTrue(machine.onOrientation(1080, 2400, 1, 1_000))
        assertTrue(machine.onOrientation(2400, 1080, 0, 1_050))
        assertTrue(machine.onOrientation(1080, 2400, 1, 1_100))
        assertTrue(machine.onOrientation(2400, 1080, 0, 1_150))
        assertTrue(machine.onOrientation(1080, 2400, 1, 1_200))
        assertEquals(1_500L, machine.pendingDeadline())
        assertNull(machine.flushRequest(1_499))
        val finalRequest = machine.flushRequest(1_500)
        assertNotNull(finalRequest)
        assertEquals(1080, finalRequest!!.width)
        assertEquals(2400, finalRequest.height)
        assertEquals(1, finalRequest.orientation)
        assertNull("a second flush must not duplicate the request", machine.flushRequest(1_600))

        // Rotation lock suppresses further requests.
        assertTrue(machine.toggleRotationLocked())
        assertFalse(machine.onOrientation(2400, 1080, 0, 2_000))
        assertNull(machine.pendingDeadline())
    }

    @Test
    fun host_without_virtual_display_capability_reports_guided_error() {
        val machine = ExtendedDisplayMachine()
        machine.onMetrics(2400, 1080, 60_000, 420)
        machine.beginConnect()
        assertEquals(ExtendedPhase.WAITING_HOST, machine.phase)
        assertFalse(machine.onHostCaps(0x03)) // view + input, no VIRTUAL_DISPLAY
        assertEquals(ExtendedPhase.ERROR, machine.phase)
        assertTrue(machine.error!!.contains("SudoVDA"))
        // Flush after caps failure emits nothing.
        machine.onOrientation(1080, 2400, 1, 1_000)
        assertNull(machine.flushRequest(2_000))

        // Reconnect to a capable host clears the error and allows requests again.
        machine.beginConnect()
        assertTrue(machine.onHostCaps(0x0F))
        assertEquals(ExtendedPhase.REQUESTING, machine.phase)
        assertNull(machine.error)
    }

    @Test
    fun ack_and_disconnect_transitions_are_deterministic() {
        val machine = ExtendedDisplayMachine()
        machine.onMetrics(2400, 1080, 60_000, 420)
        machine.beginConnect()
        machine.onHostCaps(0x0F)
        machine.onAck(3, 2400, 1080, 60_000, null)
        assertEquals(ExtendedPhase.STREAMING, machine.phase)
        assertEquals(3, machine.monitorId)
        assertEquals(2400, machine.actualWidth)
        assertEquals(1080, machine.actualHeight)
        assertEquals(60_000, machine.actualRefreshMhz)

        machine.onAck(0, 0, 0, 0, "PERM_EXTENDED_DISPLAY not granted")
        assertEquals(ExtendedPhase.ERROR, machine.phase)
        assertEquals(0, machine.monitorId)
        assertEquals("PERM_EXTENDED_DISPLAY not granted", machine.error)

        machine.onDisconnected()
        assertEquals(ExtendedPhase.IDLE, machine.phase)
        assertEquals(0, machine.monitorId)
        assertNull(machine.error)
    }

    @Test
    fun input_modes_cycle_direct_stylus_trackpad_display_only() {
        val machine = ExtendedDisplayMachine()
        assertEquals(ExtendedInputMode.DIRECT, machine.inputMode)
        assertEquals(ExtendedInputMode.STYLUS, machine.cycleInputMode())
        assertEquals(ExtendedInputMode.TRACKPAD, machine.cycleInputMode())
        assertEquals(ExtendedInputMode.DISPLAY_ONLY, machine.cycleInputMode())
        assertEquals(ExtendedInputMode.DIRECT, machine.cycleInputMode())
        assertEquals(4, ExtendedInputMode.entries.size)
    }

    @Test
    fun preset_selection_cycles_and_emits_spec() {
        val machine = ExtendedDisplayMachine()
        machine.onMetrics(2400, 1080, 60_000, 420)
        machine.beginConnect()
        machine.onHostCaps(0x0F)
        val next = machine.cyclePreset()
        assertNotNull(next)
        assertEquals(1, machine.presetIndex)
        assertEquals(1920, next!!.width)
        assertEquals(864, next.height)
        val third = machine.cyclePreset()
        assertEquals(2, machine.presetIndex)
        assertEquals(2400, third!!.width)
        val wrapped = machine.cyclePreset()
        assertEquals(0, machine.presetIndex)
        assertEquals(2400, wrapped!!.width)
    }

    @Test
    fun initial_portrait_launch_requests_1080x2400_without_stretching() {
        val machine = ExtendedDisplayMachine()
        machine.onMetrics(1080, 2400, 60_000, 420)
        machine.initializeOrientation(1080, 2400)
        machine.beginConnect()
        assertTrue(machine.onHostCaps(ExtendedDisplayPresets.CAP_VIRTUAL_DISPLAY))
        val portrait = machine.currentSpec()
        assertEquals(1080, portrait.width)
        assertEquals(2400, portrait.height)
        assertEquals(ExtendedDisplayPresets.ORIENTATION_PORTRAIT, portrait.orientation)
        // Rotating to landscape afterward is not ignored and debounces normally.
        assertTrue(machine.onOrientation(2400, 1080, ExtendedDisplayPresets.ORIENTATION_LANDSCAPE, 1_000))
        val flushed = machine.flushRequest(1_300)
        assertNotNull(flushed)
        assertEquals(2400, flushed!!.width)
        assertEquals(1080, flushed.height)
        assertEquals(ExtendedDisplayPresets.ORIENTATION_LANDSCAPE, flushed.orientation)
    }

    @Test
    fun aspect_fit_letterboxes_mismatched_mobile_and_tablet_panels() {
        // Exact 20:9 portrait fills the phone with no scaling.
        assertEquals(Pair(1080, 2400), ExtendedDisplayPresets.fitAspect(1080, 2400, 1080, 2400))
        // Tablet 16:10 panel showing 20:9 landscape gets letterboxed vertically.
        assertEquals(Pair(2560, 1152), ExtendedDisplayPresets.fitAspect(2560, 1600, 2400, 1080))
        // 16:9 landscape video on a 20:9 phone is pillarboxed horizontally.
        assertEquals(Pair(1920, 1080), ExtendedDisplayPresets.fitAspect(2400, 1080, 1920, 1080))
        // Invalid/zero inputs never divide by zero.
        assertEquals(Pair(1080, 2400), ExtendedDisplayPresets.fitAspect(1080, 2400, 0, 0))
    }

    @Test
    fun layout_params_guard_prevents_repeated_request_layout_loop() {
        val center = 0x11 // android.view.Gravity.CENTER
        // Initial MATCH_PARENT geometry triggers one layout update.
        assertTrue(
            ExtendedDisplayPresets.layoutNeedsUpdate(
                currentW = -1,
                currentH = -1,
                currentGravity = -1,
                targetW = 1920,
                targetH = 1080,
                targetGravity = center,
            ),
        )
        // Once applied, identical dimensions/gravity must NOT request layout.
        assertFalse(
            ExtendedDisplayPresets.layoutNeedsUpdate(1920, 1080, center, 1920, 1080, center),
        )
        // Panel rotation changes fitted dimensions and updates once.
        assertTrue(
            ExtendedDisplayPresets.layoutNeedsUpdate(1920, 1080, center, 1080, 1920, center),
        )
    }

    @Test
    fun floating_pill_auto_hides_after_three_seconds_and_touch_resets() {
        val pill = PillAutoHide(3000)
        assertFalse(pill.visible)
        pill.show(1_000)
        assertTrue(pill.visible)
        assertTrue(pill.tick(3_999))
        assertFalse(pill.tick(4_000))
        pill.show(5_000)
        pill.touch(6_500)
        assertTrue(pill.tick(9_499))
        assertFalse(pill.tick(9_500))
    }
}
