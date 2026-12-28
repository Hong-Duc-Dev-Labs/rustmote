package dev.rustmote.host

import android.accessibilityservice.AccessibilityService
import android.accessibilityservice.GestureDescription
import android.content.ComponentName
import android.content.Context
import android.content.Intent
import android.graphics.Path
import android.net.Uri
import android.os.Handler
import android.os.Looper
import android.provider.Settings
import android.view.WindowManager
import android.view.accessibility.AccessibilityEvent
import dev.rustmote.bridge.InputEvent
import dev.rustmote.bridge.PointerButton
import dev.rustmote.bridge.TouchPhase

/**
 * Pure non-ADB touch/scroll/navigation injection via `dispatchGesture`.
 * Coordinates arrive normalized `[0,1]` and map to the device display.
 * All communication with the bridge happens in-process through `HostEventBus`.
 */
class RustmoteAccessibilityService : AccessibilityService() {
    companion object {
        @Volatile
        var instance: RustmoteAccessibilityService? = null
            private set

        fun componentName(context: Context): ComponentName =
            ComponentName(context, RustmoteAccessibilityService::class.java)

        fun isServiceEnabledInSettings(context: Context): Boolean = runCatching {
            val expected = componentName(context).flattenToString()
            val expectedShort = componentName(context).flattenToShortString()
            val enabled = Settings.Secure.getString(
                context.contentResolver,
                Settings.Secure.ENABLED_ACCESSIBILITY_SERVICES,
            ) ?: return false
            enabled.split(':').any { it.equals(expected, true) || it.equals(expectedShort, true) }
        }.getOrDefault(false)

        fun openAccessibilitySettings(context: Context) {
            runCatching {
                context.startActivity(
                    Intent(Settings.ACTION_ACCESSIBILITY_SETTINGS)
                        .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK),
                )
            }
        }

