package dev.rustmote.ui

import dev.rustmote.bridge.MonitorInfo
import org.junit.Assert.assertEquals
import org.junit.Test

class MonitorChoiceTest {
    private fun monitor(id: Int) = MonitorInfo(
        monitorId = id,
        name = "Monitor $id",
        x = 0,
        y = 0,
        width = 1920,
        height = 1080,
        dpiScale = 1f,
        refreshMhz = 60_000,
        isPrimary = id == 1,
        isVirtual = false,
    )

    @Test
    fun initialTopologyFollowsHostActiveMonitor() {
        val monitors = listOf(monitor(1), monitor(2))
        // Default previous=1 must not stick when the host active monitor is 2.
        assertEquals(2, MonitorChoice.resolve(1, 2, hasSelection = false, monitors))
        assertEquals(0, MonitorChoice.resolve(1, 0, hasSelection = false, listOf(monitor(0))))
    }

    @Test
    fun reconnectPreservesExistingSelectionOverHostActiveMonitor() {
        val monitors = listOf(monitor(0), monitor(2))
        assertEquals(2, MonitorChoice.resolve(2, 0, hasSelection = true, monitors))
        assertEquals(0, MonitorChoice.resolve(0, 2, hasSelection = true, monitors))
    }

    @Test
    fun removedSelectionFallsBackToActiveThenFirstThenPrevious() {
        val monitors = listOf(monitor(0), monitor(2))
        assertEquals(0, MonitorChoice.resolve(5, 0, hasSelection = true, monitors))
        assertEquals(0, MonitorChoice.resolve(5, 9, hasSelection = true, monitors))
        assertEquals(5, MonitorChoice.resolve(5, 0, hasSelection = true, emptyList()))
    }
}
