package dev.rustmote.media

import android.content.Context
import android.util.AttributeSet
import android.view.SurfaceHolder
import android.view.SurfaceView

/**
 * Reusable zero-copy H.264 viewport: `SurfaceView` + [HardwareDecoder].
 * Shared by the Phase 5 Android viewer and the Phase 7 Extended Display
 * activity so decoder logic exists exactly once (Red-Team Finding #10).
 */
open class RemoteViewportSurface @JvmOverloads constructor(
    context: Context,
    attrs: AttributeSet? = null,
) : SurfaceView(context, attrs), SurfaceHolder.Callback {

    protected var decoder: HardwareDecoder? = null
        private set

    var onRequestKeyframe: (() -> Unit)? = null
    var onFrameRendered: ((Double) -> Unit)? = null
    var onDecoderError: ((String) -> Unit)? = null

    private var pendingWidth = 0
    private var pendingHeight = 0
    private var pendingGen = -1

    init {
        holder.addCallback(this)
        keepScreenOn = true
    }

    override fun surfaceCreated(holder: SurfaceHolder) {
        val created = HardwareDecoder(
            onRequestKeyframe = { onRequestKeyframe?.invoke() },
            onFrameRendered = { onFrameRendered?.invoke(it) },
        )
        decoder = created
        created.start(holder.surface)
        if (pendingWidth > 0 && pendingHeight > 0) {
            created.configure(pendingWidth, pendingHeight, pendingGen)
        } else if (pendingGen >= 0) {
            created.reset(pendingGen)
        }
    }

    override fun surfaceChanged(holder: SurfaceHolder, format: Int, width: Int, height: Int) = Unit

    override fun surfaceDestroyed(holder: SurfaceHolder) {
        decoder?.stop()
        decoder = null
    }

    /** Called from `BridgeEvent.VideoConfig`; `width == 0` flushes on epoch change. */
    fun onVideoConfig(width: Int, height: Int, streamGen: Int) {
        pendingWidth = width
        pendingHeight = height
        pendingGen = streamGen
        val active = decoder ?: return
        if (width > 0 && height > 0) {
            active.configure(width, height, streamGen)
        } else {
            active.reset(streamGen)
        }
    }

    fun submitAccessUnit(data: ByteArray, ptsUs: Long, flags: Int) {
        decoder?.submit(data, ptsUs, flags)
    }

    fun releaseDecoder() {
        decoder?.stop()
        decoder = null
    }
}
