package dev.rustmote.host

import android.view.KeyEvent
import android.view.inputmethod.EditorInfo
import dev.rustmote.bridge.ImeAction
import dev.rustmote.bridge.ImeOp
import dev.rustmote.bridge.InputEvent
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

private class FakeImeTarget : ImeTarget {
    val ops = ArrayList<String>()
    var editorActionResult = true
    var beforeCursor: String? = null

    override fun setComposingText(text: String) {
        ops.add("composing:$text")
    }

    override fun finishComposingText() {
        ops.add("finishComposing")
    }

    override fun commitText(text: String) {
        ops.add("commit:$text")
    }

    override fun deleteSurroundingText(units: Int) {
        ops.add("delete:$units")
    }

    override fun performEditorAction(action: Int): Boolean {
        ops.add("action:$action")
        return editorActionResult
    }

    override fun sendKeyEvent(action: Int, keyCode: Int) {
        ops.add("key:$action:$keyCode")
    }

    override fun textBeforeCursor(maxChars: Int): String? = beforeCursor
}

class ImeControllerTest {
    private fun controller(
        target: FakeImeTarget,
        imeOptions: Int = EditorInfo.IME_ACTION_NONE,
    ): ImeController = ImeController(target = { target }, editorOptions = { imeOptions })

    @Test
    fun emptyPreeditClearsComposingInsteadOfCommittingIt() {
        val target = FakeImeTarget()
        controller(target).apply(InputEvent.Ime(ImeOp.PREEDIT, "", 0))
        assertEquals(listOf("composing:", "finishComposing"), target.ops)
    }

    @Test
    fun nonEmptyPreeditSetsComposingAndCommitCommits() {
        val target = FakeImeTarget()
        controller(target).apply(InputEvent.Ime(ImeOp.PREEDIT, "Tiế", 3))
        controller(target).apply(InputEvent.Ime(ImeOp.COMMIT, "ếng Việt", 0))
        assertEquals(listOf("composing:Tiế", "commit:ếng Việt"), target.ops)
    }

    @Test
    fun deleteUsesUtf16UnitsOfVietnameseAndAstralText() {
        val target = FakeImeTarget()
        target.beforeCursor = "a🚀"
        controller(target).apply(InputEvent.Ime(ImeOp.DELETE, "", 2))
        assertEquals(listOf("delete:3"), target.ops)

        val vietnamese = FakeImeTarget()
        vietnamese.beforeCursor = "Tiếng Việt"
        controller(vietnamese).apply(InputEvent.Ime(ImeOp.DELETE, "", 5))
        assertEquals(listOf("delete:5"), vietnamese.ops)

        val fallback = FakeImeTarget()
        fallback.beforeCursor = null
        controller(fallback).apply(InputEvent.Ime(ImeOp.DELETE, "", 2))
        assertEquals(listOf("delete:2"), fallback.ops)
    }

    @Test
    fun enterOnPlainEditorSendsDownAndUpKeyEvents() {
        val target = FakeImeTarget()
        controller(target, EditorInfo.IME_ACTION_NONE).apply(InputEvent.Ime(ImeOp.EDITOR_ACTION, "", ImeAction.ENTER))
        assertEquals(
            listOf(
                "key:${KeyEvent.ACTION_DOWN}:${KeyEvent.KEYCODE_ENTER}",
                "key:${KeyEvent.ACTION_UP}:${KeyEvent.KEYCODE_ENTER}",
            ),
            target.ops,
        )
    }

    @Test
    fun enterUsesExplicitEditorActionAndRespectsNoEnterActionFlag() {
        val send = FakeImeTarget()
        controller(send, EditorInfo.IME_ACTION_SEND)
            .apply(InputEvent.Ime(ImeOp.EDITOR_ACTION, "", ImeAction.ENTER))
        assertEquals(listOf("action:${EditorInfo.IME_ACTION_SEND}"), send.ops)

        val flagged = FakeImeTarget()
        val options = EditorInfo.IME_ACTION_SEND or EditorInfo.IME_FLAG_NO_ENTER_ACTION
        controller(flagged, options).apply(InputEvent.Ime(ImeOp.EDITOR_ACTION, "", ImeAction.ENTER))
        assertEquals(
            listOf(
                "key:${KeyEvent.ACTION_DOWN}:${KeyEvent.KEYCODE_ENTER}",
                "key:${KeyEvent.ACTION_UP}:${KeyEvent.KEYCODE_ENTER}",
            ),
            flagged.ops,
        )
        assertNull(ImePlanner.explicitEnterAction(options))
        assertEquals(EditorInfo.IME_ACTION_SEND, ImePlanner.explicitEnterAction(EditorInfo.IME_ACTION_SEND))
        assertNull(ImePlanner.explicitEnterAction(EditorInfo.IME_ACTION_UNSPECIFIED))
    }

    @Test
    fun doneFallbackSendsBothDownAndUpKeyEvents() {
        val target = FakeImeTarget()
        target.editorActionResult = false
        controller(target).apply(InputEvent.Ime(ImeOp.EDITOR_ACTION, "", ImeAction.DONE))
        assertEquals(
            listOf(
                "action:${EditorInfo.IME_ACTION_DONE}",
                "key:${KeyEvent.ACTION_DOWN}:${KeyEvent.KEYCODE_ENTER}",
                "key:${KeyEvent.ACTION_UP}:${KeyEvent.KEYCODE_ENTER}",
            ),
            target.ops,
        )

        val handled = FakeImeTarget()
        handled.editorActionResult = true
        controller(handled).apply(InputEvent.Ime(ImeOp.EDITOR_ACTION, "", ImeAction.DONE))
        assertEquals(listOf("action:${EditorInfo.IME_ACTION_DONE}"), handled.ops)
    }

    @Test
    fun tabCommitsTabAndOtherActionsDispatch() {
        val target = FakeImeTarget()
        val c = controller(target)
        c.apply(InputEvent.Ime(ImeOp.EDITOR_ACTION, "", ImeAction.TAB))
        c.apply(InputEvent.Ime(ImeOp.EDITOR_ACTION, "", ImeAction.NEXT))
        c.apply(InputEvent.Ime(ImeOp.EDITOR_ACTION, "", ImeAction.SEARCH))
        c.apply(InputEvent.Ime(ImeOp.EDITOR_ACTION, "", ImeAction.SEND))
        assertEquals(
            listOf(
                "commit:\t",
                "action:${EditorInfo.IME_ACTION_NEXT}",
                "action:${EditorInfo.IME_ACTION_SEARCH}",
                "action:${EditorInfo.IME_ACTION_SEND}",
            ),
            target.ops,
        )
    }
}

class HostThreadingTest {
    @Test
    fun mainThreadDispatcherRunsInlineOnMainAndPostsOffMain() {
        var inline = 0
        MainThreadDispatcher.dispatch(isMainThread = true, post = { inline++ }) { inline += 10 }
        assertEquals(10, inline)

        var posted = 0
        var ran = 0
        MainThreadDispatcher.dispatch(isMainThread = false, post = { posted++; it() }) { ran += 1 }
        assertEquals(1, posted)
        assertEquals(1, ran)
    }

    @Test
    fun sessionGateGatesInputUntilSessionConnected() {
        SessionGate.reset()
        assertFalse(SessionGate.allowsInput())
        assertTrue(SessionGate.onSession(dev.rustmote.bridge.SessionKind.CONNECTED))
        assertTrue(SessionGate.allowsInput())
        assertFalse(SessionGate.onSession(dev.rustmote.bridge.SessionKind.DISCONNECTED))
        assertFalse(SessionGate.allowsInput())
    }
}
