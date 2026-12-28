package dev.rustmote.bridge

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test
import java.io.ByteArrayOutputStream
import java.nio.ByteBuffer
import java.nio.ByteOrder

/**
 * Pins the Kotlin codec to the exact little-endian layout emitted by
 * `crates/rustmote-android-bridge/src/events.rs`.
 */
class BridgeProtocolTest {
    private class Rec {
        val out = ByteArrayOutputStream()

        fun u8(v: Int) = apply { out.write(v and 0xFF) }
        fun u16(v: Int) = apply {
            out.write(v and 0xFF)
            out.write((v ushr 8) and 0xFF)
        }
        fun i32(v: Int) = apply {
            val b = ByteBuffer.allocate(4).order(ByteOrder.LITTLE_ENDIAN).putInt(v).array()
            out.write(b)
        }
        fun i64(v: Long) = apply {
            val b = ByteBuffer.allocate(8).order(ByteOrder.LITTLE_ENDIAN).putLong(v).array()
            out.write(b)
        }
        fun f32(v: Float) = apply { i32(java.lang.Float.floatToRawIntBits(v)) }
        fun str(v: String) = apply {
            val bytes = v.toByteArray(Charsets.UTF_8)
            u16(bytes.size)
            out.write(bytes)
        }
        fun record(kind: Int, body: Rec): ByteArray {
            val payload = body.out.toByteArray()
            return Rec().u8(kind).u16(payload.size).also { it.out.write(payload) }.out.toByteArray()
        }
        fun bytes(): ByteArray = out.toByteArray()
    }

    private fun parse(vararg records: ByteArray): List<BridgeEvent> {
        val joined = records.fold(ByteArray(0)) { acc, r -> acc + r }
        val buffer = ByteBuffer.allocateDirect(joined.size).apply { put(joined); position(0) }
        return BridgeProtocol.parseEvents(buffer, joined.size)
    }

    private fun record(kind: Int, body: Rec): ByteArray = Rec().record(kind, body)

    @Test
    fun decodesEveryRustEventRecord() {
        val topology = Rec().let { b ->
            b.i64(3)
            b.u8(2)
            b.u16(2)
            b.u8(1).str("DELL").i32(-1920).i32(0).i32(1920).i32(1080).f32(1.5f).i32(60_000).u8(0).u8(0)
            b.u8(2).str("LAPTOP").i32(0).i32(0).i32(2560).i32(1440).f32(1.5f).i32(144_000).u8(1).u8(0)
            b
        }
        val inputBody = Rec().let { b ->
            b.i64(77)
            b.u16(2)
            b.u8(InputTag.TOUCH).i32(3).u8(TouchPhase.MOVE).u8(2).f32(0.25f).f32(0.75f)
            b.u8(InputTag.IME).u8(ImeOp.COMMIT).str("Tiếng Việt có dấu ă â đ ê ô ơ ư")
            b
        }
        val events = parse(
            record(EventKind.STATE, Rec().u8(BridgeState.HOSTING).str("hosting")),
            record(EventKind.PAIRING_WINDOW, Rec().str("endpoint").str("{\"qr\":1}").str("123456")),
            record(EventKind.PAIR_SAS, Rec().u16(4207).u8(1)),
            record(EventKind.PAIR_APPROVAL, Rec().i64(9).str("peer").str("PC").u16(1234).u8(0)),
            record(EventKind.PAIR_RESULT, Rec().u8(1).str("ok")),
            record(EventKind.TOPOLOGY, topology),
            record(EventKind.CAPTURE_REQUEST, Rec().u8(1).u16(1080).u16(2400).u16(60)),
            record(EventKind.INPUT_BATCH, inputBody),
            record(EventKind.CURSOR_POS, Rec().u8(1).f32(0.25f).f32(0.75f)),
            record(EventKind.PLI, Rec().u8(1).i32(42)),
            record(EventKind.BITRATE, Rec().u8(1).i32(4000).i32(12_000).i32(500)),
            record(EventKind.CLIPBOARD, Rec().i64(5).str("xin chào")),
            record(EventKind.VIDEO_CONFIG, Rec().u8(1).u8(2).u16(2400).u16(1080)),
            record(EventKind.ERROR, Rec().i32(7).str("boom")),
            record(EventKind.SESSION, Rec().u8(SessionKind.CONNECTED).str("PC")),
        )
        assertEquals(15, events.size)
        assertEquals(BridgeEvent.State(BridgeState.HOSTING, "hosting"), events[0])
        assertEquals(BridgeEvent.PairingWindow("endpoint", "{\"qr\":1}", "123456"), events[1])
        assertEquals(BridgeEvent.PairSas(4207, 1), events[2])
        assertEquals(BridgeEvent.PairApproval(9, "peer", "PC", 1234, 0), events[3])
        assertEquals(BridgeEvent.PairResult(true, "ok"), events[4])
        val topo = events[5] as BridgeEvent.Topology
        assertEquals(2, topo.monitors.size)
        assertEquals(-1920, topo.monitors[0].x)
        assertEquals(1.5f, topo.monitors[0].dpiScale)
        assertFalse(topo.monitors[0].isPrimary)
        assertTrue(topo.monitors[1].isPrimary)
        assertEquals(BridgeEvent.CaptureRequest(1, 1080, 2400, 60), events[6])
        val batch = events[7] as BridgeEvent.InputBatch
        assertEquals(77L, batch.seq)
        assertEquals(2, batch.events.size)
        val touch = batch.events[0] as InputEvent.Touch
        assertEquals(3, touch.id)
        assertEquals(TouchPhase.MOVE, touch.phase)
        assertEquals(0.25f, touch.u)
        assertEquals(0.75f, touch.v)
        val ime = batch.events[1] as InputEvent.Ime
        assertEquals(ImeOp.COMMIT, ime.op)
        assertEquals("Tiếng Việt có dấu ă â đ ê ô ơ ư", ime.text)
        assertEquals(BridgeEvent.CursorPos(1, 0.25f, 0.75f), events[8])
        assertEquals(BridgeEvent.Pli(1, 42), events[9])
        assertEquals(BridgeEvent.Bitrate(1, 4000, 12_000, 500), events[10])
        assertEquals(BridgeEvent.Clipboard(5, "xin chào"), events[11])
        assertEquals(BridgeEvent.VideoConfig(1, 2, 2400, 1080), events[12])
        assertEquals(BridgeEvent.Error(7, "boom"), events[13])
        assertEquals(BridgeEvent.Session(SessionKind.CONNECTED, "PC"), events[14])
    }

