package dev.rustmote.media

import android.media.MediaCodec
import android.media.MediaFormat
import android.os.Build
import android.view.Surface

/** Pure decoder configuration helpers (unit-tested on the JVM). */
object DecoderConfig {
    const val FLAG_KEY_FRAME = MediaCodec.BUFFER_FLAG_KEY_FRAME
    const val FLAG_CODEC_CONFIG = MediaCodec.BUFFER_FLAG_CODEC_CONFIG

    /** Wire `rustmote_proto::datagram::FLAG_IDR`. */
    const val WIRE_FLAG_IDR = 1

    /** Wire `rustmote_proto::datagram::FLAG_HAS_SPS_PPS`. */
    const val WIRE_FLAG_HAS_SPS_PPS = 2

    /** Wire `rustmote_proto::datagram::FLAG_END_OF_FRAME`. */
    const val WIRE_FLAG_END_OF_FRAME = 4

    fun evenDimension(value: Int): Int = maxOf(2, value and 1.inv())

    /**
     * Translate wire `DatagramFlags` to `MediaCodec.BUFFER_FLAG_*`.
     *
     * Bit 1 (`HAS_SPS_PPS`) is *not* `BUFFER_FLAG_CODEC_CONFIG`: an IDR keeps
     * its inline SPS/PPS inside the media access unit, and flagging it as
     * config-only would make hardware decoders skip the IDR slice. Bit 2
     * (`END_OF_FRAME`) must not become `BUFFER_FLAG_END_OF_STREAM`.
     */
    fun mediaCodecFlags(wireFlags: Int): Int =
        if (wireFlags and WIRE_FLAG_IDR != 0) FLAG_KEY_FRAME else 0

    /** True when the Annex-B access unit contains an IDR slice (NAL type 5). */
    fun containsIdr(data: ByteArray): Boolean {
        var i = 0
        while (i + 3 < data.size) {
            if (data[i].toInt() == 0 && data[i + 1].toInt() == 0 && data[i + 2].toInt() == 1) {
                val header = data[i + 3].toInt() and 0xFF
                if (header and 0x1F == 5) return true
                i += 3
            } else {
                i += 1
            }
        }
        return false
    }

    fun createCodec(width: Int, height: Int, surface: Surface): MediaCodec {
        val w = evenDimension(width)
        val h = evenDimension(height)
        try {
            return newCodec(w, h, surface, lowLatency = true)
        } catch (_: Throwable) {
            return newCodec(w, h, surface, lowLatency = false)
        }
    }

    private fun newCodec(width: Int, height: Int, surface: Surface, lowLatency: Boolean): MediaCodec {
        val format = MediaFormat.createVideoFormat(MediaFormat.MIMETYPE_VIDEO_AVC, width, height)
        if (lowLatency) {
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
                runCatching { format.setInteger(MediaFormat.KEY_LOW_LATENCY, 1) }
            }
            runCatching { format.setInteger(MediaFormat.KEY_OPERATING_RATE, Short.MAX_VALUE.toInt()) }
        }
        val codec = MediaCodec.createDecoderByType(MediaFormat.MIMETYPE_VIDEO_AVC)
        try {
            codec.configure(format, surface, null, 0)
            codec.start()
            return codec
        } catch (t: Throwable) {
            runCatching { codec.release() }
            throw t
        }
    }
}

/** Pure admission/queue rules for [HardwareDecoder] (JVM-testable). */
object DecoderAdmission {
    /**
     * Accepts a unit only for the configured epoch, and while resyncing only
     * keyframes / codec-config samples.
     */
    fun accepts(
        streamGen: Int,
        targetGen: Int,
        awaitingKeyframe: Boolean,
        keyframe: Boolean,
        config: Boolean,
    ): Boolean = streamGen == targetGen && (!awaitingKeyframe || keyframe || config)

    /** Input buffer capacity guard: never `put()` an oversized unit. */
    fun fitsInputBuffer(inputCapacity: Int, unitSize: Int): Boolean =
        unitSize > 0 && unitSize <= inputCapacity

    /** Reconfigure keeps units of the new epoch and drops stale ones (never blanket-clears). */
    fun <T> retainEpoch(units: MutableList<T>, streamGen: (T) -> Int, epoch: Int) {
        units.removeAll { streamGen(it) != epoch }
    }
}