        /** Android 13-16 "Restricted Settings" flow: App info -> 3-dot -> Allow. */
        fun openAppDetails(context: Context) {
            runCatching {
                context.startActivity(
                    Intent(
                        Settings.ACTION_APPLICATION_DETAILS_SETTINGS,
                        Uri.parse("package:" + context.packageName),
                    ).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK),
                )
            }
        }
    }

    private val mainHandler = Handler(Looper.getMainLooper())
    private var injector: GestureInjector? = null

    override fun onServiceConnected() {
        super.onServiceConnected()
        instance = this
        injector = GestureInjector()
        HostEventBus.accessibility = this
    }

    override fun onDestroy() {
        if (HostEventBus.accessibility === this) HostEventBus.accessibility = null
        if (instance === this) instance = null
        injector = null
        super.onDestroy()
    }

    override fun onAccessibilityEvent(event: AccessibilityEvent?) {
        // Events are intentionally not collected: no screen content is read.
    }

    override fun onInterrupt() = Unit

    /** Entry point from `HostEventBus` (bridge pump thread). */
    fun onInputEvents(events: List<InputEvent>) {
        if (events.isEmpty()) return
        mainHandler.post { injector?.apply(events) }
    }

    private inner class GestureInjector {
        private var virtualU = 0.5f
        private var virtualV = 0.5f
        private var activeId: Int? = null
        private var activeLast = GesturePlanner.Pixel(0f, 0f)
        private var strokeEnd = GesturePlanner.Pixel(0f, 0f)
        private var currentStroke: GestureDescription.StrokeDescription? = null
        private var gestureInFlight = false
        private var endRequested = false
        private var finalInFlight = false
        private val pendingPoints = ArrayList<GesturePlanner.Pixel>(8)

        private val callback = object : GestureResultCallback() {
            override fun onCompleted(gestureDescription: GestureDescription?) {
                gestureInFlight = false
                if (finalInFlight) {
                    finalInFlight = false
                    finishTouch()
                    return
                }
                pump()
            }

            override fun onCancelled(gestureDescription: GestureDescription?) {
                gestureInFlight = false
                finishTouch()
            }
        }

        fun apply(events: List<InputEvent>) {
            for (event in events) {
                when (event) {
                    is InputEvent.PointerMoveNormalized -> {
                        virtualU = if (event.u.isFinite()) event.u.coerceIn(0f, 1f) else 0f
                        virtualV = if (event.v.isFinite()) event.v.coerceIn(0f, 1f) else 0f
                        if (activeId != null) appendMove(currentCursorPixels())
                    }
                    is InputEvent.PointerButton -> onPointerButton(event)
                    is InputEvent.Scroll -> onScroll(event.dx, event.dy)
                    is InputEvent.Touch -> onTouch(event)
                    is InputEvent.RawKey -> onRawKey(event)
                    is InputEvent.Ime -> Unit
                }
            }
        }

        private fun screenSize(): Pair<Int, Int> {
            if (android.os.Build.VERSION.SDK_INT >= android.os.Build.VERSION_CODES.R) {
                val bounds = getSystemService(WindowManager::class.java)?.maximumWindowMetrics?.bounds
                if (bounds != null && bounds.width() > 0 && bounds.height() > 0) {
                    return bounds.width() to bounds.height()
                }
            }
            val dm = resources.displayMetrics
            return maxOf(dm.widthPixels, 1) to maxOf(dm.heightPixels, 1)
        }

        private fun currentCursorPixels(): GesturePlanner.Pixel {
            val (w, h) = screenSize()
            return GesturePlanner.toPixels(virtualU, virtualV, w, h)
        }

        private fun onPointerButton(event: InputEvent.PointerButton) {
            when (event.button) {
                PointerButton.LEFT -> {
                    if (event.pressed) beginTouch(0, currentCursorPixels()) else endTouch(0, currentCursorPixels())
                }
                PointerButton.RIGHT, PointerButton.BACK -> if (event.pressed) performGlobalAction(GLOBAL_ACTION_BACK)
                PointerButton.MIDDLE -> if (event.pressed) performGlobalAction(GLOBAL_ACTION_RECENTS)
                PointerButton.FORWARD -> if (event.pressed) performGlobalAction(GLOBAL_ACTION_HOME)
            }
        }

        private fun onTouch(event: InputEvent.Touch) {
            val (w, h) = screenSize()
            val point = GesturePlanner.toPixels(event.u, event.v, w, h)
            when (event.phase) {
                TouchPhase.DOWN -> beginTouch(event.id, point)
                TouchPhase.MOVE -> if (activeId == event.id) appendMove(point)
                TouchPhase.UP -> if (activeId == event.id) endTouch(event.id, point)
                TouchPhase.CANCEL -> cancelTouch()
            }
        }

        private fun onRawKey(event: InputEvent.RawKey) {
            if (!event.pressed) return
            val action = GesturePlanner.globalActionFor(
                event.scancode,
                event.alt,
                event.ctrl,
                event.meta,
            ) ?: return
            performGlobalAction(
                when (action) {
                    GesturePlanner.GlobalAction.BACK -> GLOBAL_ACTION_BACK
                    GesturePlanner.GlobalAction.HOME -> GLOBAL_ACTION_HOME
                    GesturePlanner.GlobalAction.RECENTS -> GLOBAL_ACTION_RECENTS
                    GesturePlanner.GlobalAction.NOTIFICATIONS -> GLOBAL_ACTION_NOTIFICATIONS
                    GesturePlanner.GlobalAction.QUICK_SETTINGS -> GLOBAL_ACTION_QUICK_SETTINGS
                },
            )
        }

        private fun onScroll(dx: Float, dy: Float) {
            if (activeId != null) cancelTouch()
            val (w, h) = screenSize()
            val points = GesturePlanner.scrollPath(w, h, dx, dy)
            val path = Path().apply {
                moveTo(points[0].x, points[0].y)
                lineTo(points[1].x, points[1].y)
            }
            val gesture = GestureDescription.Builder()
                .addStroke(
                    GestureDescription.StrokeDescription(
                        path,
                        0,
                        GesturePlanner.SCROLL_DURATION_MS,
                    ),
                )
                .build()
            runCatching { dispatchGesture(gesture, null, mainHandler) }
        }

        private fun beginTouch(id: Int, point: GesturePlanner.Pixel) {
            if (activeId != null) {
                if (activeId == id) return
                cancelTouch()
            }
            activeId = id
            activeLast = point
            strokeEnd = point
            pendingPoints.clear()
            endRequested = false
            finalInFlight = false
            val path = Path().apply {
                moveTo(point.x, point.y)
                lineTo(point.x + 0.5f, point.y)
            }
            val stroke = GestureDescription.StrokeDescription(path, 0, 1L, true)
            currentStroke = stroke
            gestureInFlight = true
            val dispatched = runCatching {
                dispatchGesture(
                    GestureDescription.Builder().addStroke(stroke).build(),
                    callback,
                    mainHandler,
                )
            }.getOrDefault(false)
            if (!dispatched) finishTouch()
        }

        private fun appendMove(point: GesturePlanner.Pixel) {
            activeLast = point
            pendingPoints.add(point)
            if (pendingPoints.size > 8) pendingPoints.removeAt(0)
            pump()
        }

        private fun endTouch(id: Int, point: GesturePlanner.Pixel) {
            if (activeId != id) return
            activeLast = point
            endRequested = true
            pump()
        }

        private fun cancelTouch() {
            if (activeId == null) return
            activeId = null
            endRequested = false
            pendingPoints.clear()
            val stroke = currentStroke
            if (!gestureInFlight && stroke != null) {
                val path = Path().apply {
                    moveTo(strokeEnd.x, strokeEnd.y)
                    lineTo(strokeEnd.x, strokeEnd.y)
                }
                val end = runCatching { stroke.continueStroke(path, 0, 1L, false) }.getOrNull()
                currentStroke = null
                if (end != null) {
                    finalInFlight = true
                    gestureInFlight = true
                    runCatching {
                        dispatchGesture(
                            GestureDescription.Builder().addStroke(end).build(),
                            callback,
                            mainHandler,
                        )
                    }
                }
            } else {
                finishTouch()
            }
        }

        private fun pump() {
            if (activeId == null || gestureInFlight) return
            val stroke = currentStroke
            if (endRequested) {
                endRequested = false
                val endPoint = activeLast
                val path = Path().apply {
                    moveTo(strokeEnd.x, strokeEnd.y)
                    lineTo(endPoint.x, endPoint.y)
                }
                val continued = stroke?.let {
                    runCatching { it.continueStroke(path, 0, 16L, false) }.getOrNull()
                }
                val next = continued ?: GestureDescription.StrokeDescription(path, 0, 16L, false)
                strokeEnd = endPoint
                dispatchContinuation(next, final = true)
                return
            }
            if (pendingPoints.isNotEmpty()) {
                val nextPoint = pendingPoints.last()
                pendingPoints.clear()
                val path = Path().apply {
                    moveTo(strokeEnd.x, strokeEnd.y)
                    lineTo(nextPoint.x, nextPoint.y)
                }
                val continued = stroke?.let {
                    runCatching { it.continueStroke(path, 0, 20L, true) }.getOrNull()
                }
                val next = continued ?: GestureDescription.StrokeDescription(path, 0, 20L, true)
                strokeEnd = nextPoint
                dispatchContinuation(next, final = false)
            }
        }

        private fun dispatchContinuation(
            stroke: GestureDescription.StrokeDescription,
            final: Boolean,
        ) {
            gestureInFlight = true
            finalInFlight = final
            currentStroke = if (final) null else stroke
            val dispatched = runCatching {
                dispatchGesture(
                    GestureDescription.Builder().addStroke(stroke).build(),
                    callback,
                    mainHandler,
                )
            }.getOrDefault(false)
            if (!dispatched) finishTouch()
        }

        private fun finishTouch() {
            activeId = null
            currentStroke = null
            gestureInFlight = false
            endRequested = false
            finalInFlight = false
            pendingPoints.clear()
        }
    }
}
