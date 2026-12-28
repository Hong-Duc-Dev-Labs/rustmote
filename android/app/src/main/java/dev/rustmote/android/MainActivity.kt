package dev.rustmote.android

import android.app.Activity
import android.graphics.Color
import android.media.MediaCodec
import android.media.MediaCodecInfo
import android.media.MediaFormat
import android.os.Bundle
import android.text.InputType
import android.util.Log
import android.view.Gravity
import android.view.Surface
import android.view.SurfaceHolder
import android.view.SurfaceView
import android.view.ViewGroup
import android.view.inputmethod.BaseInputConnection
import android.view.inputmethod.EditorInfo
import android.view.inputmethod.InputConnection
import android.widget.Button
import android.widget.FrameLayout
import android.widget.LinearLayout
import android.widget.TextView
import kotlin.concurrent.thread
import kotlin.math.roundToInt

/**
 * Phase 0 Android Fallback Spike Host:
 * - Zero-copy HW MediaCodec H.264 encode -> decode -> SurfaceView loopback benchmark (1080p60)
 * - Parallel Vietnamese IME (InputConnection) + on-screen Ctrl/Alt/Win modifier probe
 */
class MainActivity : Activity(), SurfaceHolder.Callback {
    private val tag = "RustmoteSpike"
    private val imeBridge = AndroidImeBridge()

    private lateinit var surfaceView: SurfaceView
    private lateinit var statusText: TextView

