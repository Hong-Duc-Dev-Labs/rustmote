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
    @JvmStatic external fun nativeShutdown()
    @JvmStatic external fun nativeGetLastError(): String
    @JvmStatic external fun nativeGetEndpointId(): String

    @JvmStatic external fun nativeStartHost(): Int
    @JvmStatic external fun nativeStopHost()
    @JvmStatic external fun nativeOpenPairingWindow(): Int
    @JvmStatic external fun nativeClosePairingWindow()
    @JvmStatic external fun nativeApprovePairing(requestId: Long, permissions: Int): Int
    @JvmStatic external fun nativeStartPairingPin(
        hostEndpointId: String,
        pin: String,
        deviceName: String,
    ): Int
    @JvmStatic external fun nativeStartPairingQr(qrJson: String, deviceName: String): Int
    @JvmStatic external fun nativeConnect(peerEndpointId: String, deviceName: String): Int
    @JvmStatic external fun nativeDisconnect()

    @JvmStatic external fun nativePollEvents(buffer: ByteBuffer, maxBytes: Int): Int
    @JvmStatic external fun nativePollVideoFrame(meta: LongArray): ByteBuffer?
    @JvmStatic external fun nativeReleaseVideoFrame()

    @JvmStatic external fun nativeSendAccessUnit(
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
    @JvmStatic external fun nativeSendPli(monitorId: Int, lastGoodFrameId: Int): Int
    @JvmStatic external fun nativeSendBitrateHint(
        monitorId: Int,
        targetKbps: Int,
        rttUs: Int,
        lossPpm: Int,
    ): Int
    @JvmStatic external fun nativeSendClipboard(seq: Long, text: String): Int
    @JvmStatic external fun nativeReportDisplay(
        width: Int,
        height: Int,
        dpiScale: Float,
        refreshMhz: Int,
        rotationDeg: Int,
    )
    @JvmStatic external fun nativeHostCaptureStopped()
}
