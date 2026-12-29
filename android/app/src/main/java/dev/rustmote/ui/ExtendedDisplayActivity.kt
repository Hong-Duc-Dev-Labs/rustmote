package dev.rustmote.ui

import android.app.Activity
import android.app.AlertDialog
import android.os.Build
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.os.SystemClock
import android.util.DisplayMetrics
import android.view.Gravity
import android.view.MotionEvent
import android.view.View
import android.view.ViewGroup
import android.view.WindowInsets
import android.view.WindowInsetsController
import android.view.WindowManager
import android.widget.Button
import android.widget.FrameLayout
import android.widget.HorizontalScrollView
import android.widget.LinearLayout
import android.widget.TextView
import dev.rustmote.bridge.BridgeEvent
import dev.rustmote.bridge.BridgeState
import dev.rustmote.bridge.PointerButton
import dev.rustmote.bridge.RustmoteBridge
import dev.rustmote.bridge.SessionKind
import dev.rustmote.bridge.TouchPhase
import dev.rustmote.media.DecoderConfig
import dev.rustmote.media.RemoteViewportSurface
import java.util.concurrent.atomic.AtomicInteger
import kotlin.math.abs
import kotlin.math.min
import kotlin.math.roundToInt

/**
 * Extended Secondary Display mode (Phase 7): borderless sticky-immersive
 * SurfaceView reusing the Phase 5 [RemoteViewportSurface], a floating
 * auto-hide pill toolbar (Direct Touch / Stylus / Trackpad / Display-Only,
 * resolution preset, rotation lock, disconnect) and 300 ms debounced
 * portrait↔landscape renegotiation with the Windows host.
 */
class ExtendedDisplayActivity : Activity(), RustmoteBridge.Listener {
    companion object {
        const val EXTRA_HOST_ENDPOINT_ID = "host_endpoint_id"
        private const val MATCH = ViewGroup.LayoutParams.MATCH_PARENT
        private const val WRAP = ViewGroup.LayoutParams.WRAP_CONTENT
        private const val TOOLBAR_AUTO_HIDE_MS = 3000L
    }

    private lateinit var hostEndpointId: String
    private val machine = ExtendedDisplayMachine()
    private val pillAutoHide = PillAutoHide(TOOLBAR_AUTO_HIDE_MS)
    private val handler = Handler(Looper.getMainLooper())

    private lateinit var root: FrameLayout
    private lateinit var viewport: RemoteViewportSurface
    private lateinit var cursorOverlay: CursorOverlayView
    private lateinit var statusText: TextView
    private lateinit var hudText: TextView
    private lateinit var pillButton: Button
    private lateinit var toolbar: LinearLayout
    private lateinit var toolbarScroll: HorizontalScrollView
    private lateinit var audioControls: AudioControls
    private lateinit var inputModeButton: Button
    private lateinit var presetButton: Button
    private lateinit var rotateButton: Button
    private lateinit var disconnectButton: Button

    private var streamMonitorId = 0
    private var latestTopology: BridgeEvent.Topology? = null
    private var disconnectHandled = false
    private var videoAspectW = 0
    private var videoAspectH = 0
    private val framesInWindow = AtomicInteger(0)
    private var windowStartNs = System.nanoTime()
    @Volatile
    private var lastDecodeMs = 0.0
    private val statsTicker = object : Runnable {
        override fun run() {
            if (isFinishing || isDestroyed) return
            updateHudText()
            handler.postDelayed(this, 1000L)
        }
    }
    private val pendingFlush = Runnable { flushDebouncedRequest() }
    private val autoHideTick = object : Runnable {
        override fun run() {
            val visible = pillAutoHide.tick(SystemClock.uptimeMillis())
            applyToolbarVisibility(visible)
            if (visible) handler.postDelayed(this, 100L)
        }
    }

