package dev.rustmote.ui

/** Pure touch mapping helpers for the Android viewer (unit-tested on JVM). */
object ViewerTouchMapper {
    const val PIXELS_PER_WHEEL_NOTCH = 90f
    const val TAP_SLOP_PX = 16f
    const val TAP_MAX_MS = 220L

    /** Normalize a view-local touch point to `[0,1]` monitor coordinates. */
    fun normalize(x: Float, y: Float, width: Int, height: Int): Pair<Float, Float> {
        val w = maxOf(width - 1, 1).toFloat()
        val h = maxOf(height - 1, 1).toFloat()
        val u = if (x.isFinite()) (x / w).coerceIn(0f, 1f) else 0f
        val v = if (y.isFinite()) (y / h).coerceIn(0f, 1f) else 0f
        return u to v
    }

    data class ScrollDelta(val dx: Float, val dy: Float)

    /**
     * Convert a two-finger drag (view pixels) into wheel notches. Dragging
     * fingers down scrolls content down (negative Windows wheel delta).
     */
    fun scrollFromDrag(dxPx: Float, dyPx: Float): ScrollDelta? {
        if (!dxPx.isFinite() || !dyPx.isFinite()) return null
        val ax = kotlin.math.abs(dxPx)
        val ay = kotlin.math.abs(dyPx)
        if (ax < 1.5f && ay < 1.5f) return null
        return ScrollDelta(
            dx = if (ax < 1.5f) 0f else -dxPx / PIXELS_PER_WHEEL_NOTCH,
            dy = if (ay < 1.5f) 0f else -dyPx / PIXELS_PER_WHEEL_NOTCH,
        )
    }

    fun movedBeyondSlop(dxPx: Float, dyPx: Float, slop: Float = TAP_SLOP_PX): Boolean {
        val dx = if (dxPx.isFinite()) dxPx else 0f
        val dy = if (dyPx.isFinite()) dyPx else 0f
        return kotlin.math.sqrt(dx * dx + dy * dy) > slop
    }

    fun isTap(durationMs: Long, dxPx: Float, dyPx: Float): Boolean =
        durationMs <= TAP_MAX_MS && !movedBeyondSlop(dxPx, dyPx)

    fun isTwoFingerTap(durationMs: Long, dxPx: Float, dyPx: Float): Boolean =
        durationMs <= TAP_MAX_MS && !movedBeyondSlop(dxPx, dyPx, slop = 28f)

    /** Virtual cursor for trackpad mode: relative moves accumulate in `[0,1]`. */
    class TrackpadCursor(startU: Float = 0.5f, startV: Float = 0.5f) {
        var u: Float = startU.coerceIn(0f, 1f)
            private set
        var v: Float = startV.coerceIn(0f, 1f)
            private set

        fun set(u: Float, v: Float) {
            this.u = if (u.isFinite()) u.coerceIn(0f, 1f) else 0f
            this.v = if (v.isFinite()) v.coerceIn(0f, 1f) else 0f
        }

        fun moveBy(
            dxPx: Float,
            dyPx: Float,
            viewWidth: Int,
            viewHeight: Int,
            sensitivity: Float = 1.6f,
        ): Pair<Float, Float> {
            val w = maxOf(viewWidth, 1).toFloat()
            val h = maxOf(viewHeight, 1).toFloat()
            val du = if (dxPx.isFinite()) dxPx / w * sensitivity else 0f
            val dv = if (dyPx.isFinite()) dyPx / h * sensitivity else 0f
            u = (u + du).coerceIn(0f, 1f)
            v = (v + dv).coerceIn(0f, 1f)
            return u to v
        }
    }
}
