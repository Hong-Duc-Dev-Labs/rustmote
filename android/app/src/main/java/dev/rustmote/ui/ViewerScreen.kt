package dev.rustmote.ui

import android.content.Context
import android.graphics.Color
import android.os.Build
import android.os.SystemClock
import android.text.InputType
import android.view.Gravity
import android.view.HapticFeedbackConstants
import android.view.KeyEvent
import android.view.MotionEvent
import android.view.View
import android.view.ViewGroup
import android.view.inputmethod.BaseInputConnection
import android.view.inputmethod.EditorInfo
import android.view.inputmethod.InputConnection
import android.view.inputmethod.InputMethodManager
import android.text.TextUtils
import android.widget.Button
import android.widget.FrameLayout
import android.widget.ImageButton
import android.widget.ImageView
import android.widget.LinearLayout
import android.widget.TextView
import dev.rustmote.android.R
import kotlin.math.roundToInt
import dev.rustmote.android.AndroidImeBridge
import dev.rustmote.android.AndroidRemoteEvent
import dev.rustmote.bridge.BridgeEvent
import dev.rustmote.bridge.BridgeState
import dev.rustmote.bridge.HidUsage
import dev.rustmote.bridge.ImeOp
import dev.rustmote.bridge.MonitorInfo
import dev.rustmote.bridge.PointerButton
import dev.rustmote.bridge.RustmoteBridge
import dev.rustmote.bridge.SessionKind
import dev.rustmote.media.DecoderConfig
import dev.rustmote.media.RemoteViewportSurface
import java.util.concurrent.atomic.AtomicInteger
import kotlin.math.abs
import kotlin.math.hypot

/** `RemoteViewportSurface` with soft-keyboard `InputConnection` capture. */
class ViewerViewportSurface(
    context: Context,
    private val imeBridge: AndroidImeBridge,
) : RemoteViewportSurface(context) {
    var onImeDirty: (() -> Unit)? = null

    init {
        isFocusable = true
        isFocusableInTouchMode = true
    }

    override fun onCheckIsTextEditor(): Boolean = true

    override fun onCreateInputConnection(outAttrs: EditorInfo): InputConnection {
        outAttrs.inputType = InputType.TYPE_CLASS_TEXT or
            InputType.TYPE_TEXT_FLAG_NO_SUGGESTIONS or
            InputType.TYPE_TEXT_FLAG_MULTI_LINE
        outAttrs.imeOptions = EditorInfo.IME_FLAG_NO_EXTRACT_UI
        return object : BaseInputConnection(this, true) {
            override fun setComposingText(text: CharSequence, newCursorPosition: Int): Boolean {
                imeBridge.onSetComposingText(text)
                onImeDirty?.invoke()
                return true
            }

            override fun commitText(text: CharSequence, newCursorPosition: Int): Boolean {
                imeBridge.onCommitText(text)
                onImeDirty?.invoke()
                return true
            }

            override fun deleteSurroundingText(beforeLength: Int, afterLength: Int): Boolean {
                imeBridge.onDeleteSurroundingText(beforeLength)
                onImeDirty?.invoke()
                return true
            }

            override fun sendKeyEvent(event: KeyEvent): Boolean {
                return when (val mapped = ViewerImeMapper.forKeyEvent(event.keyCode, event.action)) {
                    is ViewerImeMapper.Action.Delete -> {
                        imeBridge.onDeleteSurroundingText(1)
                        onImeDirty?.invoke()
                        true
                    }
                    is ViewerImeMapper.Action.EditorAction -> {
                        imeBridge.onEditorAction(mapped.imeAction)
                        onImeDirty?.invoke()
                        true
                    }
                    ViewerImeMapper.Action.None -> false
                }
            }

            override fun performEditorAction(action: Int): Boolean {
                imeBridge.onEditorAction(ViewerImeMapper.forEditorAction(action))
                onImeDirty?.invoke()
                return true
            }
        }
    }
}

/**
 * Android Viewer screen (Android -> Windows): zero-copy SurfaceView decode,
 * hardware cursor overlay, monitor switcher, direct/trackpad input modes,
 * modifier toolbar and Vietnamese soft-keyboard capture.
 */
