package dev.rustmote.bridge

import android.content.Context
import android.os.Build
import android.view.WindowManager
import java.io.File
import dev.rustmote.host.HostEventBus
import java.nio.ByteBuffer
import java.util.concurrent.CopyOnWriteArrayList

/** One reassembled Annex-B H.264 access unit polled from Rust. */
class VideoPacket(
    val monitorId: Int,
    val streamGen: Int,
    val frameId: Long,
    val flags: Int,
    val captureTsUs: Long,
    val bytes: ByteArray,
)

/**
 * App-wide bridge facade: owns native initialization, the event pump thread,
 * listener fan-out (UI + in-process host services), and paired-host prefs.
 */
object RustmoteBridge {
    /** Must exceed the largest event record (`BridgeProtocol.MAX_EVENT_RECORD_BYTES`). */
    const val POLL_BUFFER_BYTES = 128 * 1024
    private const val INITIAL_FRAME_BUFFER_BYTES = 4 * 1024 * 1024
    private const val MAX_FRAME_BUFFER_BYTES = 64 * 1024 * 1024
    private const val PREFS = "rustmote_ui"
    private const val PREF_PAIRED_HOST = "paired_host_endpoint_id"

    interface Listener {
        fun onBridgeEvent(event: BridgeEvent) {}
    }

    private val listeners = CopyOnWriteArrayList<Listener>()
    private lateinit var appContext: Context
    private var started = false
    private var pumpThread: Thread? = null

    @Volatile
    private var running = false

    @Volatile
    var lastError: String = ""

    @Volatile
    var videoConsumer: ((VideoPacket) -> Unit)? = null

    /**
     * Called synchronously on the pump thread for `VideoConfig` before any
     * frame of that epoch is delivered, so decoder reconfiguration can never
     * race with (and drop) the IDR that triggered it.
     */
    @Volatile
    var videoConfigConsumer: ((BridgeEvent.VideoConfig) -> Unit)? = null

    private var inputBuffer: ByteBuffer = ByteBuffer.allocateDirect(8 * 1024)
    private val inputLock = Any()

    @Synchronized
    fun ensureInit(context: Context): Boolean {
        val app = context.applicationContext
        if (started) return true
        appContext = app
        HostEventBus.attach(app)
        val store = AndroidSecretStore(app)
        // App-private external storage: no runtime permission and no MediaStore
        // staging copy, so a >100 MB receive never doubles its disk cost.
        val downloads = File(app.getExternalFilesDir(null), "Rustmote").apply { mkdirs() }
        runCatching { RustmoteNative.nativeSetDownloadDir(downloads.absolutePath) }
        val name = (Build.MODEL ?: "Android").takeIf { it.isNotBlank() } ?: "Android"
        val result = try {
            RustmoteNative.nativeInit(name, store)
        } catch (t: Throwable) {
            lastError = "nativeInit exception: ${t.message}"
            -99
        }
        if (result != 0) {
            lastError = try {
                RustmoteNative.nativeGetLastError()
            } catch (_: Throwable) {
                lastError
            }
            return false
        }
        started = true
        running = true
        addListener(HostEventBus)
        pumpThread = Thread(::pumpLoop, "rustmote-pump").apply {
            isDaemon = true
            start()
        }
        return true
    }

    fun endpointId(): String = if (started) runCatching { RustmoteNative.nativeGetEndpointId() }.getOrDefault("") else ""

    fun addListener(listener: Listener) {
        if (!listeners.contains(listener)) listeners.add(listener)
    }

    fun removeListener(listener: Listener) {
        listeners.remove(listener)
    }

    fun listPeers(): List<PeerAccess> =
        if (started) PeerAccess.decode(RustmoteNative.nativeListPeers().orEmpty()) else emptyList()

    fun setPeerPermissions(endpointId: String, bits: Int): Boolean =
        call { RustmoteNative.nativeSetPeerPermissions(endpointId, bits) } == 0

    /** Active/recent transfers of the single Android session. */
    fun transfers(): List<TransferRow> =
        if (started) TransferRow.decode(RustmoteNative.nativeTransfers().orEmpty()) else emptyList()

    fun decideTransfer(id: Long, accept: Boolean): Boolean =
        call { RustmoteNative.nativeTransferDecide(id, if (accept) 1 else 0) } == 0

    fun cancelTransfer(id: Long): Boolean =
        call { RustmoteNative.nativeTransferCancel(id) } == 0

    fun sendFile(path: String): Long =
        if (!started) -1L else runCatching { RustmoteNative.nativeSendFile(path) }.getOrDefault(-1L)

    /** Streams a SAF document without copying it to a temp file. */
    fun sendFileDescriptor(fd: Int, name: String): Long =
        if (!started) -1L else runCatching { RustmoteNative.nativeSendFileDescriptor(fd, name) }.getOrDefault(-1L)

    fun relaySetting(): String = if (started) RustmoteNative.nativeRelaySetting().orEmpty() else ""

    fun rebindEndpoint(setting: String): Boolean =
        call { RustmoteNative.nativeRebindEndpoint(setting) } == 0

