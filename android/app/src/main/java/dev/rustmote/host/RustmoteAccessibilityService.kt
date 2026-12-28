package dev.rustmote.host

import android.accessibilityservice.AccessibilityService
import android.accessibilityservice.GestureDescription
import android.content.ComponentName
import android.content.Context
import android.content.Intent
import android.graphics.Path
import android.net.Uri
import android.os.Build
import android.os.Handler
import android.os.Looper
import android.provider.Settings
import android.util.DisplayMetrics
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

    /** Entry point from `HostEventBus`: release any held pointer on disconnect. */
    fun onSessionDisconnected() {
        mainHandler.post { injector?.onSessionDisconnected() }
    }

    private inner class GestureInjector {
        private val state = TouchStateMachine()
        private var virtualU = 0.5f
        private var virtualV = 0.5f
        private var activeLast = GesturePlanner.Pixel(0f, 0f)
        private var strokeEnd = GesturePlanner.Pixel(0f, 0f)
        private var currentStroke: GestureDescription.StrokeDescription? = null
        private var pendingStartPoint: GesturePlanner.Pixel? = null

        fun apply(events: List<InputEvent>) {
            for (event in events) {
                when (event) {
                    is InputEvent.PointerMoveNormalized -> {
                        virtualU = if (event.u.isFinite()) event.u.coerceIn(0f, 1f) else 0f
                        virtualV = if (event.v.isFinite()) event.v.coerceIn(0f, 1f) else 0f
                        if (state.activeTouchId != null) appendMove(currentCursorPixels())
                    }
                    is InputEvent.PointerButton -> onPointerButton(event)
                    is InputEvent.Scroll -> onScroll(event.dx, event.dy)
                    is InputEvent.Touch -> onTouch(event)
                    is InputEvent.RawKey -> onRawKey(event)
                    is InputEvent.Ime -> Unit
                }
            }
        }

        fun onSessionDisconnected() {
            pendingStartPoint = null
            handle(state.cancel(dropPending = true))
        }

        private fun screenSize(): Pair<Int, Int> {
            val wm = getSystemService(WindowManager::class.java)
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
                val bounds = wm?.maximumWindowMetrics?.bounds
                if (bounds != null && bounds.width() > 0 && bounds.height() > 0) {
                    return bounds.width() to bounds.height()
                }
            }
            val dm = DisplayMetrics()
            @Suppress("DEPRECATION")
            wm?.defaultDisplay?.getRealMetrics(dm)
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
                TouchPhase.MOVE -> if (state.activeTouchId == event.id) appendMove(point)
                TouchPhase.UP -> if (state.activeTouchId == event.id) endTouch(event.id, point)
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
            val (w, h) = screenSize()
            val points = GesturePlanner.scrollPath(w, h, dx, dy) ?: return
            if (state.activeTouchId != null) cancelTouch()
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
            pendingStartPoint = point
            handle(state.begin(id))
        }

        private fun appendMove(point: GesturePlanner.Pixel) {
            val id = state.activeTouchId ?: return
            activeLast = point
            handle(state.move(id))
        }

        private fun endTouch(id: Int, point: GesturePlanner.Pixel) {
            if (state.activeTouchId != id) return
            activeLast = point
            handle(state.end(id))
        }

        private fun cancelTouch() {
            handle(state.cancel(dropPending = false))
        }

        private fun handle(next: TouchStateMachine.Next) {
            when (next) {
                is TouchStateMachine.Next.None -> Unit
                is TouchStateMachine.Next.Start -> {
                    val point = pendingStartPoint ?: activeLast
                    pendingStartPoint = null
                    activeLast = point
                    strokeEnd = point
                    val path = Path().apply {
                        moveTo(point.x, point.y)
                        lineTo(point.x + 0.5f, point.y)
                    }
                    val stroke = GestureDescription.StrokeDescription(path, 0, 1L, true)
                    currentStroke = stroke
                    dispatch(next.token, stroke)
                }
                is TouchStateMachine.Next.Continue -> {
                    val endPoint = activeLast
                    val path = when (next.kind) {
                        TouchStateMachine.Kind.MOVE, TouchStateMachine.Kind.END -> Path().apply {
                            moveTo(strokeEnd.x, strokeEnd.y)
                            lineTo(endPoint.x, endPoint.y)
                        }
                        TouchStateMachine.Kind.LIFT -> Path().apply {
                            moveTo(strokeEnd.x, strokeEnd.y)
                            lineTo(strokeEnd.x, strokeEnd.y)
                        }
                    }
                    val willContinue = next.kind == TouchStateMachine.Kind.MOVE
                    val duration = when (next.kind) {
                        TouchStateMachine.Kind.MOVE -> 20L
                        TouchStateMachine.Kind.END -> 16L
                        TouchStateMachine.Kind.LIFT -> 1L
                    }
                    val continued = currentStroke?.let {
                        runCatching { it.continueStroke(path, 0, duration, willContinue) }.getOrNull()
                    }
                    if (continued == null && next.kind == TouchStateMachine.Kind.LIFT) {
                        // Cannot continue the old stroke; do not synthesize an accidental tap.
                        currentStroke = null
                        handle(state.onGestureDone(next.token, false))
                        return
                    }
                    val stroke = continued
                        ?: GestureDescription.StrokeDescription(path, 0, duration, willContinue)
                    if (next.kind != TouchStateMachine.Kind.LIFT) strokeEnd = endPoint
                    currentStroke = if (willContinue) stroke else null
                    dispatch(next.token, stroke)
                }
            }
        }

        private fun dispatch(token: Long, stroke: GestureDescription.StrokeDescription) {
            val callback = object : GestureResultCallback() {
                override fun onCompleted(gestureDescription: GestureDescription?) {
                    handle(state.onGestureDone(token, true))
                }

                override fun onCancelled(gestureDescription: GestureDescription?) {
                    handle(state.onGestureDone(token, false))
                }
            }
            val dispatched = runCatching {
                dispatchGesture(
                    GestureDescription.Builder().addStroke(stroke).build(),
                    callback,
                    mainHandler,
                )
            }.getOrDefault(false)
            if (!dispatched) {
                currentStroke = null
                handle(state.onGestureDone(token, false))
            }
        }
    }
}
