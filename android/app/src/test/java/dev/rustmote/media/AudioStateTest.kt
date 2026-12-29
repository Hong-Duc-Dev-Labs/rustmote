package dev.rustmote.media

import org.junit.Assert.*
import org.junit.Test

class AudioStateTest {
    @Test fun videoConsentIsHostOnlyAndBoundToOneSession() {
        val videoOnly = AudioState((9L shl 8) or 32L)
        assertFalse(videoOnly.available)
        assertTrue(videoOnly.ownsProjection(9L))
        assertFalse(videoOnly.ownsProjection(10L))
        assertFalse(AudioState(9L shl 8).ownsProjection(9L))
        assertFalse(AudioState(32L).ownsProjection(0L))
    }

    @Test fun muteGrantRevokeAndSessionReplacement() {
        val muted = AudioState((7L shl 8) or 3L)
        assertFalse(muted.microphone)
        assertTrue(muted.speaker)
        assertFalse(muted.acceptsMicResult(7L, false))
        assertFalse(muted.acceptsMicResult(6L, true))
        assertTrue(muted.acceptsMicResult(7L, true))
        val live = AudioState((7L shl 8) or 63L)
        assertTrue(live.host && live.microphone && live.system && live.playback)
        assertFalse(live.acceptsMicResult(7L, true))
        val revoked = AudioState((7L shl 8) or 62L)
        assertFalse(revoked.microphone || revoked.playback || revoked.system)
        assertFalse(revoked.acceptsMicResult(7L, true))
        assertFalse(AudioState(255).available)
    }
}
