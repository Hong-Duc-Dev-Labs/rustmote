package dev.rustmote.ui

import android.content.ClipData
import android.content.ClipboardManager
import android.content.Context
import android.graphics.Color
import android.os.SystemClock
import android.text.InputType
import android.view.Gravity
import android.view.KeyEvent
import android.view.MotionEvent
import android.view.View
import android.view.ViewGroup
import android.view.inputmethod.BaseInputConnection
import android.view.inputmethod.EditorInfo
import android.view.inputmethod.InputConnection
import android.view.inputmethod.InputMethodManager
import android.widget.Button
import android.widget.FrameLayout
import android.widget.HorizontalScrollView
import android.widget.LinearLayout
import android.widget.TextView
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
    private val viewport: ViewerViewportSurface
    private val cursorOverlay = CursorOverlayView(activity)
    private val statusText = TextView(activity)
    private val statusDot = View(activity)
    val audioControls = AudioControls(activity, host = false)
    val transferPanel = TransfersPanel(activity)
    private val monitorPill = Button(activity)
    private val modeButton = Button(activity)
    private val rawButton = Button(activity)
    private val ctrlButton = Button(activity)
    private val altButton = Button(activity)
    private val winButton = Button(activity)
    private val imeBridge = AndroidImeBridge()

    private var monitors: List<MonitorInfo> = emptyList()
    private var activeMonitorId = 1
    private var inputMode = InputMode.DIRECT
    private var rawScancode = false
    private var zoom = 1f
    private var shown = false
    private var connected = false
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
        root.addView(viewport, FrameLayout.LayoutParams(MATCH, MATCH))
        root.addView(cursorOverlay, FrameLayout.LayoutParams(MATCH, MATCH))

        // Floating HUD status pill.
        statusText.apply {
            setTextColor(Studio.INK)
            textSize = 11f
            typeface = Studio.mono(activity, Studio.WEIGHT_SEMIBOLD)
            fontFeatureSettings = "tnum"
            maxLines = 2
            text = "Connecting to $hostEndpointId…"
            // Connection, clipboard and error transitions are announced once,
            // politely, so TalkBack never interrupts an active session.
            accessibilityLiveRegion = View.ACCESSIBILITY_LIVE_REGION_POLITE
        }
        monitorPill.apply {
            text = "MON"
            textSize = 11f
            isAllCaps = false
            minWidth = 0
            minimumWidth = 0
            minimumHeight = Studio.dp(activity, 36)
            stateListAnimator = null
            setPadding(Studio.dp(activity, 12), Studio.dp(activity, 4), Studio.dp(activity, 12), Studio.dp(activity, 4))
            setTextColor(Studio.INK)
            typeface = Studio.mono(activity, Studio.WEIGHT_SEMIBOLD)
            fontFeatureSettings = "tnum"
            background = Studio.rounded(activity, Studio.CTL, 9f, Studio.EDGE, 1f)
            setOnClickListener { cycleMonitor() }
        }
        val homeButton = smallButton("Home") { activity.leaveViewer() }
        val topBar = LinearLayout(activity).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
            background = Studio.rounded(activity, Studio.OVERLAY, 14f, Studio.EDGE, 1f)
            setPadding(Studio.dp(activity, 12), Studio.dp(activity, 8), Studio.dp(activity, 8), Studio.dp(activity, 8))
            // Consume touches so a tap on the bar never reaches the viewport
            // below and remote-clicks the PC.
            isClickable = true
        }
        statusDot.background = Studio.rounded(activity, Studio.MUTE, 4f)
        statusDot.layoutParams = LinearLayout.LayoutParams(Studio.dp(activity, 8), Studio.dp(activity, 8)).apply {
            marginEnd = Studio.dp(activity, 8)
        }
        topBar.addView(statusDot)
        topBar.addView(statusText, LinearLayout.LayoutParams(0, WRAP, 1f))
        topBar.addView(audioControls)
        topBar.addView(monitorPill)
        topBar.addView(homeButton)
        // A real vertical stack: the bar and the transfer panel size
        // themselves, so no hardcoded offset can overlap them at any font scale.
        val topDock = LinearLayout(activity).apply {
            orientation = LinearLayout.VERTICAL
        }
        topDock.addView(topBar)
        topDock.addView(
            transferPanel,
            LinearLayout.LayoutParams(MATCH, WRAP).apply {
                topMargin = Studio.dp(activity, 8)
            },
        )
        root.addView(
            topDock,
            FrameLayout.LayoutParams(MATCH, WRAP, Gravity.TOP).apply {
                marginStart = Studio.dp(activity, 12)
                marginEnd = Studio.dp(activity, 12)
                topMargin = Studio.dp(activity, 10)
            },
        )

        styleToolButton(modeButton)
        styleToolButton(ctrlButton)
        styleToolButton(altButton)
        styleToolButton(winButton)
        styleToolButton(rawButton)
        modeButton.apply {
            text = "Touch"
            setOnClickListener {
                inputMode = if (inputMode == InputMode.DIRECT) InputMode.TRACKPAD else InputMode.DIRECT
                modeButton.text = if (inputMode == InputMode.DIRECT) "Touch" else "Trackpad"
                if (inputMode == InputMode.DIRECT && zoom != 1f) {
                    zoom = 1f
                    viewport.scaleX = 1f
                    viewport.scaleY = 1f
                }
            }
        }
        ctrlButton.apply {
            text = "Ctrl"
            setOnClickListener { imeBridge.ctrlSticky = !imeBridge.ctrlSticky; refreshModifierLabels() }
        }
        altButton.apply {
            text = "Alt"
            setOnClickListener { imeBridge.altSticky = !imeBridge.altSticky; refreshModifierLabels() }
        }
        winButton.apply {
            text = "Win"
            setOnClickListener { imeBridge.metaSticky = !imeBridge.metaSticky; refreshModifierLabels() }
        }
        rawButton.apply {
            text = "Raw"
            setOnClickListener { rawScancode = !rawScancode; refreshModifierLabels() }
        }
        val escButton = smallButton("Esc") { sendRawKey(HidUsage.ESCAPE, false, false, false, false) }
        val tabButton = smallButton("Tab") { sendRawKey(HidUsage.TAB, false, false, false, false) }
        val kbdButton = smallButton("Kbd") { showKeyboard() }
        val row = LinearLayout(activity).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
            setPadding(Studio.dp(activity, 8), Studio.dp(activity, 6), Studio.dp(activity, 8), Studio.dp(activity, 6))
        }
        listOf<View>(modeButton, ctrlButton, altButton, winButton, rawButton, escButton, tabButton, kbdButton)
            .forEach { row.addView(it) }
        val scroll = HorizontalScrollView(activity).apply {
            background = Studio.rounded(activity, Studio.OVERLAY, 14f, Studio.EDGE, 1f)
            isHorizontalScrollBarEnabled = false
            addView(row)
        }
        root.addView(
            scroll,
            FrameLayout.LayoutParams(MATCH, WRAP, Gravity.BOTTOM).apply {
                marginStart = Studio.dp(activity, 12)
                marginEnd = Studio.dp(activity, 12)
                bottomMargin = Studio.dp(activity, 14)
                gravity = Gravity.BOTTOM
            },
        )
        Studio.applySystemBarPadding(root)
        // Touch coordinates must be normalized against the padded viewport
        // itself; listening on `root` would include the status/nav/IME padding
        // and shift every Direct Touch click vertically.
        viewport.setOnTouchListener(::onTouch)
    }

    private fun styleToolButton(button: Button) {
        button.textSize = 12f
        button.isAllCaps = false
        button.minWidth = 0
        button.minimumWidth = 0
        button.minimumHeight = Studio.dp(activity, 36)
        button.stateListAnimator = null
        button.setPadding(Studio.dp(activity, 12), Studio.dp(activity, 4), Studio.dp(activity, 12), Studio.dp(activity, 4))
        button.setTextColor(Studio.INK)
        button.typeface = Studio.sans(activity, Studio.WEIGHT_SEMIBOLD)
        button.background = Studio.rippled(activity, Studio.CTL, 9f)
    }

    private fun smallButton(label: String, onClick: () -> Unit): Button =
        Button(activity).apply {
            text = label
            styleToolButton(this)
            setOnClickListener { onClick() }
        }

    fun onShown() {
        shown = true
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
        RustmoteBridge.connect(hostEndpointId)
    }

    fun onHidden() {
        transferPanel.pause()
        audioControls.pause()
        shown = false
        root.removeCallbacks(statsTicker)
        if (RustmoteBridge.videoConsumer != null) RustmoteBridge.videoConsumer = null
        if (RustmoteBridge.videoConfigConsumer != null) RustmoteBridge.videoConfigConsumer = null
        viewport.releaseDecoder()
        hideKeyboard()
        RustmoteBridge.disconnect()
    }

    /** Called on the UI thread for events routed by MainActivity. */
    fun onEvent(event: BridgeEvent) {
        if (!shown) return
        when (event) {
            is BridgeEvent.Topology -> {
                monitors = event.monitors
                activeMonitorId = monitors.firstOrNull { it.monitorId == event.activeMonitorId }?.monitorId
                    ?: monitors.firstOrNull()?.monitorId
                    ?: activeMonitorId
                updateMonitorPill()
                RustmoteBridge.sendSelectMonitor(activity, activeMonitorId)
            }
            is BridgeEvent.VideoConfig -> {
                // Decoder was already reconfigured synchronously on the pump thread.
                statusText.text = if (event.width > 0) {
                    "gen ${event.streamGen} · ${event.width}x${event.height}"
                } else {
                    "Stream reset (gen ${event.streamGen})…"
                }
            }
            is BridgeEvent.CursorPos -> cursorOverlay.update(event.xNorm, event.yNorm)
            is BridgeEvent.Clipboard -> {
                runCatching {
                    val clipboard = activity.getSystemService(ClipboardManager::class.java)
                    clipboard?.setPrimaryClip(ClipData.newPlainText("Rustmote", event.text))
                }
                statusText.text = "Clipboard from PC (${event.text.length} chars)"
            }
            is BridgeEvent.Session -> {
                if (event.kind == SessionKind.CONNECTED) {
                    connected = true
                    val name = event.detail.ifBlank { "PC" }
                    statusText.text = "Connected to $name"
                    windowStartNs = System.nanoTime()
                    framesInWindow.set(0)
                    if (monitors.isEmpty()) RustmoteBridge.sendSelectMonitor(activity, activeMonitorId)
                } else {
                    connected = false
                    statusText.text = "Disconnected"
                    cursorOverlay.hideCursor()
                }
            }
            is BridgeEvent.State -> {
                statusText.text = when (event.state) {
                    BridgeState.CONNECTING -> "Connecting…"
                    BridgeState.CONNECTED -> "Connected"
                    BridgeState.DISCONNECTED -> "Disconnected"
                    BridgeState.ERROR -> "Error: ${event.detail}"
                    else -> event.detail
                }
            }
            is BridgeEvent.Error -> statusText.text = "Error: ${event.detail}"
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
        monitorPill.text = if (monitors.isEmpty() || index < 0) {
            "MON $activeMonitorId"
        } else {
            "MON ${index + 1}/${monitors.size}"
        }
    }

    private fun cycleMonitor() {
        if (monitors.isEmpty()) {
            RustmoteBridge.sendPli(activeMonitorId, 0)
            return
        }
        val current = monitors.indexOfFirst { it.monitorId == activeMonitorId }.coerceAtLeast(0)
        val next = monitors[(current + 1) % monitors.size]
        activeMonitorId = next.monitorId
        updateMonitorPill()
        RustmoteBridge.sendSelectMonitor(activity, activeMonitorId)
        RustmoteBridge.sendPli(activeMonitorId, 0)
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
        button.stateDescription = if (active) "on" else "off"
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
                                    viewport.scaleX = zoom
                                    viewport.scaleY = zoom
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