class ViewerScreen(
    private val activity: MainActivity,
    private val hostEndpointId: String,
) {
    private enum class InputMode { DIRECT, TRACKPAD }

    val root: FrameLayout
    private val videoFrame = FrameLayout(activity)
    private val viewport: ViewerViewportSurface
    private val cursorOverlay = CursorOverlayView(activity)
    private val statusText = TextView(activity)
    private val statusDot = View(activity)

    /** Icon-only on the phone: 48dp buttons keep the status line readable. */
    val audioControls = AudioControls(activity, host = false, iconsOnly = true)
    val transferPanel = TransfersPanel(
        activity,
        overlay = true,
        showHeader = false,
        hideWhenEmpty = true,
    )
    private val monitorPill = Button(activity)
    private var topDock: View? = null
    private var bottomBar: View? = null

    /** Video width / height from the last VideoConfig; 0 until the stream sends one. */
    @Volatile
    private var videoAspect = 0f
    private val modeButton = ImageButton(activity)
    private val rawButton = Button(activity)
    private val ctrlButton = Button(activity)
    private val altButton = Button(activity)
    private val winButton = Button(activity)
    private val qualityButton = ImageButton(activity)
    private val moreButton = ImageButton(activity)
    private val imeBridge = AndroidImeBridge()

    private var monitors: List<MonitorInfo> = emptyList()
    private var activeMonitorId = 1
    private var hasMonitorSelection = false
    private var inputMode = InputMode.DIRECT
    private var rawScancode = false
    private var quality = StreamQuality.FULL
    private var zoom = 1f
    private var shown = false
    private var connected = false
    private var leaving = false
    private val reconnectPolicy = ReconnectPolicy()
    private var reconnectRunnable: Runnable? = null
    private val framesInWindow = AtomicInteger(0)
    private var windowStartNs = System.nanoTime()

    @Volatile
    private var lastDecodeMs = 0.0

    // Touch state.
    private var downX = 0f
    private var downY = 0f
    private var downTime = 0L
    private var lastX = 0f
    private var lastY = 0f
    private var directDown = false
    private var twoFinger = false
    private var twoStartTime = 0L
    private var twoStartAvgX = 0f
    private var twoStartAvgY = 0f
    private var twoLastAvgX = 0f
    private var twoLastAvgY = 0f
    private var twoStartDistance = 0f
    private var twoMoved = false
    private val trackpad = ViewerTouchMapper.TrackpadCursor()
    private val statsTicker = object : Runnable {
        override fun run() {
            if (!shown) return
            maybeUpdateStats()
            updateVideoLayout()
            root.postDelayed(this, 1000L)
        }
    }

    init {
        viewport = ViewerViewportSurface(activity, imeBridge)
        viewport.onRequestKeyframe = { RustmoteBridge.sendPli(activeMonitorId, 0) }
        viewport.onFrameRendered = { decodeMs ->
            lastDecodeMs = decodeMs
            framesInWindow.incrementAndGet()
        }
        viewport.onImeDirty = { drainIme() }

        Studio.applyWindow(activity)
        root = FrameLayout(activity).apply { setBackgroundColor(Color.BLACK) }
        videoFrame.addView(viewport, FrameLayout.LayoutParams(MATCH, MATCH))
        videoFrame.addView(cursorOverlay, FrameLayout.LayoutParams(MATCH, MATCH))
        root.addView(videoFrame, FrameLayout.LayoutParams(MATCH, MATCH))

        // Floating HUD status pill.
        statusText.apply {
            setTextColor(Studio.INK)
            textSize = 11f
            typeface = Studio.mono(activity, Studio.WEIGHT_SEMIBOLD)
            fontFeatureSettings = "tnum"
            maxLines = 1
            ellipsize = TextUtils.TruncateAt.END
            text = "Connecting to $hostEndpointId…"
            // Connection, clipboard and error transitions are announced once,
            // politely, so TalkBack never interrupts an active session.
            accessibilityLiveRegion = View.ACCESSIBILITY_LIVE_REGION_POLITE
        }
        monitorPill.apply {
            text = "1/1"
            textSize = 11f
            isAllCaps = false
            gravity = Gravity.CENTER
            minWidth = 0
            minimumWidth = 0
            minimumHeight = Studio.dp(activity, 48)
            stateListAnimator = null
            setPadding(Studio.dp(activity, 10), 0, Studio.dp(activity, 12), 0)
            Studio.applyLeadingIcon(activity, this, R.drawable.ic_k_monitor, Studio.INK)
            setTextColor(Studio.INK)
            typeface = Studio.mono(activity, Studio.WEIGHT_SEMIBOLD)
            fontFeatureSettings = "tnum"
            background = Studio.rippled(activity, Studio.CTL, 999f)
            contentDescription = "Switch monitor"
            setOnClickListener { hapticTap(monitorPill); cycleMonitor() }
        }
        val homeButton = iconButton(R.drawable.ic_k_home, "Disconnect and go home") {
            activity.leaveViewer()
        }
        val sendButton = iconButton(R.drawable.ic_k_send, "Send file") {
            activity.pickFileForTransfer()
        }
        // Two compact rows (actions, then a one-line status): the phone keeps
        // its action bar readable without letting the status text wrap away,
        // and the video keeps the rest of the screen.
        val actionRow = LinearLayout(activity).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
        }
        actionRow.addView(homeButton)
        actionRow.addView(
            monitorPill,
            LinearLayout.LayoutParams(WRAP, Studio.dp(activity, 48)).apply {
                marginEnd = Studio.dp(activity, 4)
            },
        )
        actionRow.addView(audioControls)
        actionRow.addView(View(activity), LinearLayout.LayoutParams(0, 1, 1f))
        actionRow.addView(sendButton)

        statusDot.background = Studio.rounded(activity, Studio.MUTE, 4f)
        statusDot.layoutParams = LinearLayout.LayoutParams(Studio.dp(activity, 8), Studio.dp(activity, 8)).apply {
            marginEnd = Studio.dp(activity, 8)
        }
        val statusRow = LinearLayout(activity).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
            setPadding(Studio.dp(activity, 8), 0, Studio.dp(activity, 8), Studio.dp(activity, 2))
        }
        statusRow.addView(statusDot)
        statusRow.addView(statusText, LinearLayout.LayoutParams(0, WRAP, 1f))

        val topBar = LinearLayout(activity).apply {
            orientation = LinearLayout.VERTICAL
            background = Studio.rounded(activity, Studio.OVERLAY, 14f, Studio.EDGE, 1f)
            setPadding(Studio.dp(activity, 6), Studio.dp(activity, 6), Studio.dp(activity, 6), Studio.dp(activity, 6))
            // Consume touches so a tap on the bar never reaches the video
            // below and remote-clicks the PC.
            isClickable = true
        }
        topBar.addView(actionRow, LinearLayout.LayoutParams(MATCH, WRAP))
        topBar.addView(statusRow, LinearLayout.LayoutParams(MATCH, WRAP))

        // A real vertical stack: the bar and the transfer panel size
        // themselves, so no hardcoded offset can overlap them at any font scale.
        val dock = LinearLayout(activity).apply {
            orientation = LinearLayout.VERTICAL
        }
        dock.addView(topBar)
        dock.addView(
            transferPanel,
            LinearLayout.LayoutParams(MATCH, WRAP).apply {
                topMargin = Studio.dp(activity, 6)
            },
        )
        dock.addOnLayoutChangeListener { _, _, _, _, _, _, _, _, _ -> updateVideoLayout() }
        topDock = dock
        root.addView(
            dock,
            FrameLayout.LayoutParams(MATCH, WRAP, Gravity.TOP).apply {
                marginStart = Studio.dp(activity, 10)
                marginEnd = Studio.dp(activity, 10)
                topMargin = Studio.dp(activity, 8)
            },
        )

        styleIconToolButton(modeButton)
        styleIconToolButton(qualityButton)
        styleIconToolButton(moreButton)
        styleToolButton(ctrlButton)
        styleToolButton(altButton)
        styleToolButton(winButton)
        styleToolButton(rawButton)
        updateModeButton()
        updateQualityButton()
        refreshModifierLabels()

        // Sticky toggles: each tap latches the state and gives a tick of haptic
        // confirmation so the change is felt, not just seen.
        qualityButton.setOnClickListener {
            hapticTap(qualityButton)
            quality = quality.next()
            updateQualityButton()
            statusText.text = "Quality: ${quality.label}"
            if (connected) applyStreamQuality()
        }
        modeButton.setOnClickListener {
            hapticTap(modeButton)
            inputMode = if (inputMode == InputMode.DIRECT) InputMode.TRACKPAD else InputMode.DIRECT
            updateModeButton()
            if (inputMode == InputMode.DIRECT && zoom != 1f) {
                zoom = 1f
                videoFrame.scaleX = 1f
                videoFrame.scaleY = 1f
            }
        }
        ctrlButton.setOnClickListener {
            hapticTap(ctrlButton)
            imeBridge.ctrlSticky = !imeBridge.ctrlSticky
            refreshModifierLabels()
        }
        altButton.setOnClickListener {
            hapticTap(altButton)
            imeBridge.altSticky = !imeBridge.altSticky
            refreshModifierLabels()
        }
        winButton.setOnClickListener {
            hapticTap(winButton)
            imeBridge.metaSticky = !imeBridge.metaSticky
            refreshModifierLabels()
        }
        rawButton.setOnClickListener {
            hapticTap(rawButton)
            rawScancode = !rawScancode
            refreshModifierLabels()
        }

        // Overflow key panel: only opened by More, so the session keeps a
        // single compact floating icon row like other remote desktop apps.
        val overflowPanel = LinearLayout(activity).apply {
            orientation = LinearLayout.VERTICAL
            background = Studio.rounded(activity, Studio.OVERLAY, 16f, Studio.EDGE, 1f)
            setPadding(dp(4), dp(4), dp(4), dp(4))
            visibility = View.GONE
            isClickable = true
        }
        val escButton = keyButton("Esc") {
            sendRawKey(HidUsage.ESCAPE, false, false, false, false)
        }
        val tabButton = keyButton("Tab") {
            sendRawKey(HidUsage.TAB, false, false, false, false)
        }
        overflowPanel.addView(
            LinearLayout(activity).apply {
                orientation = LinearLayout.HORIZONTAL
                addView(ctrlButton)
                addView(altButton)
                addView(winButton)
            },
            LinearLayout.LayoutParams(MATCH, WRAP),
        )
        overflowPanel.addView(
            LinearLayout(activity).apply {
                orientation = LinearLayout.HORIZONTAL
                addView(escButton)
                addView(tabButton)
                addView(rawButton)
            },
            LinearLayout.LayoutParams(MATCH, WRAP),
        )

        val kbdButton = iconDockButton(R.drawable.ic_k_keyboard, "Show keyboard") {
            showKeyboard()
        }
        val clipButton = iconDockButton(
            R.drawable.ic_k_clipboard,
            "Send phone clipboard to PC",
        ) { sendClipboardToPc() }

        val toolbar = LinearLayout(activity).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
            background = Studio.rounded(activity, Studio.OVERLAY, 999f, Studio.EDGE, 1f)
            setPadding(dp(3), dp(3), dp(3), dp(3))
            // Consume taps so touching the floating bar never clicks the PC.
            isClickable = true
            addView(modeButton)
            addView(kbdButton)
            addView(clipButton)
            addView(qualityButton)
            addView(moreButton)
        }
        moreButton.setOnClickListener {
            hapticTap(moreButton)
            val reveal = overflowPanel.visibility != View.VISIBLE
            overflowPanel.visibility = if (reveal) View.VISIBLE else View.GONE
            updateMoreButton(reveal)
        }
        updateMoreButton(false)

        // A real vertical dock: its measured height drives updateVideoLayout(),
        // so the letterboxed video fits above the dock when the key panel opens.
        val bottomDock = LinearLayout(activity).apply {
            orientation = LinearLayout.VERTICAL
            gravity = Gravity.CENTER_HORIZONTAL
            isClickable = true
        }
        bottomDock.addView(
            overflowPanel,
            LinearLayout.LayoutParams(MATCH, WRAP).apply {
                bottomMargin = dp(6)
            },
        )
        bottomDock.addView(toolbar, LinearLayout.LayoutParams(WRAP, WRAP))
        bottomBar = bottomDock
        root.addView(
            bottomDock,
            FrameLayout.LayoutParams(MATCH, WRAP, Gravity.BOTTOM).apply {
                marginStart = Studio.dp(activity, 10)
                marginEnd = Studio.dp(activity, 10)
                bottomMargin = Studio.dp(activity, 8)
                gravity = Gravity.BOTTOM
            },
        )
        bottomDock.addOnLayoutChangeListener { _, _, _, _, _, _, _, _, _ -> updateVideoLayout() }
        Studio.applySystemBarPadding(root)
        // Touch coordinates must be normalized against the video view itself;
        // listening on `root` would include the bars and the system padding.
        viewport.setOnTouchListener(::onTouch)
        root.addOnLayoutChangeListener { _, _, _, _, _, _, _, _, _ -> updateVideoLayout() }
        transferPanel.onContentChanged = { root.post { updateVideoLayout() } }
    }

    private fun dp(value: Int): Int = (value * activity.resources.displayMetrics.density).roundToInt()

    private fun iconButton(icon: Int, description: String, onClick: () -> Unit): ImageButton =
        ImageButton(activity).apply {
            setImageResource(icon)
            setColorFilter(Studio.INK)
            contentDescription = description
            scaleType = ImageView.ScaleType.FIT_CENTER
            setPadding(dp(12), dp(12), dp(12), dp(12))
            minimumWidth = 0
            minimumHeight = 0
            background = Studio.rippled(activity, Studio.CTL, 999f)
            layoutParams = LinearLayout.LayoutParams(dp(48), dp(48)).apply {
                marginEnd = dp(4)
            }
            setOnClickListener { hapticTap(this); onClick() }
        }

    /**
     * Letterbox the zero-copy surface to the stream's aspect ratio inside the
     * free area between the top dock and the bottom toolbar. A `MATCH_PARENT`
     * SurfaceView would be filled edge to edge by MediaCodec and squash the
     * remote desktop on a tall phone screen.
     */
    private fun updateVideoLayout() {
        val width = root.width
        val height = root.height
        if (width <= 0 || height <= 0) return
        val padTop = root.paddingTop
        val padLeft = root.paddingLeft
        val contentW = width - root.paddingLeft - root.paddingRight
        val topEdge = ((topDock?.takeIf { it.height > 0 }?.bottom ?: padTop) - padTop) + dp(6)
        val bottomEdge = ((bottomBar?.takeIf { it.height > 0 }?.top ?: (height - root.paddingBottom)) - padTop) - dp(4)
        val areaH = (bottomEdge - topEdge).coerceAtLeast(1)
        val aspect = if (videoAspect > 0f) videoAspect else contentW.toFloat() / areaH
        val videoW: Int
        val videoH: Int
        if (contentW.toFloat() / areaH > aspect) {
            videoH = areaH
            videoW = (areaH * aspect).toInt()
        } else {
            videoW = contentW
            videoH = (contentW / aspect).toInt()
        }
        val left = (contentW - videoW) / 2
        val top = topEdge + (areaH - videoH) / 2
        val lp = videoFrame.layoutParams as? FrameLayout.LayoutParams
            ?: FrameLayout.LayoutParams(videoW, videoH)
        if (lp.width != videoW || lp.height != videoH ||
            lp.leftMargin != left || lp.topMargin != top
        ) {
            lp.width = videoW
            lp.height = videoH
            lp.gravity = Gravity.TOP or Gravity.START
            lp.leftMargin = left
            lp.topMargin = top
            videoFrame.layoutParams = lp
        }
    }

    private fun applyStreamQuality() {
        val monitor = monitors.firstOrNull { it.monitorId == activeMonitorId }
        val selection = StreamQuality.selection(
            quality,
            monitor,
            RustmoteBridge.displaySize(activity),
        )
        RustmoteBridge.sendSelectMonitor(
            activeMonitorId,
            selection.maxWidth,
            selection.maxHeight,
            selection.targetFps,
        )
        RustmoteBridge.sendBitrateHint(activeMonitorId, selection.targetBitrateKbps)
    }

    private fun updateQualityButton() {
        val reduced = quality != StreamQuality.FULL
        val tint = if (reduced) Studio.WARN else Studio.INK
        qualityButton.setImageResource(R.drawable.ic_k_sliders)
        qualityButton.setColorFilter(tint)
        qualityButton.isSelected = reduced
        qualityButton.contentDescription =
            "Stream quality: ${quality.label}. Tap to change."
        setStateDescription(qualityButton, quality.label)
        qualityButton.background = Studio.rippled(
            activity,
            if (reduced) Studio.WARN_SOFT else Studio.CTL,
            999f,
        )
    }

    /**
     * The input-mode chip always announces which mode is live; the non-default
     * trackpad mode also inverts to a selected pill so the difference from
     * touch is unmistakable even when the label is clipped on a narrow row.
     */
    private fun updateModeButton() {
        val trackpad = inputMode == InputMode.TRACKPAD
        modeButton.isSelected = trackpad
        modeButton.setImageResource(
            if (trackpad) R.drawable.ic_k_mouse else R.drawable.ic_k_pointer,
        )
        val tint = if (trackpad) Studio.ON_SEL else Studio.INK
        modeButton.setColorFilter(tint)
        setStateDescription(modeButton, if (trackpad) "Trackpad" else "Touch")
        modeButton.contentDescription =
            "Input mode: ${if (trackpad) "Trackpad" else "Touch"}, tap to switch to ${if (trackpad) "Touch" else "Trackpad"}"
        modeButton.background = Studio.rippled(
            activity,
            if (trackpad) Studio.SEL else Studio.CTL,
            999f,
        )
    }

    private fun updateMoreButton(expanded: Boolean) {
        moreButton.isSelected = expanded
        moreButton.setImageResource(R.drawable.ic_k_more)
        setStateDescription(moreButton, if (expanded) "expanded" else "collapsed")
        moreButton.contentDescription = "More controls, ${if (expanded) "expanded" else "collapsed"}"
        moreButton.setColorFilter(if (expanded) Studio.ON_SEL else Studio.INK)
        moreButton.background = Studio.rippled(
            activity,
            if (expanded) Studio.SEL else Studio.CTL,
            999f,
        )
    }

    /** `View.setStateDescription` is API 30+; on older supported APIs the
     *  contentDescription/isSelected pair above still carries the state. */
    private fun setStateDescription(view: View, description: CharSequence?) {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            view.stateDescription = description
        }
    }

    private fun styleIconToolButton(button: ImageButton) {
        button.minimumWidth = 0
        button.minimumHeight = 0
        button.scaleType = ImageView.ScaleType.FIT_CENTER
        button.setPadding(dp(12), dp(12), dp(12), dp(12))
        button.background = Studio.rippled(activity, Studio.CTL, 999f)
        button.layoutParams = LinearLayout.LayoutParams(dp(48), dp(48)).apply {
            marginStart = dp(1)
            marginEnd = dp(1)
        }
    }

    /** Compact 48dp icon button on the floating session toolbar. */
    private fun iconDockButton(iconRes: Int, description: String, onClick: () -> Unit): ImageButton =
        ImageButton(activity).apply {
            setImageResource(iconRes)
            setColorFilter(Studio.INK)
            contentDescription = description
            styleIconToolButton(this)
            setOnClickListener { hapticTap(this); onClick() }
        }

    /** Key chip in the overflow panel: three equal columns per row. */
    private fun styleToolButton(button: Button) {
        button.textSize = 12f
        button.isAllCaps = false
        button.minWidth = 0
        button.minimumWidth = 0
        button.minimumHeight = dp(48)
        button.stateListAnimator = null
        button.includeFontPadding = false
        button.gravity = Gravity.CENTER
        button.setPadding(dp(4), 0, dp(4), 0)
        button.setTextColor(Studio.INK)
        button.typeface = Studio.sans(activity, Studio.WEIGHT_SEMIBOLD)
        button.background = Studio.rippled(activity, Studio.CTL, 9f)
        button.layoutParams = LinearLayout.LayoutParams(
            0,
            dp(48),
            1f,
        ).apply {
            marginStart = dp(2)
            marginEnd = dp(2)
        }
    }

    private fun keyButton(label: String, onClick: () -> Unit): Button =
        Button(activity).apply {
            text = label
            styleToolButton(this)
            setOnClickListener { hapticTap(this); onClick() }
        }

    /** Tick of platform haptic feedback on control taps (no-op if disabled). */
    private fun hapticTap(view: View) {
        view.performHapticFeedback(HapticFeedbackConstants.KEYBOARD_TAP)
    }

    fun onShown() {
        shown = true
        leaving = false
        connected = false
        removeReconnectCallback()
        reconnectPolicy.start()
        root.removeCallbacks(statsTicker)
        root.postDelayed(statsTicker, 1000L)
        // VideoConfig and frames are both consumed on the bridge pump thread,
        // config synchronously before the frame of that epoch (no UI-thread race).
        RustmoteBridge.videoConfigConsumer = { config ->
            viewport.onVideoConfig(config.width, config.height, config.streamGen)
        }
        RustmoteBridge.videoConsumer = { packet ->
            viewport.submitAccessUnit(
                packet.bytes,
                packet.captureTsUs,
                DecoderConfig.mediaCodecFlags(packet.flags),
                packet.streamGen,
            )
        }
        statusText.text = "Connecting to $hostEndpointId…"
        videoAspect = 0f
        zoom = 1f
        videoFrame.scaleX = 1f
        videoFrame.scaleY = 1f
        root.post { updateVideoLayout() }
        if (!RustmoteBridge.connect(hostEndpointId)) {
            scheduleReconnect()
        }
    }

    fun onHidden() {
        leaving = true
        transferPanel.pause()
        audioControls.pause()
        shown = false
        removeReconnectCallback()
        reconnectPolicy.cancel()
        root.removeCallbacks(statsTicker)
        if (RustmoteBridge.videoConsumer != null) RustmoteBridge.videoConsumer = null
        if (RustmoteBridge.videoConfigConsumer != null) RustmoteBridge.videoConfigConsumer = null
        viewport.releaseDecoder()
        hideKeyboard()
        RustmoteBridge.disconnect()
    }

    private fun removeReconnectCallback() {
        reconnectRunnable?.let { root.removeCallbacks(it) }
        reconnectRunnable = null
    }

    /** Schedules the next automatic reconnect while the viewer stays open. */
    private fun scheduleReconnect() {
        if (!shown || leaving || connected) return
        if (reconnectPolicy.hasPendingRetry) return
        val delay = reconnectPolicy.scheduleNext()
        if (delay == null) {
            if (!reconnectPolicy.isStopped) {
                statusText.text =
                    "Disconnected — reconnect failed after ${reconnectPolicy.maxAttempts} attempts"
            }
            return
        }
        removeReconnectCallback()
        val attempt = reconnectPolicy.attemptsMade
        val delayLabel = if (delay % 1_000L == 0L) {
            "${delay / 1_000L}s"
        } else {
            "%.1fs".format(delay / 1_000.0)
        }
        statusText.text = "Reconnecting in $delayLabel (attempt $attempt)…"
        val runnable = Runnable {
            reconnectRunnable = null
            runReconnectAttempt()
        }
        reconnectRunnable = runnable
        root.postDelayed(runnable, delay)
    }

    private fun runReconnectAttempt() {
        if (!shown || leaving || connected) return
        reconnectPolicy.onAttemptStarted()
        val attempt = reconnectPolicy.attemptsMade
        statusText.text = "Reconnecting (attempt $attempt)…"
        if (!RustmoteBridge.connect(hostEndpointId)) {
            scheduleReconnect()
        }
    }

    /** Called on the UI thread for events routed by MainActivity. */
    fun onEvent(event: BridgeEvent) {
        if (!shown || leaving) return
        when (event) {
            is BridgeEvent.Topology -> {
                monitors = event.monitors
                // Preserve the user's monitor across auto-reconnect when it
                // still exists in the new topology; otherwise follow the host.
                activeMonitorId = MonitorChoice.resolve(
                    previous = activeMonitorId,
                    active = event.activeMonitorId,
                    hasSelection = hasMonitorSelection,
                    monitors = monitors,
                )
                if (monitors.isNotEmpty()) hasMonitorSelection = true
                updateMonitorPill()
                applyStreamQuality()
            }
            is BridgeEvent.VideoConfig -> {
                // Decoder was already reconfigured synchronously on the pump thread.
                if (event.width > 0 && event.height > 0) {
                    videoAspect = event.width.toFloat() / event.height.toFloat()
                    root.post { updateVideoLayout() }
                }
                statusText.text = if (event.width > 0) {
                    "gen ${event.streamGen} · ${event.width}x${event.height}"
                } else {
                    "Stream reset (gen ${event.streamGen})…"
                }
            }
            is BridgeEvent.CursorPos -> cursorOverlay.update(event.xNorm, event.yNorm)
            is BridgeEvent.Clipboard -> {
                statusText.text = if (ClipboardText.write(activity, event.text)) {
                    "Clipboard from PC (${event.text.length} chars)"
                } else {
                    "Clipboard write failed"
                }
            }
            is BridgeEvent.Session -> {
                if (event.kind == SessionKind.CONNECTED) {
                    connected = true
                    removeReconnectCallback()
                    reconnectPolicy.onConnected()
                    val name = event.detail.ifBlank { "PC" }
                    statusText.text = "Connected to $name"
                    windowStartNs = System.nanoTime()
                    framesInWindow.set(0)
                    if (monitors.isEmpty()) applyStreamQuality()
                } else {
                    connected = false
                    cursorOverlay.hideCursor()
                    if (event.detail.isNotBlank()) {
                        // Permanent host rejection (not paired/revoked/declined):
                        // stop retrying and keep the reason visible.
                        removeReconnectCallback()
                        reconnectPolicy.cancel()
                        statusText.text = event.detail
                    } else {
                        scheduleReconnect()
                    }
                }
            }
            is BridgeEvent.State -> {
                when (event.state) {
                    BridgeState.CONNECTING -> {
                        statusText.text = if (!connected && reconnectPolicy.attemptsMade > 0) {
                            "Reconnecting (attempt ${reconnectPolicy.attemptsMade})…"
                        } else {
                            "Connecting…"
                        }
                    }
                    BridgeState.CONNECTED -> if (!connected) statusText.text = "Connected"
                    BridgeState.DISCONNECTED -> scheduleReconnect()
                    BridgeState.ERROR -> statusText.text = "Error: ${event.detail}"
                    else -> statusText.text = event.detail
                }
            }
            is BridgeEvent.Error -> {
                if (!reconnectPolicy.hasPendingRetry) {
                    statusText.text = "Error: ${event.detail}"
                }
            }
            else -> Unit
        }
        statusDot.background = Studio.rounded(
            activity,
            if (connected) Studio.GOOD else Studio.MUTE,
            4f,
        )
        maybeUpdateStats()
    }

    private fun maybeUpdateStats() {
        if (!shown) return
        val now = System.nanoTime()
        val elapsedNs = now - windowStartNs
        if (elapsedNs < 500_000_000L) return
        val frames = framesInWindow.getAndSet(0)
        val fps = frames * 1_000_000_000.0 / elapsedNs
        windowStartNs = now
        if (connected) {
            val monitorLabel = monitors.firstOrNull { it.monitorId == activeMonitorId }?.name ?: "MON $activeMonitorId"
            statusText.text = "$monitorLabel · ${"%.0f".format(fps)} fps · dec ${"%.1f".format(lastDecodeMs)} ms"
        }
    }

    private fun updateMonitorPill() {
        val index = monitors.indexOfFirst { it.monitorId == activeMonitorId }
        val label = if (monitors.isEmpty() || index < 0) {
            "MON $activeMonitorId"
        } else {
            "MON ${index + 1}/${monitors.size}"
        }
        monitorPill.text = if (monitors.isEmpty() || index < 0) {
            "MON $activeMonitorId"
        } else {
            "${index + 1}/${monitors.size}"
        }
        setStateDescription(monitorPill, label)
        monitorPill.contentDescription = "Switch monitor, current $label"
    }

    private fun cycleMonitor() {
        if (monitors.isEmpty()) {
            RustmoteBridge.sendPli(activeMonitorId, 0)
            return
        }
        val current = monitors.indexOfFirst { it.monitorId == activeMonitorId }.coerceAtLeast(0)
        val next = monitors[(current + 1) % monitors.size]
        activeMonitorId = next.monitorId
        hasMonitorSelection = true
        updateMonitorPill()
        applyStreamQuality()
        RustmoteBridge.sendPli(activeMonitorId, 0)
    }

    private fun sendClipboardToPc() {
        val text = ClipboardText.read(activity)
        if (text.isEmpty()) {
            statusText.text = "Phone clipboard is empty"
            return
        }
        statusText.text = if (RustmoteBridge.sendClipboardText(text)) {
            "Clipboard sent to PC (${text.length} chars)"
        } else {
            "Send clipboard failed: ${RustmoteBridge.lastError.ifBlank { "no active session" }}"
        }
    }

    private fun sendRawKey(
        usage: Int,
        ctrl: Boolean,
        alt: Boolean,
        shift: Boolean,
        meta: Boolean,
    ) {
        RustmoteBridge.sendInput {
            it.rawKey(usage, true, ctrl, alt, shift, meta)
            it.rawKey(usage, false, ctrl, alt, shift, meta)
        }
    }

    private fun drainIme() {
        for (event in imeBridge.drainEvents()) {
            when (event) {
                is AndroidRemoteEvent.Preedit -> RustmoteBridge.sendIme(ImeOp.PREEDIT, event.text, event.cursor)
                is AndroidRemoteEvent.Commit -> {
                    if (rawScancode && event.text.length == 1) {
                        val ch = event.text[0]
                        val usage = HidUsage.forChar(ch)
                        if (usage != null) {
                            sendRawKey(usage, false, false, ch.isUpperCase(), false)
                        } else {
                            RustmoteBridge.sendIme(ImeOp.COMMIT, event.text, 0)
                        }
                    } else {
                        RustmoteBridge.sendIme(ImeOp.COMMIT, event.text, 0)
                    }
                }
                is AndroidRemoteEvent.DeleteBackward ->
                    RustmoteBridge.sendIme(ImeOp.DELETE, "", event.count)
                is AndroidRemoteEvent.RawShortcut -> {
                    val usage = HidUsage.forChar(event.key.firstOrNull() ?: ' ')
                    if (usage != null) sendRawKey(usage, event.ctrl, event.alt, false, event.meta)
                }
                is AndroidRemoteEvent.EditorAction ->
                    RustmoteBridge.sendIme(ImeOp.EDITOR_ACTION, "", event.action)
            }
        }
        refreshModifierLabels()
    }

    private fun refreshModifierLabels() {
        styleActive(ctrlButton, "Ctrl", imeBridge.ctrlSticky)
        styleActive(altButton, "Alt", imeBridge.altSticky)
        styleActive(winButton, "Win", imeBridge.metaSticky)
        styleActive(rawButton, "Raw", rawScancode)
    }

    /**
     * A sticky modifier is a latched state: the label carries a dot, `isSelected`
     * and `stateDescription` expose it to TalkBack/Switch Access instead of
     * relying on background colour alone.
     */
    private fun styleActive(button: Button, label: String, active: Boolean) {
        button.text = if (active) "$label ·" else label
        button.isSelected = active
        setStateDescription(button, if (active) "on" else "off")
        button.contentDescription = "$label modifier, ${if (active) "on" else "off"}"
        button.setTextColor(if (active) Studio.ON_SEL else Studio.INK)
        button.background = Studio.rippled(
            activity,
            if (active) Studio.SEL else Studio.CTL,
            9f,
        )
    }

    private fun showKeyboard() {
        viewport.requestFocus()
        val imm = activity.getSystemService(InputMethodManager::class.java)
        imm?.showSoftInput(viewport, InputMethodManager.SHOW_IMPLICIT)
    }

    private fun hideKeyboard() {
        val imm = activity.getSystemService(InputMethodManager::class.java)
        imm?.hideSoftInputFromWindow(viewport.windowToken, 0)
    }

    private fun avgTwo(event: MotionEvent, width: Int, height: Int): Pair<Float, Float> {
        val x = (event.getX(0) + event.getX(1)) / 2f
        val y = (event.getY(0) + event.getY(1)) / 2f
        val (u, v) = ViewerTouchMapper.normalize(x, y, width, height)
        return u * width to v * height
    }

    private fun distanceTwo(event: MotionEvent): Float =
        hypot(event.getX(0) - event.getX(1), event.getY(0) - event.getY(1))

    private fun onTouch(view: View, event: MotionEvent): Boolean {
        when (event.actionMasked) {
            MotionEvent.ACTION_DOWN -> {
                downX = event.x
                downY = event.y
                lastX = event.x
                lastY = event.y
                downTime = SystemClock.uptimeMillis()
                twoFinger = false
                if (inputMode == InputMode.DIRECT) {
                    val (u, v) = ViewerTouchMapper.normalize(event.x, event.y, view.width, view.height)
                    RustmoteBridge.sendInput {
                        it.pointerMove(activeMonitorId, u, v)
                        it.pointerButton(PointerButton.LEFT, true)
                    }
                    directDown = true
                } else {
                    val (u, v) = ViewerTouchMapper.normalize(event.x, event.y, view.width, view.height)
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
                    twoMoved = false
                    twoStartTime = SystemClock.uptimeMillis()
                    val (ax, ay) = avgTwo(event, view.width, view.height)
                    twoStartAvgX = ax
                    twoStartAvgY = ay
                    twoLastAvgX = ax
                    twoLastAvgY = ay
                    twoStartDistance = distanceTwo(event)
                }
            }
            MotionEvent.ACTION_MOVE -> {
                if (twoFinger && event.pointerCount >= 2) {
                    val (ax, ay) = avgTwo(event, view.width, view.height)
                    val dx = ax - twoLastAvgX
                    val dy = ay - twoLastAvgY
                    twoLastAvgX = ax
                    twoLastAvgY = ay
                    if (!twoMoved &&
                        ViewerTouchMapper.movedBeyondSlop(ax - twoStartAvgX, ay - twoStartAvgY, 8f)
                    ) {
                        twoMoved = true
                    }
                    if (twoMoved) {
                        val scroll = ViewerTouchMapper.scrollFromDrag(dx, dy)
                        if (scroll != null) {
                            RustmoteBridge.sendInput { it.scroll(scroll.dx, scroll.dy) }
                        }
                        if (inputMode == InputMode.TRACKPAD) {
                            val distance = distanceTwo(event)
                            if (twoStartDistance > 0f && distance > 0f) {
                                val ratio = (distance / twoStartDistance).coerceIn(0.85f, 1.18f)
                                if (abs(ratio - 1f) > 0.03f) {
                                    zoom = (zoom * ratio).coerceIn(1f, 3f)
                                    videoFrame.scaleX = zoom
                                    videoFrame.scaleY = zoom
                                }
                            }
                        }
                    }
                } else if (!twoFinger) {
                    when (inputMode) {
                        InputMode.DIRECT -> {
                            val (u, v) = ViewerTouchMapper.normalize(event.x, event.y, view.width, view.height)
                            RustmoteBridge.sendInput { it.pointerMove(activeMonitorId, u, v) }
                        }
                        InputMode.TRACKPAD -> {
                            val (u, v) = trackpad.moveBy(
                                event.x - lastX,
                                event.y - lastY,
                                view.width,
                                view.height,
                            )
                            RustmoteBridge.sendInput { it.pointerMove(activeMonitorId, u, v) }
                        }
                    }
                    lastX = event.x
                    lastY = event.y
                }
            }
            MotionEvent.ACTION_POINTER_UP -> {
                if (twoFinger && event.pointerCount <= 2) {
                    val duration = SystemClock.uptimeMillis() - twoStartTime
                    if (ViewerTouchMapper.isTwoFingerTap(
                            duration,
                            twoLastAvgX - twoStartAvgX,
                            twoLastAvgY - twoStartAvgY,
                        )
                    ) {
                        RustmoteBridge.sendInput {
                            it.pointerButton(PointerButton.RIGHT, true)
                            it.pointerButton(PointerButton.RIGHT, false)
                        }
                    }
                    twoFinger = false
                    lastX = event.x
                    lastY = event.y
                }
            }
            MotionEvent.ACTION_UP -> {
                if (twoFinger) {
                    val duration = SystemClock.uptimeMillis() - twoStartTime
                    if (ViewerTouchMapper.isTwoFingerTap(
                            duration,
                            twoLastAvgX - twoStartAvgX,
                            twoLastAvgY - twoStartAvgY,
                        )
                    ) {
                        RustmoteBridge.sendInput {
                            it.pointerButton(PointerButton.RIGHT, true)
                            it.pointerButton(PointerButton.RIGHT, false)
                        }
                    }
                    twoFinger = false
                } else if (inputMode == InputMode.DIRECT) {
                    if (directDown) {
                        val (u, v) = ViewerTouchMapper.normalize(event.x, event.y, view.width, view.height)
                        RustmoteBridge.sendInput {
                            it.pointerMove(activeMonitorId, u, v)
                            it.pointerButton(PointerButton.LEFT, false)
                        }
                        directDown = false
                    }
                } else {
                    val duration = SystemClock.uptimeMillis() - downTime
                    if (ViewerTouchMapper.isTap(duration, event.x - downX, event.y - downY)) {
                        RustmoteBridge.sendInput {
                            it.pointerMove(activeMonitorId, trackpad.u, trackpad.v)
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

    companion object {
        private const val MATCH = ViewGroup.LayoutParams.MATCH_PARENT
        private const val WRAP = ViewGroup.LayoutParams.WRAP_CONTENT
    }
}
