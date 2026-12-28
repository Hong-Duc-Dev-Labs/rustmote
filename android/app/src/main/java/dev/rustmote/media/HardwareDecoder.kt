package dev.rustmote.media

import android.media.MediaCodec
import android.media.MediaFormat
import android.os.Build
import android.view.Surface
import java.util.concurrent.ArrayBlockingQueue
import java.util.concurrent.TimeUnit

/** Pure decoder configuration helpers (unit-tested on the JVM). */
object DecoderConfig {
    const val FLAG_KEY_FRAME = MediaCodec.BUFFER_FLAG_KEY_FRAME
    const val FLAG_CODEC_CONFIG = MediaCodec.BUFFER_FLAG_CODEC_CONFIG

    fun evenDimension(value: Int): Int = maxOf(2, value and 1.inv())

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

/**
 * Low-latency H.264 decoder rendering zero-copy to a `Surface` (typically a
 * `SurfaceView`). Shared by the Phase 5 viewer and Phase 7 extended display.
 * `stream_gen` changes flush the decoder and wait for the next IDR.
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
    )

    private val lock = Object()
    private val queue = ArrayBlockingQueue<AccessUnit>(4)
    @Volatile
    private var running = false
    private var thread: Thread? = null
    private var surface: Surface? = null
    private var targetWidth = 0
    private var targetHeight = 0
    private var targetGen = -1
    private var configDirty = false
    @Volatile
    private var awaitingKeyframe = true

    @Volatile
    var framesDecoded: Long = 0
        private set

    @Volatile
    var lastDecodeMs: Double = 0.0
        private set

    @Volatile
    var activeStreamGen: Int = -1
        private set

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

    /** Configure for a new stream or resolution. Waits for the next keyframe. */
    fun configure(width: Int, height: Int, streamGen: Int) {
        synchronized(lock) {
            targetWidth = DecoderConfig.evenDimension(width)
            targetHeight = DecoderConfig.evenDimension(height)
            targetGen = streamGen
            configDirty = true
            awaitingKeyframe = true
            queue.clear()
            lock.notifyAll()
        }
    }

    /** Flush on stream_gen change (VideoConfig width == 0) and await new SPS. */
    fun reset(streamGen: Int) {
        synchronized(lock) {
            targetWidth = 0
            targetHeight = 0
            targetGen = streamGen
            configDirty = true
            awaitingKeyframe = true
            queue.clear()
            lock.notifyAll()
        }
    }

    fun submit(data: ByteArray, ptsUs: Long, flags: Int) {
        if (!running || data.isEmpty()) return
        val config = flags and DecoderConfig.FLAG_CODEC_CONFIG != 0
        val key = flags and DecoderConfig.FLAG_KEY_FRAME != 0 || DecoderConfig.containsIdr(data)
        if (awaitingKeyframe && !key && !config) return
        if (key) awaitingKeyframe = false
        val accepted = queue.offer(AccessUnit(data, ptsUs, flags, System.nanoTime()))
        if (!accepted) {
            // Decoder is behind: drop queued frames and request a fresh IDR.
            queue.clear()
            awaitingKeyframe = true
            runCatching { onRequestKeyframe() }
        }
    }

    private fun decodeLoop() {
        var codec: MediaCodec? = null
        val info = MediaCodec.BufferInfo()
        try {
            while (true) {
                var dirty: Boolean
                var width: Int
                var height: Int
                var streamGen: Int
                var output: Surface?
                var keepRunning: Boolean
                synchronized(lock) {
                    keepRunning = running
                    dirty = configDirty
                    width = targetWidth
                    height = targetHeight
                    streamGen = targetGen
                    output = surface
                    if (dirty) configDirty = false
                }
                if (!keepRunning) break
                if (dirty) {
                    releaseCodec(codec)
                    codec = null
                    activeStreamGen = streamGen
                    queue.clear()
                    if (width > 0 && height > 0 && output != null) {
                        codec = runCatching { DecoderConfig.createCodec(width, height, output) }.getOrNull()
                        if (codec == null) awaitingKeyframe = true
                    }
                }
                val active = codec
                if (active == null) {
                    Thread.sleep(5)
                    continue
                }
                val unit = queue.poll(10, TimeUnit.MILLISECONDS)
                if (unit == null) {
                    drainOutput(active, info)
                    continue
                }
                try {
                    val inIndex = active.dequeueInputBuffer(10_000)
                    if (inIndex >= 0) {
                        val input = active.getInputBuffer(inIndex)
                        if (input != null) {
                            input.clear()
                            input.put(unit.data)
                            active.queueInputBuffer(inIndex, 0, unit.data.size, unit.ptsUs, unit.flags)
                        }
                    } else {
                        awaitingKeyframe = true
                        runCatching { onRequestKeyframe() }
                    }
                    drainOutput(active, info)
                    val elapsedMs = (System.nanoTime() - unit.queuedNs) / 1_000_000.0
                    lastDecodeMs = elapsedMs
                    onFrameRendered(elapsedMs)
                } catch (_: IllegalStateException) {
                    releaseCodec(active)
                    codec = null
                    awaitingKeyframe = true
                }
            }
        } catch (_: InterruptedException) {
            // Shutdown.
        } finally {
            releaseCodec(codec)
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
                    framesDecoded += 1
                }
                outIndex == MediaCodec.INFO_OUTPUT_FORMAT_CHANGED -> {
                    // Resolution changes are handled by the surface scaling;
                    // dims arrived via VideoConfig before the first frame.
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
}
