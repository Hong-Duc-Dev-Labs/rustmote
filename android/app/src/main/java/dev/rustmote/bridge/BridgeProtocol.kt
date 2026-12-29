package dev.rustmote.bridge

import java.nio.ByteBuffer
import java.nio.ByteOrder

/** Event kinds mirrored from `crates/rustmote-android-bridge/src/events.rs`. */
object EventKind {
    const val STATE = 1
    const val PAIRING_WINDOW = 2
    const val PAIR_SAS = 3
    const val PAIR_APPROVAL = 4
    const val PAIR_RESULT = 5
    const val TOPOLOGY = 6
    const val CAPTURE_REQUEST = 7
    const val INPUT_BATCH = 8
    const val CURSOR_POS = 9
    const val PLI = 10
    const val BITRATE = 11
    const val CLIPBOARD = 12
    const val VIDEO_CONFIG = 13
    const val ERROR = 15
    const val SESSION = 16
    const val HOST_CAPABILITIES = 17
    const val VIRTUAL_DISPLAY_ACK = 18
}

object BridgeState {
    const val IDLE = 0
    const val HOSTING = 1
    const val CONNECTING = 2
    const val CONNECTED = 3
    const val DISCONNECTED = 4
    const val ERROR = 5
}

object SessionKind {
    const val CONNECTED = 0
    const val DISCONNECTED = 1
}

object InputTag {
    const val POINTER_MOVE = 0
    const val POINTER_BUTTON = 1
    const val SCROLL = 2
    const val TOUCH = 3
    const val RAW_KEY = 4
    const val IME = 5
}

object ImeOp {
    const val PREEDIT = 0
    const val COMMIT = 1
    const val DELETE = 2
    const val EDITOR_ACTION = 3
}

object ImeAction {
    const val ENTER = 0
    const val TAB = 1
    const val DONE = 2
    const val NEXT = 3
    const val SEARCH = 4
    const val SEND = 5
}

object PointerButton {
    const val LEFT = 0
    const val RIGHT = 1
    const val MIDDLE = 2
    const val BACK = 3
    const val FORWARD = 4
}

object TouchPhase {
    const val DOWN = 0
    const val MOVE = 1
    const val UP = 2
    const val CANCEL = 3
}

data class MonitorInfo(
    val monitorId: Int,
    val name: String,
    val x: Int,
    val y: Int,
    val width: Int,
    val height: Int,
    val dpiScale: Float,
    val refreshMhz: Int,
    val isPrimary: Boolean,
    val isVirtual: Boolean,
)

sealed class BridgeEvent {
    data class State(val state: Int, val detail: String) : BridgeEvent()
    data class PairingWindow(val endpointId: String, val qrText: String, val pin: String) : BridgeEvent()
    data class PairSas(val sas: Int, val mode: Int) : BridgeEvent()
    data class PairApproval(
        val requestId: Long,
        val endpointId: String,
        val deviceName: String,
        val sas: Int,
        val mode: Int,
    ) : BridgeEvent()
    data class PairResult(val accepted: Boolean, val detail: String) : BridgeEvent()
    data class Topology(
        val generation: Long,
        val activeMonitorId: Int,
        val monitors: List<MonitorInfo>,
    ) : BridgeEvent()
    data class CaptureRequest(
        val monitorId: Int,
        val maxWidth: Int,
        val maxHeight: Int,
        val targetFps: Int,
    ) : BridgeEvent()
    data class InputBatch(val seq: Long, val events: List<InputEvent>) : BridgeEvent()
    data class CursorPos(val monitorId: Int, val xNorm: Float, val yNorm: Float) : BridgeEvent()
    data class Pli(val monitorId: Int, val lastGoodFrameId: Int) : BridgeEvent()
    data class Bitrate(
        val monitorId: Int,
        val targetKbps: Int,
        val rttUs: Int,
        val lossPpm: Int,
    ) : BridgeEvent()
    data class Clipboard(val seq: Long, val text: String) : BridgeEvent()
    data class VideoConfig(
        val monitorId: Int,
        val streamGen: Int,
        val width: Int,
        val height: Int,
    ) : BridgeEvent()
    data class Error(val code: Int, val detail: String) : BridgeEvent()
    data class Session(val kind: Int, val detail: String) : BridgeEvent()
    data class HostCapabilities(val bits: Int) : BridgeEvent()
    data class VirtualDisplayAck(
        val monitorId: Int,
        val actualWidth: Int,
        val actualHeight: Int,
        val actualRefreshMhz: Int,
        val error: String?,
    ) : BridgeEvent()
    data class Unknown(val kind: Int) : BridgeEvent()
}

