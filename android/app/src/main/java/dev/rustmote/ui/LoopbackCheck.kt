package dev.rustmote.ui

import android.graphics.Color
import android.os.SystemClock
import android.view.Surface
import android.widget.LinearLayout
import android.widget.TextView
import android.util.Log
import android.graphics.Canvas
import android.graphics.Paint
import android.media.MediaCodec
import android.media.MediaCodecInfo
import android.media.MediaFormat
import android.os.Handler
import android.os.Looper

/**
 * Safe on-device MediaCodec loopback check (H.264 encode -> decode into an
 * offscreen `SurfaceTexture`) triggered by `--ez loopback true`. Logs
 * `RUSTMOTE_LOOPBACK` and renders the summary (non-blocking UI).
 */
object LoopbackCheck {
    private const val TAG = "RustmoteLoopback"
    private const val WIDTH = 1280
    private const val HEIGHT = 720
    private const val FRAMES = 60

    fun showAndRun(activity: MainActivity, container: LinearLayout) {
        val status = TextView(activity).apply {
            setTextColor(Studio.INK)
            textSize = 16f
            typeface = Studio.sans(activity)
            text = "Running MediaCodec loopback check…"
        }
        container.addView(status)
        Thread({
            val summary = run()
            Log.i(TAG, summary)
            Handler(Looper.getMainLooper()).post { status.text = summary }
        }, "rustmote-loopback").apply {
            isDaemon = true
            start()
        }
    }

    private fun run(): String {
        var encoder: MediaCodec? = null
        var decoder: MediaCodec? = null
        var inputSurface: Surface? = null
        var outputSurface: Surface? = null
        var surfaceTexture: android.graphics.SurfaceTexture? = null
        try {
            val encFormat = MediaFormat.createVideoFormat(MediaFormat.MIMETYPE_VIDEO_AVC, WIDTH, HEIGHT).apply {
                setInteger(MediaFormat.KEY_COLOR_FORMAT, MediaCodecInfo.CodecCapabilities.COLOR_FormatSurface)
                setInteger(MediaFormat.KEY_BIT_RATE, 6_000_000)
                setInteger(MediaFormat.KEY_FRAME_RATE, 30)
                setInteger(MediaFormat.KEY_I_FRAME_INTERVAL, 1)
            }
            encoder = MediaCodec.createEncoderByType(MediaFormat.MIMETYPE_VIDEO_AVC).apply {
                configure(encFormat, null, null, MediaCodec.CONFIGURE_FLAG_ENCODE)
                inputSurface = createInputSurface()
                start()
            }
            surfaceTexture = android.graphics.SurfaceTexture(0).apply { setDefaultBufferSize(WIDTH, HEIGHT) }
            outputSurface = Surface(surfaceTexture)
            val decFormat = MediaFormat.createVideoFormat(MediaFormat.MIMETYPE_VIDEO_AVC, WIDTH, HEIGHT)
            decoder = MediaCodec.createDecoderByType(MediaFormat.MIMETYPE_VIDEO_AVC).apply {
                configure(decFormat, outputSurface, null, 0)
                start()
            }
            val encInfo = MediaCodec.BufferInfo()
            val decInfo = MediaCodec.BufferInfo()
            val paint = Paint().apply { color = Color.rgb(30, 120, 200) }
            var rendered = 0
            val decodeTimesUs = ArrayList<Long>(FRAMES)
            val startNs = System.nanoTime()
            for (frame in 0 until FRAMES) {
                val surface = inputSurface!!
                val canvas = surface.lockCanvas(null)
                canvas.drawColor(Color.rgb((frame * 4) % 255, 64, 180))
                canvas.drawRect(40f, 40f, 300f, 200f, paint)
                surface.unlockCanvasAndPost(canvas)

                var progress = false
                val deadline = SystemClock.elapsedRealtime() + 500
                while (!progress && SystemClock.elapsedRealtime() < deadline) {
                    val outIdx = encoder!!.dequeueOutputBuffer(encInfo, 20_000)
                    if (outIdx < 0) continue
                    try {
                        if (encInfo.size > 0) {
                            val encoded = encoder!!.getOutputBuffer(outIdx)
                            if (encoded != null) {
                                encoded.position(encInfo.offset)
                                encoded.limit(encInfo.offset + encInfo.size)
                                val t0 = System.nanoTime()
                                val inIdx = decoder!!.dequeueInputBuffer(20_000)
                                if (inIdx >= 0) {
                                    val decIn = decoder!!.getInputBuffer(inIdx)!!
                                    decIn.clear()
                                    decIn.put(encoded)
                                    decoder!!.queueInputBuffer(
                                        inIdx,
                                        0,
                                        encInfo.size,
                                        encInfo.presentationTimeUs,
                                        encInfo.flags,
                                    )
                                    progress = true
                                }
                                var decOut = decoder!!.dequeueOutputBuffer(decInfo, 20_000)
                                while (decOut >= 0) {
                                    decoder!!.releaseOutputBuffer(decOut, true)
                                    decodeTimesUs.add((System.nanoTime() - t0) / 1_000L)
                                    rendered += 1
                                    decOut = decoder!!.dequeueOutputBuffer(decInfo, 0)
                                }
                            }
                        }
                    } finally {
                        encoder!!.releaseOutputBuffer(outIdx, false)
                    }
                }
            }
            val elapsedMs = (System.nanoTime() - startNs) / 1_000_000.0
            decodeTimesUs.sort()
            val p50 = if (decodeTimesUs.isEmpty()) 0.0 else decodeTimesUs[decodeTimesUs.size / 2] / 1000.0
            val p95 = if (decodeTimesUs.isEmpty()) 0.0 else decodeTimesUs[((decodeTimesUs.size - 1) * 0.95).toInt()] / 1000.0
            return "LOOPBACK_OK enc=${encoder!!.name} dec=${decoder!!.name} rendered=$rendered/$FRAMES " +
                "elapsed=${"%.1f".format(elapsedMs)}ms decode_p50=${"%.2f".format(p50)}ms p95=${"%.2f".format(p95)}ms"
        } catch (t: Throwable) {
            Log.e(TAG, "LOOPBACK_FAIL", t)
            return "LOOPBACK_FAIL ${t.javaClass.simpleName}: ${t.message}"
        } finally {
            runCatching { encoder?.stop() }
            runCatching { encoder?.release() }
            runCatching { decoder?.stop() }
            runCatching { decoder?.release() }
            runCatching { inputSurface?.release() }
            runCatching { outputSurface?.release() }
            runCatching { surfaceTexture?.release() }
        }
    }
}
