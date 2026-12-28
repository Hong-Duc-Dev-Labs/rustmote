package dev.rustmote.host

import android.content.ComponentName
import android.content.Context
import android.content.Intent
import android.inputmethodservice.InputMethodService
import android.os.Handler
import android.os.Looper
import android.provider.Settings
import android.text.InputType
import android.view.Gravity
import android.view.View
import android.view.inputmethod.EditorInfo
import android.view.inputmethod.InputConnection
import android.view.inputmethod.InputMethodManager
import android.widget.LinearLayout
import android.widget.TextView
import dev.rustmote.bridge.ImeOp
import dev.rustmote.bridge.InputEvent

/** Runs [block] immediately on the main thread, or posts it through [post]. */
object MainThreadDispatcher {
    fun dispatch(isMainThread: Boolean, post: (() -> Unit) -> Unit, block: () -> Unit) {
        if (isMainThread) block() else post(block)
    }
}

/** Onboarding helpers for the Rustmote virtual IME. */
object ImeSetup {
    fun rustmoteImeId(context: Context): String =
        ComponentName(context, RustmoteImeService::class.java).flattenToShortString()

    fun isRustmoteSelected(context: Context): Boolean {
        // Android 14+ restricts some Settings.Secure IME keys for targetSdk 34+;
        // never let the onboarding status check crash the host screen.
        val current = runCatching {
            Settings.Secure.getString(context.contentResolver, Settings.Secure.DEFAULT_INPUT_METHOD)
        }.getOrNull() ?: return false
        val full = ComponentName(context, RustmoteImeService::class.java).flattenToString()
        val short = rustmoteImeId(context)
        return current.equals(full, true) || current.equals(short, true)
    }

    fun isEnabledInSettings(context: Context): Boolean = runCatching {
        val manager = context.getSystemService(InputMethodManager::class.java) ?: return false
        manager.enabledInputMethodList.any { info ->
            info.packageName == context.packageName &&
                (info.id.contains("RustmoteImeService") || info.id == rustmoteImeId(context))
        }
    }.getOrDefault(false)

    /** 1-tap system IME picker sheet (non-system apps cannot force-activate an IME). */
    fun showPicker(context: Context) {
        runCatching {
            context.getSystemService(InputMethodManager::class.java)?.showInputMethodPicker()
        }
    }

    fun openInputMethodSettings(context: Context) {
        runCatching {
            context.startActivity(
                Intent(Settings.ACTION_INPUT_METHOD_SETTINGS)
                    .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK),
            )
        }
    }
}

/**
 * Virtual Vietnamese IME: applies remote `ImeEvent::Commit`,
 * `DeleteBackward` and `EditorAction` from the paired PC into the focused
 * app via the standard `InputConnection` (zero ADB/root).
 */
class RustmoteImeService : InputMethodService() {
    companion object {
        @Volatile
        var instance: RustmoteImeService? = null
            private set
    }

    private val mainHandler = Handler(Looper.getMainLooper())
    private var pendingRestore: Runnable? = null

    private val target = object : ImeTarget {
        override fun setComposingText(text: String) {
            currentInputConnection?.setComposingText(text, 1)
        }

        override fun finishComposingText() {
            currentInputConnection?.finishComposingText()
        }

        override fun commitText(text: String) {
            currentInputConnection?.commitText(text, 1)
        }

        override fun deleteSurroundingText(units: Int) {
            currentInputConnection?.deleteSurroundingText(units, 0)
        }

        override fun performEditorAction(action: Int): Boolean =
            currentInputConnection?.performEditorAction(action) == true

        override fun sendKeyEvent(action: Int, keyCode: Int) {
            currentInputConnection?.sendKeyEvent(android.view.KeyEvent(action, keyCode))
        }

        override fun textBeforeCursor(maxChars: Int): String? = runCatching {
            currentInputConnection?.getTextBeforeCursor(maxChars, 0)?.toString()
        }.getOrNull()
    }

    private val controller = ImeController(
        target = { currentInputConnection?.let { target } },
        editorOptions = { currentInputEditorInfo?.imeOptions ?: EditorInfo.IME_ACTION_NONE },
    )

    override fun onCreate() {
        super.onCreate()
        instance = this
        HostEventBus.ime = this
    }

    override fun onDestroy() {
        if (HostEventBus.ime === this) HostEventBus.ime = null
        if (instance === this) instance = null
        super.onDestroy()
    }

    override fun onEvaluateFullscreenMode(): Boolean = false

    override fun onCreateInputView(): View {
        val container = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = Gravity.CENTER
            setPadding(24, 16, 24, 16)
            setBackgroundColor(0xEE1E1E1E.toInt())
        }
        val banner = TextView(this).apply {
            text = "Rustmote Remote Keyboard Active — Tap to switch back"
            setTextColor(0xFFFFFFFF.toInt())
            textSize = 15f
            inputType = InputType.TYPE_NULL
            setOnClickListener { restorePreviousInputMethod() }
        }
        container.addView(banner)
        return container
    }

    /** Entry point from `HostEventBus` (bridge pump thread). */
    fun onImeEvents(events: List<InputEvent.Ime>) {
        if (events.isEmpty()) return
        mainHandler.post { for (event in events) controller.apply(event) }
    }

    /** Drop queued input and restore the user's keyboard on session end. */
    fun onSessionDisconnected() {
        mainHandler.removeCallbacksAndMessages(null)
        pendingRestore = null
        restorePreviousInputMethod()
    }

    /** Restore the user's previous keyboard (Gboard/Labankey) on session end. */
    fun restorePreviousInputMethod() {
        if (Looper.myLooper() != Looper.getMainLooper()) {
            pendingRestore?.let(mainHandler::removeCallbacks)
            val runnable = Runnable { restorePreviousInputMethod() }
            pendingRestore = runnable
            mainHandler.post(runnable)
            return
        }
        pendingRestore = null
        val token = window?.window?.attributes?.token ?: return
        val manager = getSystemService(InputMethodManager::class.java) ?: return
        runCatching { manager.switchToLastInputMethod(token) }
    }
}