sealed class InputEvent {
    data class PointerMoveNormalized(val monitorId: Int, val u: Float, val v: Float) : InputEvent()
    data class PointerButton(val button: Int, val pressed: Boolean) : InputEvent()
    data class Scroll(val dx: Float, val dy: Float) : InputEvent()
    data class Touch(
        val id: Int,
        val phase: Int,
        val monitorId: Int,
        val u: Float,
        val v: Float,
    ) : InputEvent()
    data class RawKey(
        val scancode: Int,
        val pressed: Boolean,
        val ctrl: Boolean,
        val alt: Boolean,
        val shift: Boolean,
        val meta: Boolean,
    ) : InputEvent()
    data class Ime(val op: Int, val text: String, val arg: Int) : InputEvent()
}

/** Decodes the polled Rust event buffer. Layout is pinned by Rust + Kotlin tests. */
object BridgeProtocol {
    private const val EVENT_RECORD_OVERHEAD = 3
    private const val MAX_STRING_BYTES = 65_535
    const val MAX_EVENT_RECORD_BYTES = EVENT_RECORD_OVERHEAD + MAX_STRING_BYTES
    private const val MAX_MONITORS = 64
    private const val MAX_INPUT_EVENTS = 256

    fun parseEvents(buffer: ByteBuffer, length: Int): List<BridgeEvent> {
        val out = ArrayList<BridgeEvent>()
        buffer.order(ByteOrder.LITTLE_ENDIAN)
        val limit = minOf(length, buffer.capacity())
        var pos = 0
        try {
            while (pos + 3 <= limit) {
                val kind = buffer.get(pos).toInt() and 0xFF
                val len = buffer.getShort(pos + 1).toInt() and 0xFFFF
                pos += 3
                if (pos + len > limit) break
                val end = pos + len
                val event = parseEvent(kind, buffer, pos, end)
                out.add(event)
                pos = end
            }
        } catch (_: IndexOutOfBoundsException) {
            // Truncated record: return what parsed cleanly.
        }
        return out
    }

