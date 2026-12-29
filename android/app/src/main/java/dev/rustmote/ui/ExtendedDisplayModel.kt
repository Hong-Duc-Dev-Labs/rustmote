package dev.rustmote.ui

import kotlin.math.roundToInt

/** Input modes for the Android Extended Display surface. */
enum class ExtendedInputMode(val label: String) {
    DIRECT("Direct Touch"),
    STYLUS("Stylus"),
    TRACKPAD("Trackpad"),
    DISPLAY_ONLY("Display Only");

    fun next(): ExtendedInputMode = entries[(ordinal + 1) % entries.size]
}

/** Resolution / DPI preset negotiated with the Windows host. */
data class DisplayPreset(
    val label: String,
    val width: Int,
    val height: Int,
    val refreshMhz: Int,
    val dpiScale: Float,
)

/** One `VirtualDisplayRequest` payload (orientation 0..3 matches proto enum order). */
data class VirtualDisplayRequestSpec(
    val width: Int,
    val height: Int,
    val refreshMhz: Int,
    val dpiScale: Float,
    val orientation: Int,
)

enum class ExtendedPhase {
    IDLE,
    WAITING_HOST,
    REQUESTING,
    STREAMING,
    ERROR,
}

/** Pure resolution/aspect-ratio preset math (JVM unit-tested). */
object ExtendedDisplayPresets {
    const val CAP_VIRTUAL_DISPLAY = 1 shl 2
    const val MIN_WIDTH = 640
    const val MAX_WIDTH = 3840
    const val MIN_HEIGHT = 480
    const val MAX_HEIGHT = 2160
    const val ORIENTATION_LANDSCAPE = 0
    const val ORIENTATION_PORTRAIT = 1
    const val ORIENTATION_LANDSCAPE_FLIPPED = 2
    const val ORIENTATION_PORTRAIT_FLIPPED = 3

    fun evenInRange(value: Int, min: Int, max: Int): Int {
        val clamped = value.coerceIn(min, max)
        return (clamped and 1.inv()).coerceAtLeast(min)
    }

    fun clamp(width: Int, height: Int): Pair<Int, Int> = Pair(
        evenInRange(width, MIN_WIDTH, MAX_WIDTH),
        evenInRange(height, MIN_HEIGHT, MAX_HEIGHT),
    )

    fun isPortrait(orientation: Int): Boolean =
        orientation == ORIENTATION_PORTRAIT || orientation == ORIENTATION_PORTRAIT_FLIPPED

    /**
     * True only when the child's LayoutParams differ from the target fitted
     * geometry. Prevents OnLayoutChangeListener → requestLayout() loops.
     */
    fun layoutNeedsUpdate(
        currentW: Int,
        currentH: Int,
        currentGravity: Int,
        targetW: Int,
        targetH: Int,
        targetGravity: Int,
    ): Boolean = currentW != targetW || currentH != targetH || currentGravity != targetGravity

    /**
     * Fit `videoW x videoH` inside `containerW x containerH` preserving aspect
     * ratio (letterbox/pillarbox) so SurfaceView rendering and touch mapping
     * never stretch when negotiated dimensions differ from the panel.
     */
    fun fitAspect(containerW: Int, containerH: Int, videoW: Int, videoH: Int): Pair<Int, Int> {
        if (containerW <= 0 || containerH <= 0 || videoW <= 0 || videoH <= 0) {
            return Pair(maxOf(containerW, 1), maxOf(containerH, 1))
        }
        val videoAspect = videoW.toDouble() / videoH.toDouble()
        val containerAspect = containerW.toDouble() / containerH.toDouble()
        return if (containerAspect > videoAspect) {
            val height = containerH
            val width = (height * videoAspect).roundToInt().coerceIn(1, containerW)
            Pair(width, height)
        } else {
            val width = containerW
            val height = (width / videoAspect).roundToInt().coerceIn(1, containerH)
            Pair(width, height)
        }
    }

    fun orientationFor(width: Int, height: Int, flipped: Boolean = false): Int = when {
        width >= height -> if (flipped) ORIENTATION_LANDSCAPE_FLIPPED else ORIENTATION_LANDSCAPE
        else -> if (flipped) ORIENTATION_PORTRAIT_FLIPPED else ORIENTATION_PORTRAIT
    }

