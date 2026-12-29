package dev.rustmote.ui

import com.google.zxing.BarcodeFormat
import com.google.zxing.EncodeHintType
import com.google.zxing.qrcode.QRCodeWriter
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test

class QrUtilTest {
    private fun qrLuminance(text: String, size: Int): ByteArray {
        val hints = mapOf(EncodeHintType.MARGIN to 4, EncodeHintType.CHARACTER_SET to "UTF-8")
        val matrix = QRCodeWriter().encode(text, BarcodeFormat.QR_CODE, size, size, hints)
        val out = ByteArray(size * size)
        for (y in 0 until size) {
            for (x in 0 until size) {
                out[y * size + x] = if (matrix[x, y]) 0 else 255.toByte()
            }
        }
        return out
    }

    @Test
    fun decodesQrFromLuminancePlane() {
        val payload = "rustmote://pair?endpoint=abc123&token=xyz"
        val size = 512
        val luminance = qrLuminance(payload, size)
        assertEquals(payload, QrUtil.decodeLuminance(luminance, size, size))
    }

    @Test
    fun rejectsBlankAndInvalidFrames() {
        val size = 256
        assertNull(QrUtil.decodeLuminance(ByteArray(size * size) { 0xFF.toByte() }, size, size))
        assertNull(QrUtil.decodeLuminance(ByteArray(size * size), 0, size))
        assertNull(QrUtil.decodeLuminance(ByteArray(16), 64, 64))
    }
}
