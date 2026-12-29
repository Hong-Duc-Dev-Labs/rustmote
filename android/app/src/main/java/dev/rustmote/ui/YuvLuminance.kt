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
        // Check strides and overflow in 64-bit before allocating the output.
        val neededInRow = if (pixelStride == 1) {
            width.toLong()
        } else {
            (width - 1).toLong() * pixelStride + 1L
        }
        if (neededInRow > rowStride.toLong()) return null
        val total = width.toLong() * height.toLong()
        if (total > Int.MAX_VALUE) return null
        val src = buffer.duplicate()
        src.rewind()
        if (src.limit() <= 0) return null
        val out = ByteArray(total.toInt())
        for (y in 0 until height) {
            val rowStart = y.toLong() * rowStride
            if (rowStart >= src.limit()) return null
            val rowOffset = rowStart.toInt()
            val rowAvailable = minOf(rowStride.toLong(), src.limit().toLong() - rowOffset)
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