/**
 * Low-latency H.264 decoder rendering zero-copy to a `Surface` (typically a
 * `SurfaceView`). Shared by the Phase 5 viewer and Phase 7 extended display.
 *
 * Every access unit carries its `streamGen`. `configure`/`reset` run
 * synchronously on the bridge pump thread before frames of the new epoch are
 * submitted, and the decode loop only drops units whose epoch differs from the
 * active one, so the IDR that triggered a reconfigure is never wiped.
 */
class HardwareDecoder(
    private val onRequestKeyframe: () -> Unit,
    private val onFrameRendered: (decodeMs: Double) -> Unit = {},
) {
    private class AccessUnit(
        val data: ByteArray,
        val ptsUs: Long,
        val flags: Int,
        val queuedNs: Long,
        val streamGen: Int,
    )

    private val lock = Object()
    private val queue = ArrayDeque<AccessUnit>()
    private var running = false
    private var thread: Thread? = null
    private var surface: Surface? = null
    private var targetWidth = 0
    private var targetHeight = 0
    private var targetGen = -1
    private var activeGen = -1
    private var configDirty = false
    private var awaitingKeyframe = true

    fun start(outputSurface: Surface) {
        synchronized(lock) {
            surface = outputSurface
            if (!running) {
                running = true
                thread = Thread(::decodeLoop, "rustmote-hwdec").apply {
                    isDaemon = true
                    start()
                }
            }
        }
    }

    fun stop() {
        val worker: Thread?
        synchronized(lock) {
            running = false
            worker = thread
            thread = null
            lock.notifyAll()
        }
        runCatching { worker?.join(750) }
    }

    /**
     * Configure for `streamGen`. Called synchronously from the bridge pump
     * thread before any frame of that epoch is submitted. Already-queued units
     * of the new epoch are kept; older epochs are dropped.
     */
    fun configure(width: Int, height: Int, streamGen: Int) {
        synchronized(lock) {
            targetWidth = DecoderConfig.evenDimension(width)
            targetHeight = DecoderConfig.evenDimension(height)
            targetGen = streamGen
            configDirty = true
            awaitingKeyframe = true
            DecoderAdmission.retainEpoch(queue, { it.streamGen }, streamGen)
            lock.notifyAll()
        }
    }

    /** Flush on epoch change (`VideoConfig` width == 0) and await the new IDR. */
    fun reset(streamGen: Int) {
        synchronized(lock) {
            targetWidth = 0
            targetHeight = 0
            targetGen = streamGen
            configDirty = true
            awaitingKeyframe = true
            DecoderAdmission.retainEpoch(queue, { it.streamGen }, streamGen)
            lock.notifyAll()
        }
    }

    /** [flags] are already translated to `MediaCodec.BUFFER_FLAG_*`. */
    fun submit(data: ByteArray, ptsUs: Long, flags: Int, streamGen: Int) {
        if (data.isEmpty()) return
        val key = flags and DecoderConfig.FLAG_KEY_FRAME != 0 || DecoderConfig.containsIdr(data)
        val config = flags and DecoderConfig.FLAG_CODEC_CONFIG != 0
        var requestKeyframe = false
        synchronized(lock) {
            if (!running) return
            if (!DecoderAdmission.accepts(streamGen, targetGen, awaitingKeyframe, key, config)) return
            val unit = AccessUnit(data, ptsUs, flags, System.nanoTime(), streamGen)
            if (queue.size >= MAX_QUEUED_UNITS) {
                queue.clear()
                if (key) {
                    queue.addLast(unit)
                    awaitingKeyframe = false
                } else {
                    awaitingKeyframe = true
                    requestKeyframe = true
                }
            } else {
                if (key) awaitingKeyframe = false
                queue.addLast(unit)
                lock.notifyAll()
            }
        }
        if (requestKeyframe) runCatching { onRequestKeyframe() }
    }

    private fun decodeLoop() {
        var codec: MediaCodec? = null
        val info = MediaCodec.BufferInfo()
        try {
            while (true) {
                var dirty: Boolean
                var width: Int
                var height: Int
                var gen: Int
                var output: Surface?
                var keepRunning: Boolean
                synchronized(lock) {
                    keepRunning = running
                    dirty = configDirty
                    width = targetWidth
                    height = targetHeight
                    gen = targetGen
                    output = surface
                    if (dirty) configDirty = false
                }
                if (!keepRunning) break
                if (dirty) {
                    releaseCodec(codec)
                    codec = null
                    activeGen = gen
                    synchronized(lock) {
                        // Keep the new epoch's IDR; only stale units are dropped.
                        DecoderAdmission.retainEpoch(queue, { it.streamGen }, gen)
                        val queuedKey = queue.any { unit ->
                            unit.flags and DecoderConfig.FLAG_KEY_FRAME != 0 ||
                                DecoderConfig.containsIdr(unit.data)
                        }
                        awaitingKeyframe = width <= 0 || height <= 0 || !queuedKey
                    }
                    if (width > 0 && height > 0 && output != null) {
                        val created = runCatching {
                            DecoderConfig.createCodec(width, height, output)
                        }.getOrNull()
                        codec = created
                        if (created == null) {
                            runCatching { onRequestKeyframe() }
                            // Retry codec creation shortly instead of parking forever.
                            synchronized(lock) {
                                configDirty = true
                                lock.wait(250)
                            }
                        }
                    } else {
                        runCatching { onRequestKeyframe() }
                    }
                }
                val active = codec
                if (active == null) {
                    synchronized(lock) { lock.wait(5) }
                    continue
                }
                val unit = pollUnit(activeGen)
                if (unit == null) {
                    drainOutput(active, info)
                    continue
                }
                try {
                    val inIndex = active.dequeueInputBuffer(10_000)
                    if (inIndex < 0) {
                        requeue(unit)
                        synchronized(lock) { awaitingKeyframe = true }
                        drainOutput(active, info)
                        runCatching { onRequestKeyframe() }
                        continue
                    }
                    val input = active.getInputBuffer(inIndex)
                    if (input == null) {
                        requeue(unit)
                        synchronized(lock) { awaitingKeyframe = true }
                        runCatching { onRequestKeyframe() }
                        continue
                    }
                    input.clear()
                    if (!DecoderAdmission.fitsInputBuffer(input.remaining(), unit.data.size)) {
                        // Oversized access unit cannot fit the codec input buffer:
                        // drop it and resync on a fresh keyframe (never kill the thread).
                        synchronized(lock) {
                            queue.clear()
                            awaitingKeyframe = true
                        }
                        runCatching { onRequestKeyframe() }
                        continue
                    }
                    input.put(unit.data)
                    active.queueInputBuffer(inIndex, 0, unit.data.size, unit.ptsUs, unit.flags)
                    drainOutput(active, info)
                    val elapsedMs = (System.nanoTime() - unit.queuedNs) / 1_000_000.0
                    runCatching { onFrameRendered(elapsedMs) }
                } catch (_: Exception) {
                    // IllegalStateException / BufferOverflowException / IllegalArgumentException:
                    // rebuild the codec and resync on the next keyframe.
                    releaseCodec(active)
                    codec = null
                    synchronized(lock) {
                        configDirty = true
                        awaitingKeyframe = true
                    }
                    runCatching { onRequestKeyframe() }
                }
            }
        } catch (_: InterruptedException) {
            // Shutdown.
        } finally {
            releaseCodec(codec)
        }
    }

    private fun pollUnit(expectedGen: Int): AccessUnit? {
        synchronized(lock) {
            while (true) {
                val iterator = queue.iterator()
                while (iterator.hasNext()) {
                    val candidate = iterator.next()
                    if (candidate.streamGen != expectedGen) {
                        iterator.remove()
                        continue
                    }
                    iterator.remove()
                    return candidate
                }
                if (!running || configDirty) return null
                lock.wait(10)
            }
        }
    }

    private fun requeue(unit: AccessUnit) {
        synchronized(lock) {
            if (unit.streamGen != targetGen) return
            if (queue.size < MAX_QUEUED_UNITS) queue.addFirst(unit)
        }
    }

    private fun drainOutput(codec: MediaCodec, info: MediaCodec.BufferInfo) {
        while (true) {
            val outIndex = try {
                codec.dequeueOutputBuffer(info, 0)
            } catch (_: IllegalStateException) {
                return
            }
            when {
                outIndex >= 0 -> {
                    val rendered = try {
                        codec.releaseOutputBuffer(outIndex, true)
                        true
                    } catch (_: IllegalStateException) {
                        false
                    }
                    if (!rendered) return
                }
                outIndex == MediaCodec.INFO_OUTPUT_FORMAT_CHANGED -> {
                    // Resolution changes are handled via VideoConfig before decode;
                    // the SurfaceView scales the output surface.
                }
                else -> return
            }
        }
    }

    private fun releaseCodec(codec: MediaCodec?) {
        if (codec == null) return
        runCatching { codec.stop() }
        runCatching { codec.release() }
    }

    private companion object {
        const val MAX_QUEUED_UNITS = 4
    }
}
