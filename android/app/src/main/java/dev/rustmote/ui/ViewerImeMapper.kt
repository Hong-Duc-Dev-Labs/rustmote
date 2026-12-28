package dev.rustmote.ui

import android.view.KeyEvent
import android.view.inputmethod.EditorInfo
import dev.rustmote.bridge.ImeAction

/**
 * Pure mapping of soft-keyboard key events / editor actions to wire
 * `ImeOp`s (JVM-testable). Gboard/Labankey send Backspace/Enter through
 * `sendKeyEvent`/`performEditorAction` when no composing span is active.
 */
object ViewerImeMapper {
    sealed class Action {
        object Delete : Action()
        data class EditorAction(val imeAction: Int) : Action()
        object None : Action()
    }

    /** Maps a `KeyEvent` to a remote action; only `ACTION_DOWN` produces one. */
    fun forKeyEvent(keyCode: Int, keyAction: Int): Action {
        if (keyAction != KeyEvent.ACTION_DOWN) return Action.None
        return when (keyCode) {
            KeyEvent.KEYCODE_DEL -> Action.Delete
            KeyEvent.KEYCODE_ENTER, KeyEvent.KEYCODE_NUMPAD_ENTER ->
                Action.EditorAction(ImeAction.ENTER)
            KeyEvent.KEYCODE_TAB -> Action.EditorAction(ImeAction.TAB)
            else -> Action.None
        }
    }

    /** Maps `EditorInfo.IME_ACTION_*` to the wire `ImeAction` tag. */
    fun forEditorAction(editorAction: Int): Int = when (editorAction) {
        EditorInfo.IME_ACTION_DONE -> ImeAction.DONE
        EditorInfo.IME_ACTION_NEXT -> ImeAction.NEXT
        EditorInfo.IME_ACTION_SEARCH -> ImeAction.SEARCH
        EditorInfo.IME_ACTION_SEND -> ImeAction.SEND
        EditorInfo.IME_ACTION_GO -> ImeAction.DONE
        else -> ImeAction.ENTER
    }
}
