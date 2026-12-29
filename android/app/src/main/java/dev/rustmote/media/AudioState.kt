package dev.rustmote.media

/** Low byte mirrors session_audio.rs. The remaining bits bind actions to a session. */
@JvmInline
value class AudioState(val packed: Long) {
    val id get() = packed ushr 8
    val available get() = id != 0L && packed and 1L != 0L
    val speaker get() = available && packed and 2L != 0L
    val microphone get() = available && packed and 4L != 0L
    val system get() = available && host && packed and 8L != 0L
    val playback get() = speaker && packed and 16L != 0L
    val host get() = packed and 32L != 0L

    // Video consent also applies to peers which did not negotiate audio.
    fun ownsProjection(request: Long): Boolean = host && request != 0L && id == request

    fun acceptsMicResult(request: Long, permission: Boolean): Boolean =
        permission && request != 0L && id == request && available && !microphone
}
