package dev.rustmote.ui

import dev.rustmote.bridge.MonitorInfo
import kotlin.math.floor

/** Resolved stream caps sent through `SelectMonitor` + `BitrateHint`. */
data class StreamSelection(
    val maxWidth: Int,
    val maxHeight: Int,
    val targetFps: Int,
    val targetBitrateKbps: Int,
)

enum class StreamQuality(
    val label: String,
    val shortLabel: String,
    val longEdgeCap: Int,
    val targetFps: Int,
    val targetKbps: Int,
) {
    FULL("Full quality", "Full", 0, 60, 8000),
    BALANCED("Balanced", "Balanced", 1920, 30, 4000),
    SAVER("Data saver", "Saver", 1280, 15, 1500);

    fun next(): StreamQuality = entries[(ordinal + 1) % entries.size]

    companion object {
        const val MAX_DIMENSION = 16384
        private const val MIN_DIMENSION = 2

        /**
         * Compute the capture box for [quality]. A monitor's native dimensions
         * are fitted into the phone display first (never upscaling), then the
         * preset's long-edge cap is applied. Falls back to the phone display
         * when the host has not published monitor dimensions yet.
         */
        fun selection(
            quality: StreamQuality,
            monitor: MonitorInfo?,
            displaySize: Pair<Int, Int>,
        ): StreamSelection {
            val displayW = displaySize.first.coerceAtLeast(MIN_DIMENSION)
            val displayH = displaySize.second.coerceAtLeast(MIN_DIMENSION)
            val nativeW = monitor?.width?.takeIf { it >= MIN_DIMENSION } ?: displayW
            val nativeH = monitor?.height?.takeIf { it >= MIN_DIMENSION } ?: displayH
            val capScale = quality.longEdgeCap
                .takeIf { it > 0 }
                ?.let { it.toDouble() / maxOf(nativeW, nativeH).toDouble() }
                ?: 1.0
            val scale = minOf(
                1.0,
                displayW.toDouble() / nativeW.toDouble(),
                displayH.toDouble() / nativeH.toDouble(),
                capScale,
            )
            return StreamSelection(
                maxWidth = evenDimension(nativeW, scale),
                maxHeight = evenDimension(nativeH, scale),
                targetFps = quality.targetFps,
                targetBitrateKbps = quality.targetKbps,
            )
        }

        private fun evenDimension(source: Int, scale: Double): Int {
            val scaled = floor(source.toDouble() * scale).toInt()
            val bounded = scaled.coerceIn(MIN_DIMENSION, MAX_DIMENSION)
            return (bounded and 1.inv()).coerceAtLeast(MIN_DIMENSION)
        }
    }
}
