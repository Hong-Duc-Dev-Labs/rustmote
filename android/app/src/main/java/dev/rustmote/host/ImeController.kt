package dev.rustmote.host

import android.view.KeyEvent
import android.view.inputmethod.EditorInfo
import dev.rustmote.bridge.ImeAction
import dev.rustmote.bridge.ImeOp
import dev.rustmote.bridge.InputEvent

/** Minimal editor surface used by [ImeController] (fakeable in JVM tests). */
interface ImeTarget {
    fun setComposingText(text: String)
    fun finishComposingText()
    fun commitText(text: String)
    fun deleteSurroundingText(units: Int)
    fun performEditorAction(action: Int): Boolean
    fun sendKeyEvent(action: Int, keyCode: Int)
    fun textBeforeCursor(maxChars: Int): String?
}

/** Pure editor-action planning helpers for the virtual IME. */
object ImePlanner {
    /**
     * Editor action to run for `ImeAction.ENTER`, or `null` when hardware
     * Enter key events (DOWN + UP) should be injected instead.
     */
    fun explicitEnterAction(imeOptions: Int): Int? {
        if (imeOptions and EditorInfo.IME_FLAG_NO_ENTER_ACTION != 0) return null
        val action = imeOptions and EditorInfo.IME_MASK_ACTION
        return if (action == EditorInfo.IME_ACTION_NONE || action == EditorInfo.IME_ACTION_UNSPECIFIED) {
            null
        } else {
            action
        }
    }
}

/**
 * Translates remote `ImeEvent`s into `InputConnection` operations.
 *
 * Fixes: ENTER always reaches the editor (KEYCODE_ENTER DOWN + UP when no
 * explicit editor action is set), DONE fallback sends both DOWN and UP, and an
 * empty PREEDIT clears the composing span with `setComposingText("")` before
 * `finishComposingText()` (which alone *commits* the span).
 */
class ImeController(
    private val target: () -> ImeTarget?,
    private val editorOptions: () -> Int,
) {
    fun apply(event: InputEvent.Ime) {
        val editor = target() ?: return
        when (event.op) {
            ImeOp.PREEDIT -> applyPreedit(editor, event.text)
            ImeOp.COMMIT -> if (event.text.isNotEmpty()) editor.commitText(event.text)
            ImeOp.DELETE -> deleteBackward(editor, event.arg)
            ImeOp.EDITOR_ACTION -> performEditorAction(editor, event.arg)
        }
    }

    private fun applyPreedit(editor: ImeTarget, text: String) {
        if (text.isEmpty()) {
            editor.setComposingText("")
            editor.finishComposingText()
        } else {
            editor.setComposingText(text)
        }
    }

    private fun deleteBackward(editor: ImeTarget, count: Int) {
        if (count <= 0) return
        val before = editor.textBeforeCursor(minOf(count * 3 + 8, 256))
        val units = if (before != null) {
            ImeTextOps.utf16UnitsToDelete(before, count)
        } else {
            ImeTextOps.fallbackUnits(count)
        }
        editor.deleteSurroundingText(if (units > 0) units else count)
    }

    private fun performEditorAction(editor: ImeTarget, action: Int) {
        when (action) {
            ImeAction.ENTER -> {
                val explicit = ImePlanner.explicitEnterAction(editorOptions())
                if (explicit == null || !editor.performEditorAction(explicit)) {
                    sendEnter(editor)
                }
            }
            ImeAction.TAB -> editor.commitText("\t")
            ImeAction.DONE -> {
                if (!editor.performEditorAction(EditorInfo.IME_ACTION_DONE)) sendEnter(editor)
            }
            ImeAction.NEXT -> editor.performEditorAction(EditorInfo.IME_ACTION_NEXT)
            ImeAction.SEARCH -> editor.performEditorAction(EditorInfo.IME_ACTION_SEARCH)
            ImeAction.SEND -> editor.performEditorAction(EditorInfo.IME_ACTION_SEND)
        }
    }

    private fun sendEnter(editor: ImeTarget) {
        editor.sendKeyEvent(KeyEvent.ACTION_DOWN, KeyEvent.KEYCODE_ENTER)
        editor.sendKeyEvent(KeyEvent.ACTION_UP, KeyEvent.KEYCODE_ENTER)
    }
}
