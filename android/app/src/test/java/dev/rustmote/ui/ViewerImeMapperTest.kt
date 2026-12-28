package dev.rustmote.ui

import android.view.KeyEvent
import android.view.inputmethod.EditorInfo
import dev.rustmote.bridge.ImeAction
import org.junit.Assert.assertEquals
import org.junit.Test

class ViewerImeMapperTest {
    @Test
    fun backspaceAndEnterKeyEventsMapToRemoteActions() {
        assertEquals(
            ViewerImeMapper.Action.Delete,
            ViewerImeMapper.forKeyEvent(KeyEvent.KEYCODE_DEL, KeyEvent.ACTION_DOWN),
        )
        assertEquals(
            ViewerImeMapper.Action.EditorAction(ImeAction.ENTER),
            ViewerImeMapper.forKeyEvent(KeyEvent.KEYCODE_ENTER, KeyEvent.ACTION_DOWN),
        )
        assertEquals(
            ViewerImeMapper.Action.EditorAction(ImeAction.ENTER),
            ViewerImeMapper.forKeyEvent(KeyEvent.KEYCODE_NUMPAD_ENTER, KeyEvent.ACTION_DOWN),
        )
        assertEquals(
            ViewerImeMapper.Action.EditorAction(ImeAction.TAB),
            ViewerImeMapper.forKeyEvent(KeyEvent.KEYCODE_TAB, KeyEvent.ACTION_DOWN),
        )
        // Key-up must not double-forward.
        assertEquals(
            ViewerImeMapper.Action.None,
            ViewerImeMapper.forKeyEvent(KeyEvent.KEYCODE_DEL, KeyEvent.ACTION_UP),
        )
        assertEquals(
            ViewerImeMapper.Action.None,
            ViewerImeMapper.forKeyEvent(KeyEvent.KEYCODE_ENTER, KeyEvent.ACTION_UP),
        )
        assertEquals(
            ViewerImeMapper.Action.None,
            ViewerImeMapper.forKeyEvent(KeyEvent.KEYCODE_A, KeyEvent.ACTION_DOWN),
        )
    }

    @Test
    fun editorActionsMapToWireTags() {
        assertEquals(ImeAction.DONE, ViewerImeMapper.forEditorAction(EditorInfo.IME_ACTION_DONE))
        assertEquals(ImeAction.NEXT, ViewerImeMapper.forEditorAction(EditorInfo.IME_ACTION_NEXT))
        assertEquals(ImeAction.SEARCH, ViewerImeMapper.forEditorAction(EditorInfo.IME_ACTION_SEARCH))
        assertEquals(ImeAction.SEND, ViewerImeMapper.forEditorAction(EditorInfo.IME_ACTION_SEND))
        assertEquals(ImeAction.DONE, ViewerImeMapper.forEditorAction(EditorInfo.IME_ACTION_GO))
        assertEquals(ImeAction.ENTER, ViewerImeMapper.forEditorAction(EditorInfo.IME_ACTION_NONE))
        assertEquals(ImeAction.ENTER, ViewerImeMapper.forEditorAction(EditorInfo.IME_ACTION_UNSPECIFIED))
    }
}