    /**
     * Build Native Crisp / Balanced 1080p-class / Tablet HiDPI presets from the
     * phone or tablet's real display metrics. Inputs are landscape-normalized
     * (width >= height); portrait requests swap width/height at request time.
     */
    fun fromMetrics(
        width: Int,
        height: Int,
        refreshMhz: Int,
        densityDpi: Int,
    ): List<DisplayPreset> {
        val landscapeW = maxOf(width, height).coerceAtLeast(1)
        val landscapeH = minOf(width, height).coerceAtLeast(1)
        val refresh = refreshMhz.coerceIn(30_000, 240_000)
        val nativeDpi = (
            (densityDpi / 160f).coerceIn(1.0f, 2.0f) * 4f
            ).roundToInt() / 4f

        fun scaledToLongEdge(targetLong: Int): Pair<Int, Int> {
            val scale = minOf(1.0, targetLong.toDouble() / landscapeW.toDouble())
            val w = (landscapeW * scale).roundToInt().coerceAtLeast(2)
            val h = (landscapeH * scale).roundToInt().coerceAtLeast(2)
            return clamp(w, h)
        }

        val native = clamp(landscapeW, landscapeH)
        val balanced = scaledToLongEdge(minOf(1920, landscapeW))
        val tablet = scaledToLongEdge(minOf(2560, landscapeW))
        return listOf(
            DisplayPreset("Native Crisp", native.first, native.second, refresh, nativeDpi),
            DisplayPreset("Balanced 1080p", balanced.first, balanced.second, refresh, 1.25f),
            DisplayPreset("Tablet HiDPI", tablet.first, tablet.second, refresh, 1.5f),
        )
    }
}

/**
 * Deterministic Extended Display state machine: host capability gate, preset
 * selection, 300 ms rotation debounce (on top of host's 500 ms rate limit) and
 * ack/error transitions. No Android imports so JVM unit tests drive it directly.
 */
class ExtendedDisplayMachine(private val debounceMs: Long = 300L) {
    var phase: ExtendedPhase = ExtendedPhase.IDLE
        private set

    var supportsVirtualDisplay: Boolean = false
        private set

    var presets: List<DisplayPreset> = emptyList()
        private set

    var presetIndex: Int = 0
        private set

    var inputMode: ExtendedInputMode = ExtendedInputMode.DIRECT
        private set

    var orientation: Int = ExtendedDisplayPresets.ORIENTATION_LANDSCAPE
        private set

    var rotationLocked: Boolean = false
        private set

    var monitorId: Int = 0
        private set

    var actualWidth: Int = 0
        private set

    var actualHeight: Int = 0
        private set

    var actualRefreshMhz: Int = 0
        private set

    var error: String? = null
        private set

    private var refreshMhz: Int = 60_000
    private var densityDpi: Int = 160
    private var screenW: Int = 1920
    private var screenH: Int = 1080
    private var pendingSpec: VirtualDisplayRequestSpec? = null
    private var pendingDeadlineMs: Long? = null

    /** Set the initial request orientation before the first capability check. */
    fun initializeOrientation(width: Int, height: Int, orientation: Int = ExtendedDisplayPresets.orientationFor(width, height)) {
        this.orientation = orientation
    }

    fun beginConnect() {
        phase = ExtendedPhase.WAITING_HOST
        supportsVirtualDisplay = false
        monitorId = 0
        actualWidth = 0
        actualHeight = 0
        actualRefreshMhz = 0
        error = null
        pendingSpec = null
        pendingDeadlineMs = null
    }

    fun onMetrics(width: Int, height: Int, refreshMhz: Int, densityDpi: Int) {
        screenW = maxOf(width, 1)
        screenH = maxOf(height, 1)
        this.refreshMhz = refreshMhz.coerceIn(30_000, 240_000)
        this.densityDpi = densityDpi
        presets = ExtendedDisplayPresets.fromMetrics(
            screenW,
            screenH,
            this.refreshMhz,
            densityDpi,
        )
        presetIndex = presetIndex.coerceIn(0, (presets.size - 1).coerceAtLeast(0))
    }

    /** Returns true when the host advertises CAP_VIRTUAL_DISPLAY (0x04). */
    fun onHostCaps(bits: Int): Boolean {
        supportsVirtualDisplay = (bits and ExtendedDisplayPresets.CAP_VIRTUAL_DISPLAY) != 0
        if (supportsVirtualDisplay) {
            error = null
            phase = when (phase) {
                ExtendedPhase.IDLE, ExtendedPhase.WAITING_HOST, ExtendedPhase.ERROR ->
                    ExtendedPhase.REQUESTING
                else -> phase
            }
        } else {
            error = "SudoVDA virtual display driver is not installed on the PC host"
            phase = ExtendedPhase.ERROR
            pendingSpec = null
            pendingDeadlineMs = null
        }
        return supportsVirtualDisplay
    }

