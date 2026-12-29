package dev.rustmote.bridge

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class TransferRowTest {
    @Test fun decodesActiveAndConfirmRows() {
        val rows = TransferRow.decode(
            "7\t3\t1\t1\t1048576\t4194304\tvideo.mp4\n" +
                "9\t3\t0\t3\t512\t1024\tnotes.txt\n" +
                "bad\n" +
                "4\t3\t1\t9\t0\t0\tbad-state",
        )
        assertEquals(2, rows.size)
        val incoming = rows[0]
        assertTrue(incoming.incoming)
        assertTrue(incoming.needsDecision)
        assertEquals(0.25f, incoming.progress, 0.001f)
        assertEquals("video.mp4", incoming.name)
        val outgoing = rows[1]
        assertFalse(outgoing.incoming)
        assertFalse(outgoing.finished)
        assertEquals("512 B / 1.0 KB", outgoing.sizeLabel())
    }

    @Test fun finishedAndFailedStatesAreReported() {
        val complete = TransferRow.decode("1\t3\t1\t5\t10\t10\ta.bin").single()
        assertTrue(complete.finished)
        assertEquals(1f, complete.progress, 0f)
        val failed = TransferRow.decode("2\t3\t1\t6\t10\t10\ta.bin").single()
        assertTrue(failed.finished)
        assertEquals("Failed", failed.statusLabel())
    }

    @Test fun zeroTotalNeverDividesByZero() {
        val row = TransferRow.decode("1\t3\t0\t0\t0\t0\tempty.bin").single()
        assertEquals(0f, row.progress, 0f)
        assertEquals("Hashing…", row.statusLabel())
    }
}
