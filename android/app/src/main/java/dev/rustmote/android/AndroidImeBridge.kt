package dev.rustmote.android

/**
 * Platform-neutral UTF-8 IME + modifier shortcut bridge mirroring `rustmote-core`'s
 * `ImeEvent` and `InputEvent::RawKey` contract for Android Gboard / Labankey Telex +
 * on-screen modifier toggles (Ctrl / Alt / Win).
 */
sealed class AndroidRemoteEvent {
    data class Preedit(val text: String, val cursor: Int) : AndroidRemoteEvent()
    data class Commit(val text: String) : AndroidRemoteEvent()
    data class DeleteBackward(val count: Int) : AndroidRemoteEvent()
    data class RawShortcut(
        val key: String,
        val ctrl: Boolean,
        val alt: Boolean,
        val meta: Boolean,
    ) : AndroidRemoteEvent()
}

class AndroidImeBridge {
    var ctrlSticky: Boolean = false
    var altSticky: Boolean = false
    var metaSticky: Boolean = false

    private val emitted = mutableListOf<AndroidRemoteEvent>()
    private val committed = StringBuilder()
    private var preedit: String = ""

    fun events(): List<AndroidRemoteEvent> = emitted.toList()
    fun committedText(): String = committed.toString()
    fun preeditText(): String = preedit

    fun onSetComposingText(text: CharSequence) {
        preedit = text.toString()
        emitted += AndroidRemoteEvent.Preedit(preedit, preedit.length)
    }

    fun onCommitText(text: CharSequence) {
        val str = text.toString()
        if (str.isEmpty()) return

        // If an on-screen modifier toggle is active for a single-letter shortcut, emit RawShortcut.
        if ((ctrlSticky || altSticky || metaSticky) && str.length == 1) {
            emitted += AndroidRemoteEvent.RawShortcut(
                key = str.uppercase(),
                ctrl = ctrlSticky,
                alt = altSticky,
                meta = metaSticky,
            )
            ctrlSticky = false
            altSticky = false
            metaSticky = false
            return
        }

        preedit = ""
        committed.append(str)
        emitted += AndroidRemoteEvent.Commit(str)
    }

    fun onDeleteSurroundingText(beforeLength: Int) {
        if (beforeLength <= 0) return
        emitted += AndroidRemoteEvent.DeleteBackward(beforeLength)
        var remaining = beforeLength
        while (remaining > 0 && preedit.isNotEmpty()) {
            preedit = preedit.dropLast(1)
            remaining -= 1
        }
        while (remaining > 0 && committed.isNotEmpty()) {
            committed.deleteCharAt(committed.length - 1)
            remaining -= 1
        }
    }
}
