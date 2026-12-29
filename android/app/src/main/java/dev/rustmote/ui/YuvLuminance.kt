package dev.rustmote.ui

import java.nio.ByteBuffer

/** Extracts the luminance plane from a Camera2 YUV_420_888 image buffer. */
object YuvLuminance {
    fun copyYPlane(
        buffer: ByteBuffer,
        width: Int,
        height: Int,
        rowStride: Int,
        pixelStride: Int,
    ): ByteArray? {
        if (width <= 0 || height <= 0 || rowStride < width || pixelStride <= 0) return null
        val src = buffer.duplicate()
        src.rewind()
        if (src.limit() <= 0) return null
        val out = ByteArray(width * height)
        val neededInRow = if (pixelStride == 1) width else (width - 1) * pixelStride + 1
        if (neededInRow > rowStride) return null
        for (y in 0 until height) {
            val rowStart = y.toLong() * rowStride
            if (rowStart >= src.limit()) return null
            val rowOffset = rowStart.toInt()
            val rowAvailable = minOf(rowStride, src.limit() - rowOffset)
            if (rowAvailable < neededInRow) return null
            var dst = y * width
            if (pixelStride == 1) {
                src.position(rowOffset)
                src.get(out, dst, width)
            } else {
                for (x in 0 until width) {
                    out[dst++] = src.get(rowOffset + x * pixelStride)
                }
            }
        }
        return out
    }
}