    fun startHost(): Boolean = call { RustmoteNative.nativeStartHost() } == 0
    fun stopHost() = callVoid { RustmoteNative.nativeStopHost() }
    fun openPairingWindow(): Boolean = call { RustmoteNative.nativeOpenPairingWindow() } == 0
    fun closePairingWindow() = callVoid { RustmoteNative.nativeClosePairingWindow() }

    fun approvePairing(requestId: Long, permissionsBits: Int): Boolean =
        call { RustmoteNative.nativeApprovePairing(requestId, permissionsBits) } == 0

    fun startPairingPin(hostEndpointId: String, pin: String): Boolean =
        call { RustmoteNative.nativeStartPairingPin(hostEndpointId, pin, deviceName()) } == 0

    fun startPairingQr(qrJson: String): Boolean =
        call { RustmoteNative.nativeStartPairingQr(qrJson, deviceName()) } == 0

    fun connect(peerEndpointId: String): Boolean =
        call { RustmoteNative.nativeConnect(peerEndpointId, deviceName()) } == 0

    fun disconnect() = callVoid { RustmoteNative.nativeDisconnect() }

    /** Flushes VirtualDisplayStop on the stream (<=200 ms) before disconnecting. */
    fun disconnectGracefully() = callVoid { RustmoteNative.nativeDisconnectGracefully() }

    /** Revokes the peer from the Keystore-backed ACL and closes any session with it. */
    fun revokePeer(peerEndpointId: String): Boolean =
        call { RustmoteNative.nativeRevokePeer(peerEndpointId) } == 0

    fun sendIme(op: Int, text: String, arg: Int): Boolean =
        call { RustmoteNative.nativeSendIme(op, text, arg) } == 0

    fun sendPli(monitorId: Int, lastGoodFrameId: Int = 0): Boolean =
        call { RustmoteNative.nativeSendPli(monitorId, lastGoodFrameId) } == 0

    /** Sends UTF-8 clipboard text to the active session peer (viewer or host). */
    fun sendClipboardText(text: String): Boolean =
        call { RustmoteNative.nativeSendClipboardText(text) } == 0

    /** Ends an active Android-host session; PC auto-reconnect treats it as rejected. */
    fun disconnectHostSession(): Boolean =
        call { RustmoteNative.nativeDisconnectHostSession() } == 0

    /** Requests/updates the host virtual display (orientation 0..3 matches ControlMsg::Orientation). */
    fun sendVirtualDisplayRequest(
        width: Int,
        height: Int,
        refreshMhz: Int,
        dpiScale: Float,
        orientation: Int,
    ): Boolean = call {
        RustmoteNative.nativeSendVirtualDisplayRequest(
            width,
            height,
            refreshMhz,
            dpiScale,
            orientation,
            0,
            0,
        )
    } == 0

    /** Graceful ExtendStop: removes the virtual display before disconnecting. */
    fun sendVirtualDisplayStop(): Boolean =
        call { RustmoteNative.nativeSendVirtualDisplayStop() } == 0

    /** Select a monitor with explicit capture size (virtual display uses requested dimensions). */
    fun sendSelectMonitor(
        monitorId: Int,
        maxWidth: Int,
        maxHeight: Int,
        targetFps: Int,
    ): Boolean = call {
        RustmoteNative.nativeSendSelectMonitor(monitorId, maxWidth, maxHeight, targetFps)
    } == 0

    fun reportDisplay(
        width: Int,
        height: Int,
        dpiScale: Float,
        refreshMhz: Int,
        rotationDeg: Int,
    ) {
        if (!started) return
        runCatching {
            RustmoteNative.nativeReportDisplay(width, height, dpiScale, refreshMhz, rotationDeg)
        }
    }

    fun hostCaptureStopped(session: Long) {
        if (!started) return
        runCatching { RustmoteNative.nativeHostCaptureStopped(session) }
    }

    /** Pin the host encoder's target bitrate (quality preset / reselect). */
    fun sendBitrateHint(
        monitorId: Int,
        targetKbps: Int,
        rttUs: Int = 0,
        lossPpm: Int = 0,
    ): Boolean = call {
        RustmoteNative.nativeSendBitrateHint(monitorId, targetKbps, rttUs, lossPpm)
    } == 0

    /** Encodes a viewer input batch into the shared direct buffer and sends it. */
    fun sendInput(build: (InputEventEncoder) -> Unit): Boolean = synchronized(inputLock) {
        if (!started) return false
        val encoder = InputEventEncoder(512)
        build(encoder)
        if (encoder.size == 0) return true
        if (encoder.size > inputBuffer.capacity()) {
            var next = inputBuffer.capacity()
            while (next < encoder.size) next *= 2
            inputBuffer = ByteBuffer.allocateDirect(next)
        }
        val len = encoder.copyInto(inputBuffer, 0)
        call { RustmoteNative.nativeSendInputBatch(inputBuffer, 0, len) } == 0
    }

