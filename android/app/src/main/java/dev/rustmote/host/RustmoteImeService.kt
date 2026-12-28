package dev.rustmote.host

import android.content.ComponentName
import android.content.Context
import android.content.Intent
import android.inputmethodservice.InputMethodService
import android.provider.Settings
import android.text.InputType
import android.view.Gravity
import android.view.KeyEvent
import android.view.View
import android.view.inputmethod.EditorInfo
import android.view.inputmethod.InputConnection
import android.view.inputmethod.InputMethodManager
import android.widget.LinearLayout
import android.widget.TextView
import dev.rustmote.bridge.ImeAction
import dev.rustmote.bridge.ImeOp
import dev.rustmote.bridge.InputEvent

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

    private val mainHandler = android.os.Handler(android.os.Looper.getMainLooper())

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
        mainHandler.post { for (event in events) applyImeEvent(event) }
    }

    private fun applyImeEvent(event: InputEvent.Ime) {
        val connection: InputConnection = currentInputConnection ?: return
        when (event.op) {
            ImeOp.PREEDIT -> {
                if (event.text.isEmpty()) {
                    connection.finishComposingText()
                } else {
                    connection.setComposingText(event.text, 1)
                }
            }
            ImeOp.COMMIT -> {
                if (event.text.isNotEmpty()) connection.commitText(event.text, 1)
            }
            ImeOp.DELETE -> deleteBackward(connection, event.arg)
            ImeOp.EDITOR_ACTION -> performEditorAction(connection, event.arg)
        }
    }

    private fun deleteBackward(connection: InputConnection, count: Int) {
        if (count <= 0) return
        val before = runCatching {
            connection.getTextBeforeCursor(minOf(count * 3 + 8, 256), 0)?.toString()
        }.getOrNull()
        val units = if (before != null) {
            ImeTextOps.utf16UnitsToDelete(before, count)
        } else {
            ImeTextOps.fallbackUnits(count)
        }
        if (units > 0) {
            connection.deleteSurroundingText(units, 0)
        } else {
            connection.deleteSurroundingText(count, 0)
        }
    }

    private fun performEditorAction(connection: InputConnection, action: Int) {
        when (action) {
            ImeAction.ENTER -> {
                if (!connection.performEditorAction(EditorInfo.IME_ACTION_NONE)) {
                    connection.sendKeyEvent(KeyEvent(KeyEvent.ACTION_DOWN, KeyEvent.KEYCODE_ENTER))
                    connection.sendKeyEvent(KeyEvent(KeyEvent.ACTION_UP, KeyEvent.KEYCODE_ENTER))
                }
            }
            ImeAction.TAB -> connection.commitText("\t", 1)
            ImeAction.DONE ->
                if (!connection.performEditorAction(EditorInfo.IME_ACTION_DONE)) {
                    connection.sendKeyEvent(KeyEvent(KeyEvent.ACTION_DOWN, KeyEvent.KEYCODE_ENTER))
                }
            ImeAction.NEXT -> connection.performEditorAction(EditorInfo.IME_ACTION_NEXT)
            ImeAction.SEARCH -> connection.performEditorAction(EditorInfo.IME_ACTION_SEARCH)
            ImeAction.SEND -> connection.performEditorAction(EditorInfo.IME_ACTION_SEND)
        }
    }

    /** Restore the user's previous keyboard (Gboard/Labankey) on session end. */
    fun restorePreviousInputMethod() {
        val token = window?.window?.attributes?.token ?: return
        val manager = getSystemService(InputMethodManager::class.java) ?: return
        runCatching { manager.switchToLastInputMethod(token) }
    }
}
