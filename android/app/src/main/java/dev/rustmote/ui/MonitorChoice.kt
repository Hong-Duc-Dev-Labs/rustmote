package dev.rustmote.ui

import dev.rustmote.bridge.MonitorInfo

/** Pure monitor-selection resolution for topology updates and reconnects. */
object MonitorChoice {
    /**
     * Keep [previous] after a reconnect/topology refresh while it still exists;
     * otherwise follow the host's [active] monitor, then the first monitor.
     * When [monitors] is empty, retain [previous].
     */
    fun resolve(
        previous: Int,
        active: Int,
        hasSelection: Boolean,
        monitors: List<MonitorInfo>,
    ): Int {
        if (hasSelection && monitors.any { it.monitorId == previous }) return previous
        monitors.firstOrNull { it.monitorId == active }?.let { return it.monitorId }
        monitors.firstOrNull()?.let { return it.monitorId }
        return previous
    }
}