    fun requestIgnoreBatteryOptimization(context: Context) {
        val intent = android.content.Intent(
            android.provider.Settings.ACTION_REQUEST_IGNORE_BATTERY_OPTIMIZATIONS,
            android.net.Uri.parse("package:" + context.packageName),
        ).addFlags(android.content.Intent.FLAG_ACTIVITY_NEW_TASK)
        runCatching { context.startActivity(intent) }
    }

    fun pairedHostId(context: Context): String =
        context.getSharedPreferences(PREFS, Context.MODE_PRIVATE).getString(PREF_PAIRED_HOST, "") ?: ""

    fun clearPairedHost(context: Context) {
        context.getSharedPreferences(PREFS, Context.MODE_PRIVATE).edit().remove(PREF_PAIRED_HOST).apply()
    }

    private fun savePairedHost(id: String) {
        if (this::appContext.isInitialized) {
            appContext.getSharedPreferences(PREFS, Context.MODE_PRIVATE)
                .edit().putString(PREF_PAIRED_HOST, id).apply()
        }
    }

    private fun deviceName(): String =
        (Build.MODEL ?: "Android").takeIf { it.isNotBlank() } ?: "Android"

    /** Landscape-normalized `(longEdge, shortEdge)` of the display, in pixels. */
    fun displaySize(context: Context): Pair<Int, Int> {
        val w: Int
        val h: Int
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            val bounds = context.getSystemService(WindowManager::class.java).maximumWindowMetrics.bounds
            w = maxOf(bounds.width(), 1)
            h = maxOf(bounds.height(), 1)
        } else {
            val dm = context.resources.displayMetrics
            w = maxOf(dm.widthPixels, 1)
            h = maxOf(dm.heightPixels, 1)
        }
        return if (w >= h) w to h else h to w
    }

    private inline fun call(block: () -> Int): Int {
        if (!started) return -1
        val result = try {
            block()
        } catch (t: Throwable) {
            lastError = "JNI call failed: ${t.message}"
            return -1
        }
        if (result != 0) {
            lastError = try {
                RustmoteNative.nativeGetLastError().ifEmpty { "native error $result" }
            } catch (_: Throwable) {
                "native error $result"
            }
        }
        return result
    }

    private inline fun callVoid(block: () -> Unit) {
        if (!started) return
        try {
            block()
        } catch (t: Throwable) {
            lastError = "JNI call failed: ${t.message}"
        }
    }

    private fun pumpLoop() {
        val pollBuffer = ByteBuffer.allocateDirect(POLL_BUFFER_BYTES)
        var frameBuffer = ByteBuffer.allocateDirect(INITIAL_FRAME_BUFFER_BYTES)
        val meta = LongArray(6)
        while (running) {
            var didWork = false
            val count = try {
                RustmoteNative.nativePollEvents(pollBuffer, pollBuffer.capacity())
            } catch (_: Throwable) {
                -1
            }
            if (count > 0) {
                didWork = true
                for (event in BridgeProtocol.parseEvents(pollBuffer, count)) {
                    dispatch(event)
                }
            }
            val consumer = videoConsumer
            if (consumer != null) {
                val status = try {
                    RustmoteNative.nativePollVideoFrame(meta, frameBuffer)
                } catch (_: Throwable) {
                    -1
                }
                if (status == -2) {
                    val needed = meta[5].coerceIn(1L, MAX_FRAME_BUFFER_BYTES.toLong()).toInt()
                    val grown = maxOf(needed, frameBuffer.capacity() * 2).coerceAtMost(MAX_FRAME_BUFFER_BYTES)
                    if (grown > frameBuffer.capacity()) {
                        frameBuffer = ByteBuffer.allocateDirect(grown)
                    }
                    didWork = true
                } else if (status == 1) {
                    didWork = true
                    val size = minOf(meta[5], frameBuffer.capacity().toLong()).toInt()
                    if (size > 0) {
                        val bytes = ByteArray(size)
                        frameBuffer.position(0)
                        frameBuffer.limit(size)
                        frameBuffer.get(bytes)
                        consumer(
                            VideoPacket(
                                monitorId = meta[0].toInt(),
                                streamGen = meta[1].toInt(),
                                frameId = meta[2],
                                flags = meta[3].toInt(),
                                captureTsUs = meta[4],
                                bytes = bytes,
                            ),
                        )
                    }
                }
            }
            if (!didWork) {
                try {
                    Thread.sleep(4)
                } catch (_: InterruptedException) {
                    break
                }
            }
        }
    }

    private fun dispatch(event: BridgeEvent) {
        if (event is BridgeEvent.VideoConfig) {
            try {
                videoConfigConsumer?.invoke(event)
            } catch (_: Throwable) {
                // Decoder config failures must not kill the pump thread.
            }
        }
        if (event is BridgeEvent.PairResult && event.accepted) {
            val id = event.detail.trim()
            if (id.length >= 32 && id.all { it.isLetterOrDigit() }) savePairedHost(id)
        }
        for (listener in listeners) {
            try {
                listener.onBridgeEvent(event)
            } catch (_: Throwable) {
                // A UI listener must never kill the pump thread.
            }
        }
    }
}
