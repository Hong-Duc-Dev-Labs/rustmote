package dev.rustmote.host

import android.content.Context
import android.os.Build
import android.os.Handler
import android.os.Looper
import android.view.WindowManager
import dev.rustmote.bridge.BridgeEvent
import dev.rustmote.bridge.InputEvent
import dev.rustmote.bridge.RustmoteBridge
import dev.rustmote.bridge.SessionKind
import dev.rustmote.bridge.RustmoteNative
import dev.rustmote.media.AudioState

/** Tracks foreground activities for Android 14+ background FGS launch checks. */
object AppVisibility {
    @Volatile
    private var resumed = 0

    fun onActivityResumed() {
        resumed += 1
    }

    fun onActivityPaused() {
        resumed = maxOf(0, resumed - 1)
    }

    fun isForeground(): Boolean = resumed > 0
}

/** Tracks whether a host session is currently connected (pure JVM-testable). */
object SessionGate {
    @Volatile
    var active = false
        private set

    fun onSession(kind: Int): Boolean {
        active = kind == SessionKind.CONNECTED
        return active
    }

    fun reset() {
        active = false
    }

    fun allowsInput(): Boolean = active
}

/**
 * In-process fan-out from the bridge pump to host services and UI (zero
 * exported receivers/IPC per Red-Team Finding #3).
 */
object HostEventBus : RustmoteBridge.Listener {
    private var attached = false

    @Volatile
    var accessibility: RustmoteAccessibilityService? = null

    @Volatile
    var ime: RustmoteImeService? = null

    @Volatile
    var captureSession = 0L
    val captureActive get() = captureSession != 0L

    @Volatile
    var pendingSession = 0L

    @Volatile
    var pendingCapture: BridgeEvent.CaptureRequest? = null

    /** Latest BitrateHint from the viewer; survives until capture starts or the session ends. */
    @Volatile
    var pendingBitrateKbps: Int = 0

    @Volatile
    var lastError: String = ""

    private var appContext: Context? = null
    private val mainHandler = Handler(Looper.getMainLooper())

    @Synchronized
    fun attach(context: Context) {
        if (attached) return
        appContext = context.applicationContext
        attached = true
    }

    override fun onBridgeEvent(event: BridgeEvent) {
        val context = appContext
        when (event) {
            is BridgeEvent.CaptureRequest -> {
                val state = AudioState(RustmoteNative.nativeAudioState())
                if (!state.host || state.id == 0L) return
                pendingSession = state.id
                pendingCapture = event
                ScreenCaptureService.onSelectMonitor(event)
                if (context != null) {
                    val launch = Runnable {
                        if (!captureActive && pendingSession == state.id && pendingCapture != null) {
                            if (AppVisibility.isForeground()) {
                                HostConsentActivity.launch(context)
                            } else {
                                HostRequestNotifier.notifyIncoming(context, event)
                            }
                        }
                    }
                    if (Looper.myLooper() == Looper.getMainLooper()) launch.run() else mainHandler.post(launch)
                }
            }
            is BridgeEvent.InputBatch -> {
                if (!SessionGate.allowsInput() || !captureActive ||
                    !AudioState(RustmoteNative.nativeAudioState()).ownsProjection(captureSession)) return
                val pointerEvents = event.events.filter { it !is InputEvent.Ime }
                if (pointerEvents.isNotEmpty()) accessibility?.onInputEvents(pointerEvents)
                val imeEvents = event.events.filterIsInstance<InputEvent.Ime>()
                if (imeEvents.isNotEmpty()) ime?.onImeEvents(imeEvents)
            }
            is BridgeEvent.Pli -> ScreenCaptureService.requestSyncFrame()
            is BridgeEvent.Bitrate -> {
                val kbps = CaptureGeometry.clampBitrate(event.targetKbps)
                pendingBitrateKbps = kbps
                ScreenCaptureService.setBitrate(kbps)
            }
            is BridgeEvent.Session -> {
                val connected = SessionGate.onSession(event.kind)
                if (connected) {
                    reportCurrentDisplay()
                } else {
                    captureSession = 0L
                    pendingSession = 0L
                    if (context != null) HostRequestNotifier.cancel(context)
                    pendingCapture = null
                    pendingBitrateKbps = 0
                    ScreenCaptureService.stopCapture()
                    val dropInput = Runnable {
                        accessibility?.onSessionDisconnected()
                        ime?.onSessionDisconnected()
                    }
                    if (Looper.myLooper() == Looper.getMainLooper()) dropInput.run() else mainHandler.post(dropInput)
                }
            }
            is BridgeEvent.Error -> {
                lastError = event.detail
            }
            else -> Unit
        }
    }

    /** Android host advertises its current panel so the PC viewer can send SelectMonitor. */
    private fun reportCurrentDisplay() {
        val context = appContext ?: return
        runCatching {
            val wm = context.getSystemService(WindowManager::class.java)
            val dm = context.resources.displayMetrics
            var width = maxOf(dm.widthPixels, 2)
            var height = maxOf(dm.heightPixels, 2)
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
                val bounds = wm?.maximumWindowMetrics?.bounds
                if (bounds != null && bounds.width() > 0 && bounds.height() > 0) {
                    width = bounds.width()
                    height = bounds.height()
                }
            }
            var rotationDeg = 0
            var refreshMhz = 60_000
            @Suppress("DEPRECATION")
            val display = wm?.defaultDisplay
            if (display != null) {
                rotationDeg = CaptureGeometry.rotationDegrees(display.rotation)
                refreshMhz = CaptureGeometry.refreshMhz(display.refreshRate)
            }
            RustmoteBridge.reportDisplay(
                width,
                height,
                CaptureGeometry.dpiScale(dm.densityDpi),
                refreshMhz,
                rotationDeg,
            )
        }
    }
}