    fun currentSpec(): VirtualDisplayRequestSpec {
        val preset = presets.getOrNull(presetIndex)
            ?: DisplayPreset(
                "Native Crisp",
                maxOf(screenW, screenH),
                minOf(screenW, screenH),
                refreshMhz,
                1.0f,
            )
        val portrait = ExtendedDisplayPresets.isPortrait(orientation)
        val w = if (portrait) preset.height else preset.width
        val h = if (portrait) preset.width else preset.height
        return VirtualDisplayRequestSpec(w, h, preset.refreshMhz, preset.dpiScale, orientation)
    }

    fun selectPreset(index: Int): VirtualDisplayRequestSpec? {
        if (index !in presets.indices) return null
        presetIndex = index
        phase = ExtendedPhase.REQUESTING
        return currentSpec()
    }

    fun cyclePreset(): VirtualDisplayRequestSpec? {
        if (presets.isEmpty()) return null
        return selectPreset((presetIndex + 1) % presets.size)
    }

    fun cycleInputMode(): ExtendedInputMode {
        inputMode = inputMode.next()
        return inputMode
    }

    fun toggleRotationLocked(): Boolean {
        rotationLocked = !rotationLocked
        return rotationLocked
    }

    /**
     * Rotation changed. Returns true when a debounced request was scheduled;
     * call [flushRequest] after [pendingDeadline] ms.
     */
    fun onOrientation(width: Int, height: Int, orientation: Int, nowMs: Long): Boolean {
        if (rotationLocked || !supportsVirtualDisplay) return false
        val normalized = when (orientation) {
            ExtendedDisplayPresets.ORIENTATION_LANDSCAPE,
            ExtendedDisplayPresets.ORIENTATION_PORTRAIT,
            ExtendedDisplayPresets.ORIENTATION_LANDSCAPE_FLIPPED,
            ExtendedDisplayPresets.ORIENTATION_PORTRAIT_FLIPPED
            -> orientation
            else -> ExtendedDisplayPresets.orientationFor(width, height)
        }
        if (normalized == this.orientation && pendingSpec == null) {
            // Still refresh metrics if the panel mode changed.
            onMetrics(width, height, refreshMhz, densityDpi)
            return false
        }
        this.orientation = normalized
        onMetrics(width, height, refreshMhz, densityDpi)
        pendingSpec = currentSpec()
        pendingDeadlineMs = nowMs + debounceMs
        return true
    }

    fun pendingDeadline(): Long? = pendingDeadlineMs

    /** Emit the coalesced request once the debounce window elapsed. */
    fun flushRequest(nowMs: Long): VirtualDisplayRequestSpec? {
        val deadline = pendingDeadlineMs ?: return null
        if (nowMs < deadline) return null
        val spec = pendingSpec
        pendingDeadlineMs = null
        pendingSpec = null
        if (spec == null || !supportsVirtualDisplay) return null
        phase = ExtendedPhase.REQUESTING
        return spec
    }

    fun onAck(
        monitorId: Int,
        width: Int,
        height: Int,
        refreshMhz: Int,
        error: String?,
    ) {
        if (error != null) {
            phase = ExtendedPhase.ERROR
            this.error = error
            this.monitorId = 0
            actualWidth = 0
            actualHeight = 0
            actualRefreshMhz = 0
            return
        }
        phase = ExtendedPhase.STREAMING
        this.error = null
        this.monitorId = monitorId
        actualWidth = width
        actualHeight = height
        actualRefreshMhz = refreshMhz
    }

    fun onDisconnected() {
        phase = ExtendedPhase.IDLE
        monitorId = 0
        pendingSpec = null
        pendingDeadlineMs = null
        error = null
    }
}

/** Floating pill toolbar auto-hide timer (3 s). */
class PillAutoHide(private val timeoutMs: Long = 3000L) {
    var visible: Boolean = false
        private set

    private var hideAtMs: Long? = null

    fun show(nowMs: Long) {
        visible = true
        hideAtMs = nowMs + timeoutMs
    }

    fun touch(nowMs: Long) {
        if (visible) hideAtMs = nowMs + timeoutMs
    }

    fun tick(nowMs: Long): Boolean {
        val hideAt = hideAtMs
        if (visible && hideAt != null && nowMs >= hideAt) {
            visible = false
            hideAtMs = null
        }
        return visible
    }
}
