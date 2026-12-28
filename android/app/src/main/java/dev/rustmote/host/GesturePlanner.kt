package dev.rustmote.host

/** Pure gesture/navigation planning helpers for the AccessibilityService host. */
object GesturePlanner {
    const val SCROLL_DURATION_MS = 150L

    data class Pixel(val x: Float, val y: Float)

    enum class GlobalAction {
        BACK,
        HOME,
        RECENTS,
        NOTIFICATIONS,
        QUICK_SETTINGS,
    }

    /** Map normalized `[0,1]` host coordinates to clamped screen pixels. */
    fun toPixels(u: Float, v: Float, width: Int, height: Int): Pixel {
        val maxX = (maxOf(width, 1) - 1).toFloat()
        val maxY = (maxOf(height, 1) - 1).toFloat()
        val cu = if (u.isFinite()) u.coerceIn(0f, 1f) else 0f
        val cv = if (v.isFinite()) v.coerceIn(0f, 1f) else 0f
        return Pixel(cu * maxX, cv * maxY)
    }

    /**
     * PC navigation shortcuts (HID usages, Phase 4 Raw Scancode): Alt+Left ->
     * Back, Alt+H -> Home, Alt+R -> Recents, Alt+N -> Notifications, Alt+Q ->
     * Quick Settings. Plain hardware Back/Menu usages also map.
     */
    fun globalActionFor(
        scancode: Int,
        alt: Boolean,
        ctrl: Boolean = false,
        meta: Boolean = false,
    ): GlobalAction? {
        if (ctrl || meta) return null
        if (!alt) return null
        return when (scancode) {
            dev.rustmote.bridge.HidUsage.LEFT -> GlobalAction.BACK
            dev.rustmote.bridge.HidUsage.H -> GlobalAction.HOME
            dev.rustmote.bridge.HidUsage.R -> GlobalAction.RECENTS
            dev.rustmote.bridge.HidUsage.N -> GlobalAction.NOTIFICATIONS
            dev.rustmote.bridge.HidUsage.Q -> GlobalAction.QUICK_SETTINGS
            else -> null
        }
    }

    /**
     * Two-point swipe path simulating a wheel scroll: positive `dy` scrolls
     * content down (finger travels upward). `dx`/`dy` are in HID wheel notches.
     *
     * Returns `null` for non-finite or zero deltas so a no-op scroll never turns
     * into an accidental 150 ms tap at the center of the screen.
     */
    fun scrollPath(width: Int, height: Int, dx: Float, dy: Float): List<Pixel>? {
        if (!dx.isFinite() || !dy.isFinite()) return null
        if (dx == 0f && dy == 0f) return null
        val w = maxOf(width, 1).toFloat()
        val h = maxOf(height, 1).toFloat()
        val cx = w / 2f
        val cy = h / 2f
        val maxTravelX = w * 0.35f
        val maxTravelY = h * 0.35f
        val perNotch = minOf(w, h) * 0.09f
        val travelX = (-dx * perNotch).coerceIn(-maxTravelX, maxTravelX)
        val travelY = (-dy * perNotch).coerceIn(-maxTravelY, maxTravelY)
        val start = Pixel((cx - travelX / 2f).coerceIn(0f, w - 1f), (cy - travelY / 2f).coerceIn(0f, h - 1f))
        val end = Pixel((cx + travelX / 2f).coerceIn(0f, w - 1f), (cy + travelY / 2f).coerceIn(0f, h - 1f))
        if (start == end) return null
        return listOf(start, end)
    }
}