    @Test
    fun pollBufferCanHoldTheLargestPossibleEventRecord() {
        // 3-byte record header + u16::MAX payload = 65_538 bytes; the pump
        // buffer must exceed this so a max-size Clipboard event never wedges
        // the event queue head-of-line.
        assertEquals(3 + 65_535, BridgeProtocol.MAX_EVENT_RECORD_BYTES)
        assertTrue(RustmoteBridge.POLL_BUFFER_BYTES >= BridgeProtocol.MAX_EVENT_RECORD_BYTES)
        assertEquals(128 * 1024, RustmoteBridge.POLL_BUFFER_BYTES)
    }

    @Test
    fun truncatedOrUnknownRecordsNeverThrow() {
        val known = record(EventKind.STATE, Rec().u8(1).str("ok"))
        val truncated = known.copyOf(known.size - 1)
        val buffer = ByteBuffer.allocateDirect(known.size + truncated.size).apply {
            put(known)
            put(truncated)
            position(0)
        }
        val events = BridgeProtocol.parseEvents(buffer, known.size + truncated.size)
        assertEquals(1, events.size)
        assertEquals(BridgeEvent.State(1, "ok"), events[0])

        val unknown = record(99, Rec().u8(1))
        assertEquals(listOf(BridgeEvent.Unknown(99)), parse(unknown))
    }

    @Test
    fun inputEncoderMatchesRustByteLayout() {
        val encoder = InputEventEncoder()
        encoder.pointerMove(2, 0.5f, 0.25f)
        encoder.pointerButton(PointerButton.RIGHT, true)
        encoder.scroll(1.5f, -2.0f)
        encoder.touch(3, TouchPhase.DOWN, 1, 0.1f, 0.9f)
        encoder.rawKey(0x06, true, ctrl = true, alt = false, shift = true, meta = false)
        encoder.imePreedit("Tiế", 3)
        encoder.imeCommit("ếng Việt")
        encoder.imeDelete(2)
        encoder.imeEditorAction(ImeAction.ENTER)
        val bytes = encoder.toByteArray()

        // Byte-exact pins for the first event and the raw-key modifier bits.
        assertEquals(listOf<Byte>(0, 2), bytes.take(2).map { it })
        val buttonOffset = 1 + 1 + 8
        assertEquals(InputTag.POINTER_BUTTON.toByte(), bytes[buttonOffset])
        assertEquals(PointerButton.RIGHT.toByte(), bytes[buttonOffset + 1])
        assertEquals(1.toByte(), bytes[buttonOffset + 2])

        // Parse back with the same reader used for inbound host batches.
        val buffer = ByteBuffer.allocateDirect(bytes.size).apply {
            order(ByteOrder.LITTLE_ENDIAN)
            put(bytes)
            position(0)
        }
        val parsed = ArrayList<InputEvent>()
        BridgeProtocol.parseInputEvents(buffer, 0, bytes.size, parsed)
        assertEquals(9, parsed.size)
        assertEquals(InputEvent.PointerMoveNormalized(2, 0.5f, 0.25f), parsed[0])
        assertEquals(InputEvent.PointerButton(PointerButton.RIGHT, true), parsed[1])
        assertEquals(InputEvent.Scroll(1.5f, -2.0f), parsed[2])
        assertEquals(InputEvent.Touch(3, TouchPhase.DOWN, 1, 0.1f, 0.9f), parsed[3])
        assertEquals(InputEvent.RawKey(0x06, true, ctrl = true, alt = false, shift = true, meta = false), parsed[4])
        assertEquals(InputEvent.Ime(ImeOp.PREEDIT, "Tiế", 3), parsed[5])
        assertEquals(InputEvent.Ime(ImeOp.COMMIT, "ếng Việt", 0), parsed[6])
        assertEquals(InputEvent.Ime(ImeOp.DELETE, "", 2), parsed[7])
        assertEquals(InputEvent.Ime(ImeOp.EDITOR_ACTION, "", ImeAction.ENTER), parsed[8])
    }

    @Test
    fun singleButtonEncodingIsExact() {
        val bytes = InputEventEncoder().pointerButton(PointerButton.LEFT, true).toByteArray()
        assertEquals(listOf(InputTag.POINTER_BUTTON.toByte(), 0.toByte(), 1.toByte()), bytes.toList())
    }

    @Test
    fun hidUsageTableCoversLettersDigitsAndSpace() {
        assertEquals(HidUsage.A, HidUsage.forChar('a'))
        assertEquals(HidUsage.H, HidUsage.forChar('H'))
        assertEquals(HidUsage.R, HidUsage.forChar('r'))
        assertEquals(0x1E, HidUsage.forChar('1'))
        assertEquals(0x27, HidUsage.forChar('0'))
        assertEquals(HidUsage.SPACE, HidUsage.forChar(' '))
        assertEquals(null, HidUsage.forChar('@'))
    }
}
