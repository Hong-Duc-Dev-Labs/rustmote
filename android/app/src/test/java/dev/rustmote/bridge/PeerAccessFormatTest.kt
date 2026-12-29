package dev.rustmote.bridge

import org.junit.Assert.assertEquals
import org.junit.Test

class PeerAccessFormatTest {
    @Test fun longEndpointIsShortenedToEightAndSixCharacters() {
        val endpoint = "a1b2c3d4e5f6a7b8c9d0e1f2a3b4c5d6e7f8"
        assertEquals(36, endpoint.length)
        assertEquals("a1b2c3d4\u2026d6e7f8", PeerAccess.shortEndpoint(endpoint))
    }

    @Test fun shortEndpointIsLeftIntact() {
        assertEquals("", PeerAccess.shortEndpoint(""))
        assertEquals("abc", PeerAccess.shortEndpoint("abc"))
        // 8 + 6 characters plus the ellipsis would be no shorter than the input.
        assertEquals("12345678901234", PeerAccess.shortEndpoint("12345678901234"))
        assertEquals("123456789012345", PeerAccess.shortEndpoint("123456789012345"))
    }

    @Test fun endpointIsTrimmedAndShortenedWithCustomSides() {
        assertEquals("abcdefgh\u2026uvwxyz", PeerAccess.shortEndpoint("  abcdefghijklmnopqrstuvwxyz  "))
        assertEquals("abcd\u2026yz", PeerAccess.shortEndpoint("abcdefghijklmnopqrstuvwxyz", 4, 2))
    }

    @Test fun permissionSummaryCountsOnlyTheSevenKnownBits() {
        assertEquals("0 of 7 permissions", PeerAccess.permissionSummary(0))
        assertEquals("4 of 7 permissions", PeerAccess.permissionSummary(PeerAccess.DEFAULT_PAIRED))
        assertEquals("7 of 7 permissions", PeerAccess.permissionSummary(0x7F))
        // Bits the Android UI does not expose are ignored.
        assertEquals("1 of 7 permissions", PeerAccess.permissionSummary(PeerAccess.VIEW or 0x80))
        assertEquals(1, PeerAccess.grantedPermissions(PeerAccess.VIEW))
        assertEquals(
            7,
            PeerAccess.grantedPermissions(
                PeerAccess.VIEW or PeerAccess.CONTROL or PeerAccess.DISPLAY or
                    PeerAccess.CLIPBOARD or PeerAccess.AUDIO or
                    PeerAccess.FILE_TRANSFER or PeerAccess.UNATTENDED,
            ),
        )
    }

    @Test fun decodeRejectsMasksOutsideTheSevenKnownBits() {
        val rows = PeerAccess.decode(
            "a\t0\tZero\n" +
                "b\t127\tFull\n" +
                "c\t128\tTooHigh\n" +
                "d\t-1\tNegative\n" +
                "e\t\tEmpty\n" +
                "f\t127\tWithTabs\tignored",
        )
        assertEquals(listOf("a", "b", "f"), rows.map { it.endpoint })
        assertEquals(0, rows[0].bits)
        assertEquals(127, rows[1].bits)
        assertEquals("WithTabs\tignored", rows[2].name)
    }

    @Test fun everyGrantedBitIsReversible() {
        val all = PeerAccess("ep", PeerAccess.ALL_PERMISSIONS_MASK, "peer")
        val cleared = listOf(
            PeerAccess.VIEW,
            PeerAccess.CONTROL,
            PeerAccess.DISPLAY,
            PeerAccess.CLIPBOARD,
            PeerAccess.AUDIO,
            PeerAccess.FILE_TRANSFER,
            PeerAccess.UNATTENDED,
        ).fold(all) { peer, bit -> peer.withPermission(bit, false) }
        assertEquals(0, cleared.bits)
        assertEquals("0 of 7 permissions", PeerAccess.permissionSummary(cleared.bits))
    }
}