    private fun parseEvent(kind: Int, buf: ByteBuffer, start: Int, end: Int): BridgeEvent {
        var pos = start
        fun u8(): Int {
            val v = buf.get(pos).toInt() and 0xFF
            pos += 1
            return v
        }
        fun i32(): Int {
            val v = buf.getInt(pos)
            pos += 4
            return v
        }
        fun u32(): Long = i32().toLong() and 0xFFFFFFFFL
        fun u64(): Long {
            val v = buf.getLong(pos)
            pos += 8
            return v
        }
        fun f32(): Float {
            val v = buf.getFloat(pos)
            pos += 4
            return v
        }
        fun str(): String {
            if (pos + 2 > end) throw IndexOutOfBoundsException()
            val len = buf.getShort(pos).toInt() and 0xFFFF
            pos += 2
            if (len > MAX_STRING_BYTES || pos + len > end) throw IndexOutOfBoundsException()
            val bytes = ByteArray(len)
            for (i in 0 until len) bytes[i] = buf.get(pos + i)
            pos += len
            return String(bytes, Charsets.UTF_8)
        }
        return when (kind) {
            EventKind.STATE -> BridgeEvent.State(u8(), str())
            EventKind.PAIRING_WINDOW -> BridgeEvent.PairingWindow(str(), str(), str())
            EventKind.PAIR_SAS -> BridgeEvent.PairSas(buf.getShort(pos).toInt() and 0xFFFF, buf.get(pos + 2).toInt() and 0xFF)
            EventKind.PAIR_APPROVAL -> {
                val id = u64()
                val endpointId = str()
                val name = str()
                val sas = buf.getShort(pos).toInt() and 0xFFFF
                pos += 2
                val mode = buf.get(pos).toInt() and 0xFF
                BridgeEvent.PairApproval(id, endpointId, name, sas, mode)
            }
            EventKind.PAIR_RESULT -> BridgeEvent.PairResult(u8() != 0, str())
            EventKind.TOPOLOGY -> {
                val generation = u64()
                val active = u8()
                val count = buf.getShort(pos).toInt() and 0xFFFF
                pos += 2
                val monitors = ArrayList<MonitorInfo>(minOf(count, MAX_MONITORS))
                for (i in 0 until count) {
                    val id = u8()
                    val name = str()
                    val x = i32()
                    val y = i32()
                    val w = i32()
                    val h = i32()
                    val dpi = f32()
                    val refresh = i32()
                    val primary = u8() != 0
                    val virtual = u8() != 0
                    monitors.add(MonitorInfo(id, name, x, y, w, h, dpi, refresh, primary, virtual))
                }
                BridgeEvent.Topology(generation, active, monitors)
            }
            EventKind.CAPTURE_REQUEST -> {
                val monitorId = u8()
                val maxW = buf.getShort(pos).toInt() and 0xFFFF
                val maxH = buf.getShort(pos + 2).toInt() and 0xFFFF
                val fps = buf.getShort(pos + 4).toInt() and 0xFFFF
                BridgeEvent.CaptureRequest(monitorId, maxW, maxH, fps)
            }
            EventKind.INPUT_BATCH -> {
                val seq = u64()
                val count = buf.getShort(pos).toInt() and 0xFFFF
                pos += 2
                val events = ArrayList<InputEvent>(minOf(count * 2, MAX_INPUT_EVENTS))
                pos = parseInputEvents(buf, pos, end, events)
                BridgeEvent.InputBatch(seq, events)
            }
            EventKind.CURSOR_POS -> {
                val monitorId = u8()
                BridgeEvent.CursorPos(monitorId, f32(), f32())
            }
            EventKind.PLI -> {
                val monitorId = u8()
                BridgeEvent.Pli(monitorId, i32())
            }
            EventKind.BITRATE -> {
                val monitorId = u8()
                BridgeEvent.Bitrate(monitorId, i32(), i32(), i32())
            }
            EventKind.CLIPBOARD -> BridgeEvent.Clipboard(u64(), str())
            EventKind.VIDEO_CONFIG -> {
                val monitorId = u8()
                val gen = u8()
                val w = buf.getShort(pos).toInt() and 0xFFFF
                val h = buf.getShort(pos + 2).toInt() and 0xFFFF
                BridgeEvent.VideoConfig(monitorId, gen, w, h)
            }
            EventKind.ERROR -> {
                val code = i32()
                BridgeEvent.Error(code, str())
            }
            EventKind.SESSION -> BridgeEvent.Session(u8(), str())
            EventKind.HOST_CAPABILITIES -> BridgeEvent.HostCapabilities(u8())
            EventKind.VIRTUAL_DISPLAY_ACK -> {
                val monitorId = u8()
                val width = buf.getShort(pos).toInt() and 0xFFFF
                val height = buf.getShort(pos + 2).toInt() and 0xFFFF
                val refresh = buf.getInt(pos + 4)
                pos += 8
                val error = str().ifEmpty { null }
                BridgeEvent.VirtualDisplayAck(monitorId, width, height, refresh, error)
            }
            else -> BridgeEvent.Unknown(kind)
        }
    }

    /** Parses compact input events (tag + payload) from [start] until [end]. */
    fun parseInputEvents(buf: ByteBuffer, start: Int, end: Int, out: MutableList<InputEvent>): Int {
        var pos = start
        fun u8(): Int {
            val v = buf.get(pos).toInt() and 0xFF
            pos += 1
            return v
        }
        fun i32(): Int {
            val v = buf.getInt(pos)
            pos += 4
            return v
        }
        fun u32(): Long = i32().toLong() and 0xFFFFFFFFL
        fun f32(): Float {
            val v = buf.getFloat(pos)
            pos += 4
            return v
        }
        fun str(): String {
            val len = buf.getShort(pos).toInt() and 0xFFFF
            pos += 2
            if (pos + len > end) throw IndexOutOfBoundsException()
            val bytes = ByteArray(len)
            for (i in 0 until len) bytes[i] = buf.get(pos + i)
            pos += len
            return String(bytes, Charsets.UTF_8)
        }
        while (pos < end && out.size < MAX_INPUT_EVENTS) {
            when (val tag = u8()) {
                InputTag.POINTER_MOVE -> out.add(InputEvent.PointerMoveNormalized(u8(), f32(), f32()))
                InputTag.POINTER_BUTTON -> out.add(InputEvent.PointerButton(u8(), u8() != 0))
                InputTag.SCROLL -> out.add(InputEvent.Scroll(f32(), f32()))
                InputTag.TOUCH -> {
                    val id = u32().toInt()
                    val phase = u8()
                    val monitor = u8()
                    out.add(InputEvent.Touch(id, phase, monitor, f32(), f32()))
                }
                InputTag.RAW_KEY -> {
                    val scancode = u32().toInt()
                    val pressed = u8() != 0
                    val bits = u8()
                    out.add(
                        InputEvent.RawKey(
                            scancode = scancode,
                            pressed = pressed,
                            ctrl = bits and 1 != 0,
                            alt = bits and 2 != 0,
                            shift = bits and 4 != 0,
                            meta = bits and 8 != 0,
                        ),
                    )
                }
                InputTag.IME -> {
                    val op = u8()
                    when (op) {
                        ImeOp.PREEDIT -> out.add(InputEvent.Ime(op, str(), u32().toInt()))
                        ImeOp.COMMIT -> out.add(InputEvent.Ime(op, str(), 0))
                        ImeOp.DELETE -> out.add(InputEvent.Ime(op, "", u32().toInt()))
                        ImeOp.EDITOR_ACTION -> out.add(InputEvent.Ime(op, "", u8()))
                        else -> throw IndexOutOfBoundsException()
                    }
                }
                else -> throw IndexOutOfBoundsException("unknown input tag $tag")
            }
        }
        return pos
    }
}

