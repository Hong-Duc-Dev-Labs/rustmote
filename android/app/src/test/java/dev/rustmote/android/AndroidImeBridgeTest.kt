package dev.rustmote.android

import dev.rustmote.bridge.ImeAction
import org.junit.Assert.assertEquals
import org.junit.Test

class AndroidImeBridgeTest {
    @Test
    fun vietnameseTelexAndModifierShortcutsWorkInParallel() {
        val bridge = AndroidImeBridge()

        // Simulate Gboard/Labankey Vietnamese Telex composition + commit + backspace fix
        bridge.onSetComposingText("Tiế")
        assertEquals("Tiế", bridge.preeditText())
        bridge.onCommitText("Tiếng ")
        bridge.onCommitText("Viet")
        bridge.onDeleteSurroundingText(3)
        bridge.onCommitText("iệt có dấu ă â đ ê ô ơ ư")
        assertEquals("Tiếng Việt có dấu ă â đ ê ô ơ ư", bridge.committedText())

        // Activate on-screen Ctrl toggle -> next letter emits RawShortcut without mutating text
        bridge.ctrlSticky = true
        bridge.onCommitText("c")
        assertEquals("Tiếng Việt có dấu ă â đ ê ô ơ ư", bridge.committedText())
        assertEquals(
            AndroidRemoteEvent.RawShortcut(key = "C", ctrl = true, alt = false, meta = false),
            bridge.drainEvents().last(),
        )
    }

    @Test
    fun drainEventsClearsConsumedEventsAndForwardsEditorActions() {
        val bridge = AndroidImeBridge()
        bridge.onCommitText("a")
        bridge.onEditorAction(ImeAction.ENTER)
        val drained = bridge.drainEvents()
        assertEquals(
            listOf(AndroidRemoteEvent.Commit("a"), AndroidRemoteEvent.EditorAction(ImeAction.ENTER)),
            drained,
        )
        // A second drain must not replay already-delivered events.
        assertEquals(emptyList<AndroidRemoteEvent>(), bridge.drainEvents())
        assertEquals("a", bridge.committedText())
    }
}