    @Volatile
    private var running = false

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)

        val root = FrameLayout(this).apply {
            setBackgroundColor(Color.BLACK)
        }

        surfaceView = object : SurfaceView(this) {
            init {
                isFocusable = true
                isFocusableInTouchMode = true
            }

            override fun onCheckIsTextEditor(): Boolean = true

            override fun onCreateInputConnection(outAttrs: EditorInfo): InputConnection {
                outAttrs.inputType = InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_FLAG_NO_SUGGESTIONS
                outAttrs.imeOptions = EditorInfo.IME_FLAG_NO_EXTRACT_UI
                return object : BaseInputConnection(this, true) {
                    override fun setComposingText(text: CharSequence, newCursorPosition: Int): Boolean {
                        imeBridge.onSetComposingText(text)
                        updateOverlay()
                        return true
                    }

                    override fun commitText(text: CharSequence, newCursorPosition: Int): Boolean {
                        imeBridge.onCommitText(text)
                        updateOverlay()
                        return true
                    }

                    override fun deleteSurroundingText(beforeLength: Int, afterLength: Int): Boolean {
                        imeBridge.onDeleteSurroundingText(beforeLength)
                        updateOverlay()
                        return true
                    }
                }
            }
        }
        surfaceView.holder.addCallback(this)
        root.addView(
            surfaceView,
            FrameLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT,
                ViewGroup.LayoutParams.MATCH_PARENT,
            ),
        )

        val overlay = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(24, 64, 24, 24)
            setBackgroundColor(0x88000000.toInt())
        }
        statusText = TextView(this).apply {
            setTextColor(Color.WHITE)
            text = "Rustmote SurfaceView Spike: waiting for surface..."
        }
        val modRow = LinearLayout(this).apply { orientation = LinearLayout.HORIZONTAL }
        modRow.addView(Button(this).apply {
            text = "Ctrl"
            setOnClickListener {
                imeBridge.ctrlSticky = !imeBridge.ctrlSticky
                updateOverlay()
            }
        })
        modRow.addView(Button(this).apply {
            text = "Alt"
            setOnClickListener {
                imeBridge.altSticky = !imeBridge.altSticky
                updateOverlay()
            }
        })
        modRow.addView(Button(this).apply {
            text = "Win"
            setOnClickListener {
                imeBridge.metaSticky = !imeBridge.metaSticky
                updateOverlay()
            }
        })
        overlay.addView(statusText)
        overlay.addView(modRow)
        root.addView(
            overlay,
            FrameLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT,
                ViewGroup.LayoutParams.WRAP_CONTENT,
                Gravity.TOP,
            ),
        )

        setContentView(root)
    }

    private fun updateOverlay(extra: String? = null) {
        runOnUiThread {
            val mods = buildString {
                if (imeBridge.ctrlSticky) append("[Ctrl] ")
                if (imeBridge.altSticky) append("[Alt] ")
                if (imeBridge.metaSticky) append("[Win] ")
            }
            statusText.text = buildString {
                if (extra != null) appendLine(extra)
                appendLine("IME committed: ${imeBridge.committedText()} | preedit: ${imeBridge.preeditText()}")
                append("Mods: ${mods.ifEmpty { "none" }}")
            }
        }
    }

    override fun surfaceCreated(holder: SurfaceHolder) {
        running = true
        thread(name = "rustmote-surfaceview-spike") {
            runMediaCodecZeroCopySpike(holder.surface)
        }
    }

    override fun surfaceChanged(holder: SurfaceHolder, format: Int, width: Int, height: Int) = Unit

    override fun surfaceDestroyed(holder: SurfaceHolder) {
        running = false
    }

    /**
     * Proves zero-copy HW H.264 decode directly to SurfaceView (no CPU readback).
     * Encodes 120 synthetic 1080p60 frames on device HW encoder and feeds NALs into
     * HW decoder configured with `outputSurface = surface`.
     */
    private fun runMediaCodecZeroCopySpike(outputSurface: Surface) {
        val width = 1920
        val height = 1080
        val fps = 60
        val totalFrames = 120

        var encoder: MediaCodec? = null
        var decoder: MediaCodec? = null
        var inputSurface: Surface? = null
        try {
            val encFormat = MediaFormat.createVideoFormat(MediaFormat.MIMETYPE_VIDEO_AVC, width, height).apply {
                setInteger(MediaFormat.KEY_COLOR_FORMAT, MediaCodecInfo.CodecCapabilities.COLOR_FormatSurface)
                setInteger(MediaFormat.KEY_BIT_RATE, 8_000_000)
                setInteger(MediaFormat.KEY_FRAME_RATE, fps)
                setInteger(MediaFormat.KEY_I_FRAME_INTERVAL, 1)
            }
            encoder = MediaCodec.createEncoderByType(MediaFormat.MIMETYPE_VIDEO_AVC).apply {
                configure(encFormat, null, null, MediaCodec.CONFIGURE_FLAG_ENCODE)
                inputSurface = createInputSurface()
                start()
            }

            val decFormat = MediaFormat.createVideoFormat(MediaFormat.MIMETYPE_VIDEO_AVC, width, height)
            decoder = MediaCodec.createDecoderByType(MediaFormat.MIMETYPE_VIDEO_AVC).apply {
                // Direct SurfaceView zero-copy decode (no ImageReader/CPU copy).
                configure(decFormat, outputSurface, null, 0)
                start()
            }

            val encInfo = MediaCodec.BufferInfo()
            val decInfo = MediaCodec.BufferInfo()
            val decodeTimesUs = ArrayList<Long>(totalFrames)
            var rendered = 0
            val startNs = System.nanoTime()

            for (i in 0 until totalFrames) {
                if (!running) break
                val canvas = inputSurface!!.lockHardwareCanvas()
                canvas.drawColor(Color.rgb((i * 2) % 255, 64, 180))
                inputSurface!!.unlockCanvasAndPost(canvas)

                val outIdx = encoder.dequeueOutputBuffer(encInfo, 20_000)
                if (outIdx >= 0) {
                    val encodedBuf = encoder.getOutputBuffer(outIdx)
                    if (encodedBuf != null && encInfo.size > 0) {
                        val t0 = System.nanoTime()
                        val inIdx = decoder.dequeueInputBuffer(20_000)
                        if (inIdx >= 0) {
                            val decIn = decoder.getInputBuffer(inIdx)!!
                            decIn.clear()
                            decIn.put(encodedBuf)
                            decoder.queueInputBuffer(
                                inIdx,
                                0,
                                encInfo.size,
                                encInfo.presentationTimeUs,
                                encInfo.flags,
                            )
                        }
                        var decOut = decoder.dequeueOutputBuffer(decInfo, 20_000)
                        while (decOut >= 0) {
                            decoder.releaseOutputBuffer(decOut, true)
                            decodeTimesUs += (System.nanoTime() - t0) / 1_000L
                            rendered += 1
                            decOut = decoder.dequeueOutputBuffer(decInfo, 0)
                        }
                    }
                    encoder.releaseOutputBuffer(outIdx, false)
                }
            }

            val elapsedMs = (System.nanoTime() - startNs) / 1_000_000.0
            decodeTimesUs.sort()
            val p50 = if (decodeTimesUs.isNotEmpty()) decodeTimesUs[decodeTimesUs.size / 2] / 1000.0 else 0.0
            val p99 = if (decodeTimesUs.isNotEmpty()) decodeTimesUs[((decodeTimesUs.size - 1) * 0.99).roundToInt()] / 1000.0 else 0.0
            val summary = "SURFACEVIEW_SPIKE: enc=${encoder.name} dec=${decoder.name} rendered=$rendered/$totalFrames elapsed=${"%.1f".format(elapsedMs)}ms p50=${"%.2f".format(p50)}ms p99=${"%.2f".format(p99)}ms"
            Log.i(tag, summary)
            updateOverlay(summary)
        } catch (t: Throwable) {
            Log.e(tag, "SURFACEVIEW_SPIKE_ERROR: ${t.message}", t)
            updateOverlay("Error: ${t.message}")
        } finally {
            runCatching { encoder?.stop(); encoder?.release() }
            runCatching { decoder?.stop(); decoder?.release() }
            runCatching { inputSurface?.release() }
        }
    }
}