    // Touch state for direct / stylus / trackpad modes.
    private var downX = 0f
    private var downY = 0f
    private var lastX = 0f
    private var lastY = 0f
    private var downTime = 0L
    private var directDown = false
    private var twoFinger = false
    private var twoLastAvgX = 0f
    private var twoLastAvgY = 0f
    private val trackpad = ViewerTouchMapper.TrackpadCursor()

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        hostEndpointId = intent?.getStringExtra(EXTRA_HOST_ENDPOINT_ID).orEmpty()
        if (hostEndpointId.isEmpty()) {
            finish()
            return
        }
        if (!RustmoteBridge.ensureInit(this)) {
            finish()
            return
        }
        window.addFlags(
            WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON or
                WindowManager.LayoutParams.FLAG_FULLSCREEN,
        )
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.P) {
            window.attributes = window.attributes.apply {
                layoutInDisplayCutoutMode =
                    WindowManager.LayoutParams.LAYOUT_IN_DISPLAY_CUTOUT_MODE_SHORT_EDGES
            }
        }
        hideSystemBars()
        buildUi()
        val width = metricsWidth()
        val height = metricsHeight()
        machine.onMetrics(width, height, metricsRefreshMhz(), metricsDensityDpi())
        machine.initializeOrientation(width, height)
        machine.beginConnect()
        root.addOnLayoutChangeListener { _, _, _, _, _, _, _, _, _ ->
            layoutViewportAspect()
            // After a rotation the old width is still cached during
            // onConfigurationChanged; this runs with the measured bounds.
            updateToolbarCap()
        }
        RustmoteBridge.addListener(this)
        RustmoteBridge.videoConfigConsumer = { config ->
            viewport.onVideoConfig(config.width, config.height, config.streamGen)
            runOnUiThread {
                if (config.width > 0) {
                    updateVideoAspect(config.width, config.height)
                    showStatus("Stream gen ${config.streamGen} · ${config.width}x${config.height}")
                }
            }
        }
        RustmoteBridge.videoConsumer = { packet ->
            viewport.submitAccessUnit(
                packet.bytes,
                packet.captureTsUs,
                DecoderConfig.mediaCodecFlags(packet.flags),
                packet.streamGen,
            )
        }
        showStatus("Connecting to PC host…")
        RustmoteBridge.connect(hostEndpointId)
    }

    override fun onWindowFocusChanged(hasFocus: Boolean) {
        super.onWindowFocusChanged(hasFocus)
        if (hasFocus) hideSystemBars()
    }

    override fun onResume() {
        super.onResume()
        if (::audioControls.isInitialized) audioControls.resume()
        handler.removeCallbacks(statsTicker)
        windowStartNs = System.nanoTime()
        framesInWindow.set(0)
        handler.postDelayed(statsTicker, 1000L)
    }

    override fun onRequestPermissionsResult(requestCode: Int, permissions: Array<out String>, grantResults: IntArray) {
        super.onRequestPermissionsResult(requestCode, permissions, grantResults)
        if (requestCode == AudioControls.REQUEST_MIC && ::audioControls.isInitialized) audioControls.permissionResult()
    }

    override fun onPause() {
        if (::audioControls.isInitialized) audioControls.pause()
        handler.removeCallbacks(statsTicker)
        super.onPause()
    }

    private fun hideSystemBars() {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            window.setDecorFitsSystemWindows(false)
            // `PhoneWindow.getInsetsController()` dereferences the decor view;
            // install it first, otherwise the first call in `onCreate` throws.
            val decor = window.decorView
            val apply: () -> Unit = {
                window.insetsController?.let { controller ->
                    controller.hide(WindowInsets.Type.systemBars())
                    controller.systemBarsBehavior =
                        WindowInsetsController.BEHAVIOR_SHOW_TRANSIENT_BARS_BY_SWIPE
                }
                Unit
            }
            if (window.insetsController != null) {
                apply()
            } else {
                decor.post { apply() }
            }
        } else {
            @Suppress("DEPRECATION")
            window.decorView.systemUiVisibility = (
                View.SYSTEM_UI_FLAG_IMMERSIVE_STICKY or
                    View.SYSTEM_UI_FLAG_FULLSCREEN or
                    View.SYSTEM_UI_FLAG_HIDE_NAVIGATION or
                    View.SYSTEM_UI_FLAG_LAYOUT_STABLE or
                    View.SYSTEM_UI_FLAG_LAYOUT_FULLSCREEN or
                    View.SYSTEM_UI_FLAG_LAYOUT_HIDE_NAVIGATION
                )
        }
    }

    private fun buildUi() {
        Studio.applyWindow(this)
        viewport = RemoteViewportSurface(this).apply {
            onRequestKeyframe = {
                val monitor = if (streamMonitorId != 0) streamMonitorId else machine.monitorId
                if (monitor != 0) RustmoteBridge.sendPli(monitor, 0)
            }
            onFrameRendered = { decodeMs ->
                lastDecodeMs = decodeMs
                framesInWindow.incrementAndGet()
            }
            setOnTouchListener { _, event -> handleTouch(event) }
        }
        cursorOverlay = CursorOverlayView(this)
        root = FrameLayout(this).apply { setBackgroundColor(Studio.STAGE) }
        root.addView(viewport, FrameLayout.LayoutParams(MATCH, MATCH))
        root.addView(cursorOverlay, FrameLayout.LayoutParams(MATCH, MATCH))

        statusText = TextView(this).apply {
            setTextColor(Studio.INK)
            textSize = 11f
            typeface = Studio.mono(this@ExtendedDisplayActivity, Studio.WEIGHT_SEMIBOLD)
            fontFeatureSettings = "tnum"
            maxLines = 2
            setPadding(dp(14), dp(8), dp(14), dp(8))
            background = Studio.rounded(this@ExtendedDisplayActivity, Studio.OVERLAY, 14f, Studio.EDGE, 1f)
            accessibilityLiveRegion = View.ACCESSIBILITY_LIVE_REGION_POLITE
        }
        hudText = TextView(this).apply {
            setTextColor(Studio.INK)
            textSize = 11f
            typeface = Studio.mono(this@ExtendedDisplayActivity, Studio.WEIGHT_SEMIBOLD)
            fontFeatureSettings = "tnum"
            letterSpacing = 0.02f
            text = "FPS — · DEC — ms · LINK"
            setPadding(dp(12), dp(6), dp(12), dp(6))
            background = Studio.rounded(this@ExtendedDisplayActivity, Studio.OVERLAY, 14f, Studio.EDGE, 1f)
        }
        root.addView(
            hudText,
            FrameLayout.LayoutParams(WRAP, WRAP, Gravity.BOTTOM or Gravity.START).apply {
                bottomMargin = dp(14)
                // Physical left margin: a relative marginStart would make
                // resolveLayoutDirection() overwrite the cutout insets later.
                leftMargin = dp(12)
            },
        )

        // Floating auto-hide pill toolbar: solid obsidian overlay with hairline.
        val toolbarPanel = Studio.rounded(this, Studio.OVERLAY, 14f, Studio.EDGE, 1f)

        inputModeButton = toolButton {
            machine.cycleInputMode()
            refreshToolbarLabels()
        }
        presetButton = toolButton {
            machine.cyclePreset()?.let { sendSpec(it) }
            refreshToolbarLabels()
        }
        rotateButton = toolButton {
            machine.toggleRotationLocked()
            refreshToolbarLabels()
        }
        disconnectButton = toolButton {
            gracefulDisconnect()
            finish()
        }
        audioControls = AudioControls(this, host = false)
        toolbar = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
            background = toolbarPanel
            setPadding(dp(8), dp(6), dp(8), dp(6))
            visibility = View.GONE
            addView(inputModeButton)
            addView(presetButton)
            addView(rotateButton)
            addView(audioControls)
            addView(disconnectButton)
        }

        pillButton = Button(this).apply {
            text = "☰"
            textSize = 16f
            isAllCaps = false
            minWidth = 0
            minimumWidth = 0
            minimumHeight = dp(40)
            stateListAnimator = null
            setPadding(dp(14), dp(6), dp(14), dp(6))
            setTextColor(Studio.INK)
            typeface = Studio.sans(this@ExtendedDisplayActivity, Studio.WEIGHT_SEMIBOLD)
            contentDescription = "Menu"
            background = Studio.rounded(this@ExtendedDisplayActivity, Studio.OVERLAY, 14f, Studio.EDGE_HI, 1f)
            setOnClickListener { toggleToolbar() }
        }

        // Status and controls share one row: previously both were pinned to
        // Gravity.TOP with a 10dp margin and drew on top of each other. The
        // status takes the free width (weight 1) while the controls keep their
        // intrinsic size, and the toolbar is capped + scrollable so the status
        // text and the corner pill always keep their space on a narrow phone.
        toolbarScroll = HorizontalScrollView(this@ExtendedDisplayActivity).apply {
            isHorizontalScrollBarEnabled = false
            addView(toolbar)
            layoutParams = LinearLayout.LayoutParams(toolbarWidthCap(), WRAP)
        }
        val topControls = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
            addView(toolbarScroll)
            addView(
                pillButton,
                LinearLayout.LayoutParams(WRAP, WRAP).apply { marginStart = dp(8) },
            )
        }
        val topRow = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
            addView(
                statusText,
                LinearLayout.LayoutParams(0, WRAP, 1f).apply { marginEnd = dp(8) },
            )
            addView(
                topControls,
                LinearLayout.LayoutParams(WRAP, WRAP),
            )
        }
        root.addView(
            topRow,
            FrameLayout.LayoutParams(MATCH, WRAP, Gravity.TOP or Gravity.START).apply {
                topMargin = dp(10)
                leftMargin = dp(10)
                rightMargin = dp(10)
            },
        )
        // Hard margins cannot clear a notch when the panel rotates, so the row
        // follows the display-cutout insets instead.
        root.setOnApplyWindowInsetsListener { _, insets ->
            val cutout = displayCutoutInsets(insets)
            val left = dp(10) + cutout[0]
            val right = dp(10) + cutout[2]
            val top = dp(10) + cutout[1]
            (topRow.layoutParams as? FrameLayout.LayoutParams)?.let { params ->
                // Raw left/right margins: cutout sides are physical, so RTL
                // must not swap which edge clears the notch. No marginStart or
                // marginEnd may be set anywhere, or resolveLayoutDirection()
                // would overwrite these values back to the relative ones.
                params.setMargins(left, top, right, params.bottomMargin)
                topRow.layoutParams = params
            }
            (hudText.layoutParams as? FrameLayout.LayoutParams)?.let { params ->
                params.setMargins(
                    dp(12) + cutout[0],
                    params.topMargin,
                    dp(12) + cutout[2],
                    dp(14) + cutout[3],
                )
                hudText.layoutParams = params
            }
            insets
        }

        setContentView(root)
        root.requestApplyInsets()
        refreshToolbarLabels()
        revealToolbar(showTools = false)
    }

    /** Widest the scrolling toolbar may get before it starts hiding the pill. */
    private fun toolbarWidthCap(): Int {
        // Prefer the window's own width (split-screen/multi-window), falling
        // back to the physical panel before the first layout pass.
        val width = if (::root.isInitialized && root.width > 0) root.width else metricsWidth()
        return min(dp(360), (width - dp(200)).coerceAtLeast(dp(150)))
    }

    private fun updateToolbarCap() {
        if (!::toolbarScroll.isInitialized) return
        val cap = toolbarWidthCap()
        val params = toolbarScroll.layoutParams ?: return
        if (params.width != cap) {
            params.width = cap
            toolbarScroll.layoutParams = params
        }
    }

    /** Left/top/right/bottom safe insets of the display cutout, all eras. */
    private fun displayCutoutInsets(insets: WindowInsets): IntArray =
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            val cutout = insets.getInsets(WindowInsets.Type.displayCutout())
            intArrayOf(cutout.left, cutout.top, cutout.right, cutout.bottom)
        } else if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.P) {
            val cutout = insets.displayCutout
            if (cutout == null) {
                intArrayOf(0, 0, 0, 0)
            } else {
                intArrayOf(cutout.safeInsetLeft, cutout.safeInsetTop, cutout.safeInsetRight, cutout.safeInsetBottom)
            }
        } else {
            intArrayOf(0, 0, 0, 0)
        }

    private fun toolButton(onClick: () -> Unit): Button = Button(this).apply {
        textSize = 12f
        isAllCaps = false
        minWidth = 0
        minimumWidth = 0
        minimumHeight = dp(36)
        stateListAnimator = null
        setTextColor(Studio.INK)
        typeface = Studio.sans(this@ExtendedDisplayActivity, Studio.WEIGHT_SEMIBOLD)
        fontFeatureSettings = "tnum"
        background = Studio.rippled(this@ExtendedDisplayActivity, Studio.CTL, 9f)
        setPadding(dp(12), dp(4), dp(12), dp(4))
        setOnClickListener { onClick() }
    }

    private fun updateHudText() {
        if (!::hudText.isInitialized) return
        val now = System.nanoTime()
        val elapsedNs = now - windowStartNs
        if (elapsedNs < 500_000_000L) return
        val frames = framesInWindow.getAndSet(0)
        val fps = frames * 1_000_000_000.0 / elapsedNs
        windowStartNs = now
        hudText.text = if (videoAspectW > 0 && videoAspectH > 0) {
            "FPS %.0f · DEC %.1f ms · %dx%d".format(fps, lastDecodeMs, videoAspectW, videoAspectH)
        } else {
            "FPS %.0f · DEC %.1f ms · LINK".format(fps, lastDecodeMs)
        }
    }

    private fun dp(value: Int): Int = (value * resources.displayMetrics.density).roundToInt()

    private fun metricsWidth(): Int {
        val dm = DisplayMetrics()
        @Suppress("DEPRECATION")
        windowManager.defaultDisplay.getRealMetrics(dm)
        return dm.widthPixels
    }

    private fun metricsHeight(): Int {
        val dm = DisplayMetrics()
        @Suppress("DEPRECATION")
        windowManager.defaultDisplay.getRealMetrics(dm)
        return dm.heightPixels
    }

    private fun metricsRefreshMhz(): Int {
        @Suppress("DEPRECATION")
        val hz = windowManager.defaultDisplay.refreshRate
        return (hz * 1000f).roundToInt().coerceIn(30_000, 240_000)
    }

    private fun metricsDensityDpi(): Int = resources.displayMetrics.densityDpi

    private fun refreshToolbarLabels() {
        inputModeButton.text = machine.inputMode.label
        val preset = machine.presets.getOrNull(machine.presetIndex)
        presetButton.text = if (preset != null) {
            "${preset.label} ${if (ExtendedDisplayPresets.isPortrait(machine.orientation)) preset.height else preset.width}x${if (ExtendedDisplayPresets.isPortrait(machine.orientation)) preset.width else preset.height}"
        } else {
            "Preset"
        }
        rotateButton.text = if (machine.rotationLocked) "Rotate: Locked" else "Rotate: Auto"
        disconnectButton.text = "Disconnect"
    }

    private fun revealToolbar(showTools: Boolean) {
        pillAutoHide.show(SystemClock.uptimeMillis())
        if (showTools) toolbar.visibility = View.VISIBLE
        applyToolbarVisibility(true)
        handler.removeCallbacks(autoHideTick)
        handler.postDelayed(autoHideTick, 100L)
    }

    private fun toggleToolbar() {
        if (toolbar.visibility == View.VISIBLE) {
            toolbar.visibility = View.GONE
            // Collapse the scroll container in the same frame; otherwise its
            // reserved width keeps squeezing the status text until the timer.
            // `true` keeps the pill's alpha steady (the toolbar itself is GONE).
            applyToolbarVisibility(true)
            pillAutoHide.touch(SystemClock.uptimeMillis())
        } else {
            revealToolbar(showTools = true)
        }
    }

    private fun applyToolbarVisibility(visible: Boolean) {
        // Keep the small corner pill reachable at all times (dimmed when the
        // toolbar auto-hides) so users are never locked out of input mode,
        // preset, rotation-lock or Disconnect, including in Display-Only mode.
        pillButton.visibility = View.VISIBLE
        pillButton.alpha = if (visible) 0.95f else 0.35f
        toolbar.visibility = if (visible && toolbar.visibility == View.VISIBLE) View.VISIBLE else View.GONE
        if (!visible) toolbar.visibility = View.GONE
        // The scroll container collapses with the toolbar; otherwise its
        // reserved width would keep squeezing the status text while hidden.
        if (::toolbarScroll.isInitialized) {
            toolbarScroll.visibility =
                if (toolbar.visibility == View.VISIBLE) View.VISIBLE else View.GONE
        }
    }

    private fun showStatus(message: String) {
        statusText.text = message
    }

    private fun updateVideoAspect(width: Int, height: Int) {
        if (width <= 0 || height <= 0) return
        videoAspectW = width
        videoAspectH = height
        layoutViewportAspect()
    }

    /** Letterbox/pillarbox the video surface (and cursor overlay) instead of
     * stretching it to the full panel. Touch normalization uses the same surface. */
    private fun layoutViewportAspect() {
        if (!::root.isInitialized || root.width <= 0 || root.height <= 0) return
        if (videoAspectW <= 0 || videoAspectH <= 0) return
        val (fittedW, fittedH) = ExtendedDisplayPresets.fitAspect(
            root.width,
            root.height,
            videoAspectW,
            videoAspectH,
        )
        val targetGravity = Gravity.CENTER
        val viewportParams = viewport.layoutParams as? FrameLayout.LayoutParams
        if (viewportParams == null || ExtendedDisplayPresets.layoutNeedsUpdate(
                viewportParams.width,
                viewportParams.height,
                viewportParams.gravity,
                fittedW,
                fittedH,
                targetGravity,
            )
        ) {
            viewport.layoutParams = FrameLayout.LayoutParams(fittedW, fittedH, targetGravity)
        }
        val cursorParams = cursorOverlay.layoutParams as? FrameLayout.LayoutParams
        if (cursorParams == null || ExtendedDisplayPresets.layoutNeedsUpdate(
                cursorParams.width,
                cursorParams.height,
                cursorParams.gravity,
                fittedW,
                fittedH,
                targetGravity,
            )
        ) {
            cursorOverlay.layoutParams = FrameLayout.LayoutParams(fittedW, fittedH, targetGravity)
        }
    }

    private fun sendSpec(spec: VirtualDisplayRequestSpec) {
        val sent = RustmoteBridge.sendVirtualDisplayRequest(
            spec.width,
            spec.height,
            spec.refreshMhz,
            spec.dpiScale,
            spec.orientation,
        )
        if (sent) {
            showStatus(
                "Requesting ${spec.width}x${spec.height} @ ${spec.refreshMhz / 1000} Hz " +
                    "(${spec.dpiScale}x DPI)",
            )
        } else {
            showStatus("Request failed: no active session")
        }
        refreshToolbarLabels()
    }

    private fun scheduleDebouncedFlush() {
        handler.removeCallbacks(pendingFlush)
        val deadline = machine.pendingDeadline() ?: return
        val delay = (deadline - SystemClock.uptimeMillis()).coerceAtLeast(0L)
        handler.postDelayed(pendingFlush, delay)
    }

    private fun flushDebouncedRequest() {
        val spec = machine.flushRequest(SystemClock.uptimeMillis()) ?: return
        sendSpec(spec)
    }

    private fun showGuidedSetupDialog() {
        if (isFinishing) return
        AlertDialog.Builder(this)
            .setTitle("Extended Display driver missing")
            .setMessage(
                "The Windows host does not advertise Extended Display " +
                    "(optional SudoVDA virtual display driver is not installed).\n\n" +
                    "On the PC: open Rustmote → Host mode → Install SudoVDA…, run the " +
                    "installer once (Windows asks for Admin/UAC), then reconnect from the phone.\n\n" +
                    "Normal remote desktop still works without it.",
            )
            .setPositiveButton("OK") { dialog, _ -> dialog.dismiss() }
            .setNegativeButton("Disconnect") { _, _ -> gracefulDisconnect(); finish() }
            .show()
    }

    override fun onBridgeEvent(event: BridgeEvent) {
        runOnUiThread { handleEvent(event) }
    }

    private fun handleEvent(event: BridgeEvent) {
        if (isFinishing) return
        when (event) {
            is BridgeEvent.HostCapabilities -> {
                if (!machine.onHostCaps(event.bits)) {
                    showStatus("PC host has no Extended Display driver")
                    showGuidedSetupDialog()
                } else {
                    showStatus("Host supports Extended Display; negotiating mode…")
                    sendSpec(machine.currentSpec())
                }
            }
            is BridgeEvent.VirtualDisplayAck -> {
                machine.onAck(
                    event.monitorId,
                    event.actualWidth,
                    event.actualHeight,
                    event.actualRefreshMhz,
                    event.error,
                )
                if (event.error != null) {
                    streamMonitorId = 0
                    showStatus("Virtual display rejected: ${event.error}")
                } else {
                    updateVideoAspect(event.actualWidth, event.actualHeight)
                    showStatus(
                        "Virtual display ready: ${event.actualWidth}x${event.actualHeight} " +
                            "@ ${event.actualRefreshMhz / 1000} Hz",
                    )
                    maybeSelectVirtualMonitor()
                }
                refreshToolbarLabels()
            }
            is BridgeEvent.Topology -> {
                latestTopology = event
                maybeSelectVirtualMonitor()
            }
            is BridgeEvent.Session -> {
                if (event.kind == SessionKind.CONNECTED) {
                    // HostCapabilities arrives right after the handshake.
                } else {
                    streamMonitorId = 0
                    latestTopology = null
                    machine.onDisconnected()
                    showStatus("Disconnected from PC host")
                    cursorOverlay.hideCursor()
                }
            }
            is BridgeEvent.State -> {
                when (event.state) {
                    BridgeState.CONNECTING -> showStatus("Connecting…")
                    BridgeState.CONNECTED -> showStatus("Connected; waiting for host capabilities…")
                    BridgeState.DISCONNECTED -> showStatus("Disconnected")
                    BridgeState.ERROR -> showStatus("Error: ${event.detail}")
                    else -> Unit
                }
            }
            is BridgeEvent.CursorPos -> cursorOverlay.update(event.xNorm, event.yNorm)
            is BridgeEvent.VideoConfig -> {
                if (event.width > 0) {
                    showStatus("Streaming ${event.width}x${event.height} · gen ${event.streamGen}")
                }
            }
            is BridgeEvent.Error -> showStatus("Error: ${event.detail}")
            else -> Unit
        }
    }

    /** Only subscribe to the virtual monitor acknowledged for this client.
     * Never fall back to capturing the PC's physical primary display. */
    private fun maybeSelectVirtualMonitor() {
        val topology = latestTopology ?: return
        val targetId = machine.monitorId
        if (targetId == 0) return
        val virtual = topology.monitors.firstOrNull { it.monitorId == targetId && it.isVirtual }
            ?: return
        streamMonitorId = virtual.monitorId
        val fps = (machine.currentSpec().refreshMhz / 1000).coerceIn(30, 120)
        RustmoteBridge.sendSelectMonitor(
            virtual.monitorId,
            virtual.width,
            virtual.height,
            fps,
        )
        updateVideoAspect(virtual.width, virtual.height)
        showStatus(
            "Extended monitor ${virtual.monitorId}: ${virtual.width}x${virtual.height}",
        )
    }

    override fun onConfigurationChanged(newConfig: android.content.res.Configuration) {
        super.onConfigurationChanged(newConfig)
        val width = metricsWidth()
        val height = metricsHeight()
        val orientation = when (newConfig.orientation) {
            android.content.res.Configuration.ORIENTATION_PORTRAIT ->
                ExtendedDisplayPresets.ORIENTATION_PORTRAIT
            android.content.res.Configuration.ORIENTATION_LANDSCAPE ->
                ExtendedDisplayPresets.ORIENTATION_LANDSCAPE
            else -> ExtendedDisplayPresets.orientationFor(width, height)
        }
        machine.onMetrics(width, height, metricsRefreshMhz(), metricsDensityDpi())
        if (machine.onOrientation(width, height, orientation, SystemClock.uptimeMillis())) {
            showStatus("Rotating virtual display…")
            scheduleDebouncedFlush()
        }
        refreshToolbarLabels()
        updateToolbarCap()
        layoutViewportAspect()
    }

    private fun gracefulDisconnect() {
        if (disconnectHandled) return
        disconnectHandled = true
        handler.removeCallbacks(pendingFlush)
        handler.removeCallbacks(autoHideTick)
        RustmoteBridge.disconnectGracefully()
    }

    override fun onDestroy() {
        if (::audioControls.isInitialized) audioControls.pause()
        handler.removeCallbacksAndMessages(null)
        RustmoteBridge.removeListener(this)
        if (::viewport.isInitialized) {
            RustmoteBridge.videoConsumer = null
            RustmoteBridge.videoConfigConsumer = null
            gracefulDisconnect()
            viewport.releaseDecoder()
        }
        super.onDestroy()
    }

    private fun sendTouch(id: Int, phase: Int, u: Float, v: Float) {
        val monitor = if (streamMonitorId != 0) streamMonitorId else machine.monitorId
        if (monitor == 0) return
        RustmoteBridge.sendInput {
            it.touch(id, phase, monitor, u, v)
        }
    }

    private fun handleTouch(event: MotionEvent): Boolean {
        val mode = machine.inputMode
        val width = viewport.width.coerceAtLeast(1)
        val height = viewport.height.coerceAtLeast(1)
        if (mode == ExtendedInputMode.DISPLAY_ONLY) return false
        if (mode == ExtendedInputMode.STYLUS) {
            val (u, v) = ViewerTouchMapper.normalize(event.x, event.y, width, height)
            when (event.actionMasked) {
                MotionEvent.ACTION_DOWN -> {
                    pillAutoHide.touch(SystemClock.uptimeMillis())
                    sendTouch(event.getPointerId(0), TouchPhase.DOWN, u, v)
                }
                MotionEvent.ACTION_MOVE -> sendTouch(event.getPointerId(0), TouchPhase.MOVE, u, v)
                MotionEvent.ACTION_UP -> sendTouch(event.getPointerId(0), TouchPhase.UP, u, v)
                MotionEvent.ACTION_CANCEL -> sendTouch(event.getPointerId(0), TouchPhase.CANCEL, u, v)
            }
            return true
        }
        val monitor = if (streamMonitorId != 0) streamMonitorId else machine.monitorId
        if (monitor == 0) return true
        when (event.actionMasked) {
            MotionEvent.ACTION_DOWN -> {
                downX = event.x
                downY = event.y
                lastX = event.x
                lastY = event.y
                downTime = SystemClock.uptimeMillis()
                twoFinger = false
                pillAutoHide.touch(SystemClock.uptimeMillis())
                val (u, v) = ViewerTouchMapper.normalize(event.x, event.y, width, height)
                if (mode == ExtendedInputMode.DIRECT) {
                    RustmoteBridge.sendInput {
                        it.pointerMove(monitor, u, v)
                        it.pointerButton(PointerButton.LEFT, true)
                    }
                    directDown = true
                } else {
                    trackpad.set(u, v)
                }
            }
            MotionEvent.ACTION_POINTER_DOWN -> {
                if (event.pointerCount >= 2) {
                    if (directDown) {
                        RustmoteBridge.sendInput { it.pointerButton(PointerButton.LEFT, false) }
                        directDown = false
                    }
                    twoFinger = true
                    twoLastAvgX = (event.getX(0) + event.getX(1)) / 2f
                    twoLastAvgY = (event.getY(0) + event.getY(1)) / 2f
                }
            }
            MotionEvent.ACTION_MOVE -> {
                if (twoFinger && event.pointerCount >= 2) {
                    val avgX = (event.getX(0) + event.getX(1)) / 2f
                    val avgY = (event.getY(0) + event.getY(1)) / 2f
                    val dx = avgX - twoLastAvgX
                    val dy = avgY - twoLastAvgY
                    twoLastAvgX = avgX
                    twoLastAvgY = avgY
                    if (abs(dx) > 0.5f || abs(dy) > 0.5f) {
                        RustmoteBridge.sendInput {
                            it.scroll((dx * 0.05f).coerceIn(-4f, 4f), (dy * 0.05f).coerceIn(-4f, 4f))
                        }
                    }
                } else if (!twoFinger) {
                    val (u, v) = ViewerTouchMapper.normalize(event.x, event.y, width, height)
                    if (mode == ExtendedInputMode.DIRECT) {
                        RustmoteBridge.sendInput { it.pointerMove(monitor, u, v) }
                    } else {
                        val (tu, tv) = trackpad.moveBy(
                            event.x - lastX,
                            event.y - lastY,
                            width,
                            height,
                        )
                        RustmoteBridge.sendInput { it.pointerMove(monitor, tu, tv) }
                    }
                    lastX = event.x
                    lastY = event.y
                }
            }
            MotionEvent.ACTION_POINTER_UP -> {
                if (twoFinger && event.pointerCount <= 2) {
                    twoFinger = false
                    lastX = event.x
                    lastY = event.y
                }
            }
            MotionEvent.ACTION_UP -> {
                if (twoFinger) {
                    twoFinger = false
                } else if (mode == ExtendedInputMode.DIRECT) {
                    if (directDown) {
                        val (u, v) = ViewerTouchMapper.normalize(event.x, event.y, width, height)
                        RustmoteBridge.sendInput {
                            it.pointerMove(monitor, u, v)
                            it.pointerButton(PointerButton.LEFT, false)
                        }
                        directDown = false
                    }
                } else {
                    val duration = SystemClock.uptimeMillis() - downTime
                    if (ViewerTouchMapper.isTap(duration, event.x - downX, event.y - downY)) {
                        RustmoteBridge.sendInput {
                            it.pointerMove(monitor, trackpad.u, trackpad.v)
                            it.pointerButton(PointerButton.LEFT, true)
                            it.pointerButton(PointerButton.LEFT, false)
                        }
                    }
                }
            }
            MotionEvent.ACTION_CANCEL -> {
                if (directDown) {
                    RustmoteBridge.sendInput { it.pointerButton(PointerButton.LEFT, false) }
                    directDown = false
                }
                twoFinger = false
            }
        }
        return true
    }
}
