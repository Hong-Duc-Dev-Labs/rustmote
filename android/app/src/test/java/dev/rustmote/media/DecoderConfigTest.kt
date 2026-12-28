package dev.rustmote.media

import android.media.MediaCodec
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class DecoderConfigTest {
    @Test
    fun wireFlagsMapOnlyIdrToKeyFrame() {
        // IDR | HAS_SPS_PPS (3) is what the packetizer sets on every keyframe.
        assertEquals(MediaCodec.BUFFER_FLAG_KEY_FRAME, DecoderConfig.mediaCodecFlags(3))
        assertEquals(MediaCodec.BUFFER_FLAG_KEY_FRAME, DecoderConfig.mediaCodecFlags(1))
        // HAS_SPS_PPS must NOT become BUFFER_FLAG_CODEC_CONFIG (2) for a media frame.
        assertEquals(0, DecoderConfig.mediaCodecFlags(2))
        assertEquals(0, DecoderConfig.mediaCodecFlags(4))
        assertEquals(MediaCodec.BUFFER_FLAG_KEY_FRAME, DecoderConfig.mediaCodecFlags(7))
        assertEquals(0, DecoderConfig.mediaCodecFlags(0))
        assertFalse(DecoderConfig.mediaCodecFlags(3) and MediaCodec.BUFFER_FLAG_CODEC_CONFIG != 0)
        assertFalse(DecoderConfig.mediaCodecFlags(3) and MediaCodec.BUFFER_FLAG_END_OF_STREAM != 0)
    }

    private fun annex(vararg values: Int): ByteArray = ByteArray(values.size) { values[it].toByte() }

    @Test
    fun detectsIdrInAnnexBAccessUnit() {
        val idr = annex(0, 0, 0, 1, 0x65, 0x88, 0x84)
        val pFrame = annex(0, 0, 0, 1, 0x41, 0x9A, 0x00)
        val spsOnly = annex(0, 0, 0, 1, 0x67, 0x64, 0x00, 0x1F)
        assertTrue(DecoderConfig.containsIdr(idr))
        assertFalse(DecoderConfig.containsIdr(pFrame))
        assertFalse(DecoderConfig.containsIdr(spsOnly))
    }

    @Test
    fun evenDimensionRoundsOddAndTinyValues() {
        assertEquals(2, DecoderConfig.evenDimension(0))
        assertEquals(2400, DecoderConfig.evenDimension(2401))
        assertEquals(1080, DecoderConfig.evenDimension(1080))
    }

    @Test
    fun admissionRejectsStaleEpochAndNonKeyframeWhileResyncing() {
        // After configure(gen=2) awaiting keyframe: old-gen IDR and new-gen P frame drop.
        assertFalse(DecoderAdmission.accepts(streamGen = 1, targetGen = 2, awaitingKeyframe = true, keyframe = true, config = false))
        assertFalse(DecoderAdmission.accepts(streamGen = 2, targetGen = 2, awaitingKeyframe = true, keyframe = false, config = false))
        // The triggering IDR of the new epoch and subsequent P frames pass.
        assertTrue(DecoderAdmission.accepts(streamGen = 2, targetGen = 2, awaitingKeyframe = true, keyframe = true, config = false))
        assertTrue(DecoderAdmission.accepts(streamGen = 2, targetGen = 2, awaitingKeyframe = false, keyframe = false, config = false))
        // Unconfigured decoder (targetGen = -1) rejects frames.
        assertFalse(DecoderAdmission.accepts(streamGen = 1, targetGen = -1, awaitingKeyframe = true, keyframe = true, config = false))
    }

    @Test
    fun reconfigureRetainsNewEpochIdrAndDropsStaleUnits() {
        val queue = mutableListOf(1 to "P-old", 2 to "IDR-new", 2 to "P-new")
        DecoderAdmission.retainEpoch(queue, { it.first }, epoch = 2)
        assertEquals(listOf(2 to "IDR-new", 2 to "P-new"), queue)
    }

    @Test
    fun oversizedAccessUnitIsRejectedBeforeInputBufferPut() {
        assertTrue(DecoderAdmission.fitsInputBuffer(inputCapacity = 1024, unitSize = 1024))
        assertFalse(DecoderAdmission.fitsInputBuffer(inputCapacity = 1024, unitSize = 1025))
        assertFalse(DecoderAdmission.fitsInputBuffer(inputCapacity = 1024, unitSize = 0))
        assertFalse(DecoderAdmission.fitsInputBuffer(inputCapacity = -1, unitSize = 1))
    }
}
