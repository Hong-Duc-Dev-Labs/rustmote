package dev.rustmote.bridge

import org.junit.Assert.assertEquals
import org.junit.Test

class PeerAccessTest {
    @Test fun newPrivilegesAreOptInAndDoNotOverwriteV1Bits() {
        val peer = PeerAccess.decode("a\t15\tMáy tính\nb\t64\tphone").first()
        assertEquals(PeerAccess.DEFAULT_PAIRED, peer.bits)
        assertEquals("Máy tính", peer.name)
        val enabled = peer.withPermission(PeerAccess.AUDIO, true)
            .withPermission(PeerAccess.FILE_TRANSFER, true)
            .withPermission(PeerAccess.UNATTENDED, true)
        assertEquals(127, enabled.bits)
        assertEquals(111, enabled.withPermission(PeerAccess.AUDIO, false).bits)
        assertEquals(emptyList<PeerAccess>(), PeerAccess.decode("x\t128\tbad\nbad\n\t1\tbad"))
    }
}
