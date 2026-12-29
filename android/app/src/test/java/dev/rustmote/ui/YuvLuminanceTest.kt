package dev.rustmote.ui

import java.nio.ByteBuffer
import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertNull
import org.junit.Test

class YuvLuminanceTest {
    @Test
    fun copiesTightlyPackedYPlane() {
        val plane = byteArrayOf(1, 2, 3, 4, 5, 6, 7, 8)
        val out = YuvLuminance.copyYPlane(ByteBuffer.wrap(plane), 4, 2, 4, 1)
        assertArrayEquals(plane, out)
    }

    @Test
    fun skipsRowPadding() {
        val plane = byteArrayOf(
            1, 2, 3, 4, 90, 91,
            5, 6, 7, 8, 92, 93,
        )
        val out = YuvLuminance.copyYPlane(ByteBuffer.wrap(plane), 4, 2, 6, 1)
        assertArrayEquals(byteArrayOf(1, 2, 3, 4, 5, 6, 7, 8), out)
    }

    @Test
    fun samplesPixelStrideGreaterThanOne() {
        val plane = byteArrayOf(
            10, 99, 20, 99, 30, 99,
            40, 99, 50, 99, 60, 99,
        )
        val out = YuvLuminance.copyYPlane(ByteBuffer.wrap(plane), 3, 2, 6, 2)
        assertArrayEquals(byteArrayOf(10, 20, 30, 40, 50, 60), out)
    }

    @Test
    fun readsFromBufferStartRegardlessOfPosition() {
        val buffer = ByteBuffer.wrap(byteArrayOf(1, 2, 3, 4))
        buffer.position(2)
        val out = YuvLuminance.copyYPlane(buffer, 2, 2, 2, 1)
        assertArrayEquals(byteArrayOf(1, 2, 3, 4), out)
    }

    @Test
    fun rejectsTruncatedOrInvalidInput() {
        assertNull(YuvLuminance.copyYPlane(ByteBuffer.wrap(ByteArray(7)), 4, 2, 4, 1))
        assertNull(YuvLuminance.copyYPlane(ByteBuffer.wrap(ByteArray(8)), 0, 2, 4, 1))
        assertNull(YuvLuminance.copyYPlane(ByteBuffer.wrap(ByteArray(8)), 4, 2, 3, 1))
        assertNull(YuvLuminance.copyYPlane(ByteBuffer.wrap(ByteArray(8)), 4, 2, 4, 0))
        assertNull(YuvLuminance.copyYPlane(ByteBuffer.wrap(ByteArray(4)), 3, 1, 4, 2))
        assertNull(YuvLuminance.copyYPlane(ByteBuffer.allocate(0), 4, 2, 4, 1))
    }
}
