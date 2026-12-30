package dev.rustmote.host

import kotlin.math.roundToInt

/** Pure geometry/bitrate helpers for `ScreenCaptureService` (unit-tested on JVM). */
object CaptureGeometry {
    const val DEFAULT_FPS = 60
    const val DEFAULT_BITRATE_KBPS = 8000
    const val MIN_BITRATE_KBPS = 500
    const val MAX_BITRATE_KBPS = 50_000
    const val MAX_DIMENSION = 3840
    const val MIN_DIMENSION = 240

    fun even(value: Int): Int = maxOf(2, value and 1.inv())

    /**
     * Even-clamped encode dimensions for a capture config. [rotationDeg] of 90
     * or 270 swaps width/height (portrait <-> landscape). `maxWidth`/`maxHeight`
     * of 0 mean native size.
     */
    fun targetSize(
        displayWidth: Int,
        displayHeight: Int,
        rotationDeg: Int,
        maxWidth: Int,
        maxHeight: Int,
    ): Pair<Int, Int> {
        val swapped = rotationDeg == 90 || rotationDeg == 270
        var width = if (swapped) displayHeight else displayWidth
        var height = if (swapped) displayWidth else displayHeight
        width = width.coerceAtLeast(2)
        height = height.coerceAtLeast(2)
        if (maxWidth > 0 && width > maxWidth) {
            val scale = maxWidth.toFloat() / width
            width = (width * scale).roundToInt()
            height = (height * scale).roundToInt()
        }
        if (maxHeight > 0 && height > maxHeight) {
            val scale = maxHeight.toFloat() / height
            width = (width * scale).roundToInt()
            height = (height * scale).roundToInt()
        }
        return clampDimension(width) to clampDimension(height)
    }

    /**
     * Fit current-orientation content dimensions to the negotiated maximum.
     * Viewer caps can lag one rotation behind (the viewer only recomputes them
     * after the next DisplayTopology), so swap portrait/landscape cap pairs
     * instead of shrinking the rotated display to the old short edge.
     */
    fun fitMax(width: Int, height: Int, maxWidth: Int, maxHeight: Int): Pair<Int, Int> {
        val capsPortrait = maxWidth < maxHeight
        val sourcePortrait = width < height
        val swap = maxWidth > 0 && maxHeight > 0 &&
            maxWidth != maxHeight && width != height &&
            capsPortrait != sourcePortrait
        val (fitW, fitH) = if (swap) maxHeight to maxWidth else maxWidth to maxHeight
        return targetSize(width, height, 0, fitW, fitH)
    }

    fun clampDimension(value: Int): Int {
        val bounded = value.coerceIn(MIN_DIMENSION, MAX_DIMENSION)
        return even(bounded)
    }

    fun clampBitrate(kbps: Int): Int = kbps.coerceIn(MIN_BITRATE_KBPS, MAX_BITRATE_KBPS)

    fun dpiScale(densityDpi: Int): Float = (densityDpi / 160f).coerceIn(0.5f, 8f)

    /** `Surface.ROTATION_*` (0..3) to clockwise degrees. */
    fun rotationDegrees(surfaceRotation: Int): Int = when (surfaceRotation) {
        1 -> 90
        2 -> 180
        3 -> 270
        else -> 0
    }

    /** `Display` refresh rate in millihertz, clamped to the protocol range. */
    fun refreshMhz(refreshRateHz: Float): Int {
        val hz = if (refreshRateHz.isFinite() && refreshRateHz > 0f) refreshRateHz else 60f
        return (hz * 1000f).toInt().coerceIn(1, 240_000)
    }
}
