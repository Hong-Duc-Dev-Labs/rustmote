package dev.rustmote.bridge

import java.nio.ByteBuffer

/**
 * JNI declarations for `librustmote_android.so` (`rustmote-android-bridge`).
 * Symbols match the `Java_dev_rustmote_bridge_RustmoteNative_*` exports.
 */
object RustmoteNative {
    init {
        System.loadLibrary("rustmote_android")
    }

    @JvmStatic external fun nativeInit(deviceName: String, secretStore: Any): Int
    @JvmStatic external fun nativeGetLastError(): String
    @JvmStatic external fun nativeGetEndpointId(): String

    @JvmStatic external fun nativeAudioState(): Long
    @JvmStatic external fun nativeSetAudio(session: Long, microphone: Int, enabled: Int): Int
    @JvmStatic external fun nativePushAudioPcm(session: Long, channel: Int, buffer: ByteBuffer, restart: Int): Int
    @JvmStatic external fun nativePullAudioPcm(session: Long, buffer: ByteBuffer): Int
    @JvmStatic external fun nativeSetDownloadDir(dir: String): Int
    @JvmStatic external fun nativeTransfers(): String?
    @JvmStatic external fun nativeTransferDecide(id: Long, accept: Int): Int
    @JvmStatic external fun nativeTransferCancel(id: Long): Int
    @JvmStatic external fun nativeSendFile(path: String): Long
    @JvmStatic external fun nativeSendFileDescriptor(fd: Int, name: String): Long
    @JvmStatic external fun nativeListPeers(): String?
    @JvmStatic external fun nativeSetPeerPermissions(endpointId: String, permissions: Int): Int
    @JvmStatic external fun nativeRelaySetting(): String?
    @JvmStatic external fun nativeRebindEndpoint(setting: String): Int
    @JvmStatic external fun nativeStartHost(): Int
    @JvmStatic external fun nativeStopHost()
    @JvmStatic external fun nativeOpenPairingWindow(): Int
    @JvmStatic external fun nativeClosePairingWindow()
    @JvmStatic external fun nativeApprovePairing(requestId: Long, permissions: Int): Int
    @JvmStatic external fun nativeRevokePeer(endpointId: String): Int
    @JvmStatic external fun nativeStartPairingPin(
        hostEndpointId: String,
        pin: String,
        deviceName: String,
    ): Int
    @JvmStatic external fun nativeStartPairingQr(qrJson: String, deviceName: String): Int
    @JvmStatic external fun nativeConnect(peerEndpointId: String, deviceName: String): Int
    @JvmStatic external fun nativeDisconnect()
    @JvmStatic external fun nativeDisconnectGracefully()

    @JvmStatic external fun nativePollEvents(buffer: ByteBuffer, maxBytes: Int): Int

    /**
     * Copies the pending view frame into [buffer] (caller-owned, capacity >= frame).
     * Returns 1 on copy (meta filled, `meta[5]` = byte length), 0 when none pending,
     * -2 when [buffer] is too small (`meta[5]` = required size; frame stays pending).
     */
    @JvmStatic external fun nativePollVideoFrame(meta: LongArray, buffer: ByteBuffer): Int

    @JvmStatic external fun nativeSendAccessUnit(
        session: Long,
        buffer: ByteBuffer,
        offset: Int,
        length: Int,
        width: Int,
        height: Int,
        rotationDeg: Int,
        captureTsUs: Long,
        flags: Int,
    ): Int

    @JvmStatic external fun nativeSendInputBatch(
        buffer: ByteBuffer,
        offset: Int,
        length: Int,
    ): Int

    @JvmStatic external fun nativeSendIme(op: Int, text: String, arg: Int): Int
    @JvmStatic external fun nativeSendSelectMonitor(
        monitorId: Int,
        maxWidth: Int,
        maxHeight: Int,
        targetFps: Int,
    ): Int
    @JvmStatic external fun nativeSendBitrateHint(
        monitorId: Int,
        targetKbps: Int,
        rttUs: Int,
        lossPpm: Int,
    ): Int
    @JvmStatic external fun nativeSendPli(monitorId: Int, lastGoodFrameId: Int): Int
    @JvmStatic external fun nativeSendClipboardText(text: String): Int
    @JvmStatic external fun nativeDisconnectHostSession(): Int
    @JvmStatic external fun nativeSendVirtualDisplayRequest(
        width: Int,
        height: Int,
        refreshMhz: Int,
        dpiScale: Float,
        orientation: Int,
        positionX: Int,
        positionY: Int,
    ): Int
    @JvmStatic external fun nativeSendVirtualDisplayStop(): Int
    @JvmStatic external fun nativeReportDisplay(
        width: Int,
        height: Int,
        dpiScale: Float,
        refreshMhz: Int,
        rotationDeg: Int,
    )
    @JvmStatic external fun nativeHostCaptureStopped(session: Long)
}