/** Encodes compact input events for `nativeSendInputBatch` (matches Rust decoder). */
class InputEventEncoder(initialCapacity: Int = 512) {
    private var data = ByteArray(initialCapacity)
    private var length = 0

    val size: Int get() = length

    fun clear() {
        length = 0
    }

    private fun ensure(extra: Int) {
        if (length + extra <= data.size) return
        var next = data.size * 2
        while (next < length + extra) next *= 2
        data = data.copyOf(next)
    }

    private fun u8(v: Int) {
        ensure(1)
        data[length++] = (v and 0xFF).toByte()
    }

    private fun u32(v: Int) {
        ensure(4)
        data[length++] = (v and 0xFF).toByte()
        data[length++] = ((v ushr 8) and 0xFF).toByte()
        data[length++] = ((v ushr 16) and 0xFF).toByte()
        data[length++] = ((v ushr 24) and 0xFF).toByte()
    }

    private fun f32(v: Float) = u32(java.lang.Float.floatToRawIntBits(v))

    private fun str(v: String) {
        val bytes = v.toByteArray(Charsets.UTF_8)
        val len = minOf(bytes.size, 0xFFFF)
        ensure(2 + len)
        data[length++] = (len and 0xFF).toByte()
        data[length++] = ((len ushr 8) and 0xFF).toByte()
        System.arraycopy(bytes, 0, data, length, len)
        length += len
    }

    fun pointerMove(monitorId: Int, u: Float, v: Float) = apply {
        u8(InputTag.POINTER_MOVE); u8(monitorId); f32(u); f32(v)
    }

    fun pointerButton(button: Int, pressed: Boolean) = apply {
        u8(InputTag.POINTER_BUTTON); u8(button); u8(if (pressed) 1 else 0)
    }

    fun scroll(dx: Float, dy: Float) = apply {
        u8(InputTag.SCROLL); f32(dx); f32(dy)
    }

    fun touch(id: Int, phase: Int, monitorId: Int, u: Float, v: Float) = apply {
        u8(InputTag.TOUCH); u32(id); u8(phase); u8(monitorId); f32(u); f32(v)
    }

    fun rawKey(
        scancode: Int,
        pressed: Boolean,
        ctrl: Boolean = false,
        alt: Boolean = false,
        shift: Boolean = false,
        meta: Boolean = false,
    ) = apply {
        var bits = 0
        if (ctrl) bits = bits or 1
        if (alt) bits = bits or 2
        if (shift) bits = bits or 4
        if (meta) bits = bits or 8
        u8(InputTag.RAW_KEY); u32(scancode); u8(if (pressed) 1 else 0); u8(bits)
    }

    fun imePreedit(text: String, cursor: Int) = apply {
        u8(InputTag.IME); u8(ImeOp.PREEDIT); str(text); u32(cursor)
    }

    fun imeCommit(text: String) = apply {
        u8(InputTag.IME); u8(ImeOp.COMMIT); str(text)
    }

    fun imeDelete(count: Int) = apply {
        u8(InputTag.IME); u8(ImeOp.DELETE); u32(count)
    }

    fun imeEditorAction(action: Int) = apply {
        u8(InputTag.IME); u8(ImeOp.EDITOR_ACTION); u8(action)
    }

    /** Copy the encoded events into [direct] at [offset]; returns byte count. */
    fun copyInto(direct: ByteBuffer, offset: Int = 0): Int {
        direct.position(offset)
        direct.put(data, 0, length)
        return length
    }

    /** Test/helper view of the encoded bytes. */
    fun toByteArray(): ByteArray = data.copyOf(length)
}
