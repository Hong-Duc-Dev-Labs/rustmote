package dev.rustmote.host

import android.app.Activity
import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.Intent
import android.content.pm.ServiceInfo
import android.hardware.display.DisplayManager
import android.hardware.display.VirtualDisplay
import android.media.MediaCodec
import android.media.MediaCodecInfo
import android.media.MediaFormat
import android.media.projection.MediaProjection
import android.media.projection.MediaProjectionManager
import android.os.Build
import android.os.Bundle
import android.os.Handler
import android.os.IBinder
import android.os.Looper
import android.util.DisplayMetrics
import android.view.Display
import android.view.Surface
import android.view.WindowManager
import dev.rustmote.bridge.BridgeEvent
import dev.rustmote.bridge.RustmoteBridge
import dev.rustmote.bridge.RustmoteNative
import dev.rustmote.media.AudioEngine
import dev.rustmote.media.AudioState
import dev.rustmote.ui.MainActivity
import java.nio.ByteBuffer

/**
 * Android 14-16 compliant `mediaProjection` foreground service:
 * `startForeground(FOREGROUND_SERVICE_TYPE_MEDIA_PROJECTION)` BEFORE
 * `getMediaProjection`, callback registered BEFORE `createVirtualDisplay`,
 * `VirtualDisplay` rendering straight into `MediaCodec.createInputSurface()`
 * (zero CPU copies). Rotation/resize reuses the single `VirtualDisplay` via
 * `setSurface` + `resize` (Android 14 single-call createVirtualDisplay rule).
 */
class ScreenCaptureService : Service() {
    companion object {
        const val ACTION_START = "dev.rustmote.android.action.START_CAPTURE"
        const val ACTION_STOP = "dev.rustmote.android.action.STOP_CAPTURE"
        const val EXTRA_SESSION = "session"
        private const val ACTION_MUTE = "dev.rustmote.android.action.MUTE_MIC"
        const val EXTRA_RESULT_CODE = "result_code"
        const val EXTRA_RESULT_DATA = "result_data"
        const val EXTRA_WIDTH = "width"
        const val EXTRA_HEIGHT = "height"
        const val EXTRA_SOURCE_WIDTH = "source_width"
        const val EXTRA_SOURCE_HEIGHT = "source_height"
        const val EXTRA_ROTATION = "rotation"
        const val EXTRA_DPI = "dpi"
        const val EXTRA_REFRESH_MHZ = "refresh_mhz"
        const val EXTRA_FPS = "fps"
        const val EXTRA_MAX_WIDTH = "max_width"
        const val EXTRA_MAX_HEIGHT = "max_height"
        const val EXTRA_BITRATE_KBPS = "bitrate_kbps"
        private const val CHANNEL_ID = "rustmote_capture"
        private const val NOTIFICATION_ID = 1002
        private const val RECONFIGURE_DEBOUNCE_MS = 180L

        @Volatile
        private var instance: ScreenCaptureService? = null

        /** Called on the bridge thread when the PC sends `SelectMonitor`. */
        fun onSelectMonitor(request: BridgeEvent.CaptureRequest) {
            val service = instance ?: return
            service.mainHandler.post { service.applySelection(request) }
        }

        fun requestSyncFrame() {
            instance?.mainHandler?.post { instance?.requestKeyFrameOnMain() }
        }

        fun setBitrate(kbps: Int) {
            instance?.mainHandler?.post { instance?.applyBitrateOnMain(kbps) }
        }

        fun setMicrophone(session: Long, active: Boolean): Boolean =
            instance?.changeMicrophone(session, active) == true

        fun stopCapture() {
            val service = instance ?: return
            service.mainHandler.post { service.stopEverything() }
        }
    }

    private val mainHandler = Handler(Looper.getMainLooper())
    private var mediaProjection: MediaProjection? = null
    private var projectionSession = 0L
    private var micForeground = false
    private var audio: AudioEngine? = null
    private var virtualDisplay: VirtualDisplay? = null

    // Encoder state is owned by the main thread (setParameters/stop/release).
    private var encoder: MediaCodec? = null
    private var encoderSurface: Surface? = null
    private var encoderThread: Thread? = null

    @Volatile
    private var encoding = false

    private var width = 0
    private var height = 0

    /** Unscaled captured-content dimensions (current orientation); never downscaled. */
    private var contentWidth = 0
    private var contentHeight = 0
    private var rotationDeg = 0
    private var encodedRotation = 0
    private var encodedFps = CaptureGeometry.DEFAULT_FPS
    private var densityDpi = 320
    private var refreshMhz = 60_000
    private var fps = CaptureGeometry.DEFAULT_FPS
    private var maxWidth = 0
    private var maxHeight = 0
    private var bitrateKbps = CaptureGeometry.DEFAULT_BITRATE_KBPS

    private var tearingDown = false
    private var displayRegistered = false
    private var reconfigureScheduled = false
    private var reconfigurePending: Pair<Int, Int>? = null

    override fun onCreate() {
        super.onCreate()
        instance = this
    }

    override fun onBind(intent: Intent?): IBinder? = null

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        when (intent?.action) {
            ACTION_STOP -> stopEverything()
            ACTION_MUTE -> changeMicrophone(intent.getLongExtra(EXTRA_SESSION, 0), false)
            ACTION_START -> intent?.let(::startCaptureFromIntent)
        }
        return START_NOT_STICKY
    }

    override fun onDestroy() {
        if (!tearingDown) teardownInternal(closeSession = false)
        super.onDestroy()
    }

    private fun enterForeground(notification: Notification, mic: Boolean = false) {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
            var types = ServiceInfo.FOREGROUND_SERVICE_TYPE_MEDIA_PROJECTION
            if (mic && Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
                types = types or ServiceInfo.FOREGROUND_SERVICE_TYPE_MICROPHONE
            }
            startForeground(NOTIFICATION_ID, notification, types)
        } else {
            startForeground(NOTIFICATION_ID, notification)
        }
    }

    private fun changeMicrophone(session: Long, active: Boolean): Boolean {
        if (session == 0L || session != projectionSession || audio == null) return false
        if (active) {
            // Called synchronously by the visible Activity, before opening AudioRecord.
            if (!AudioEngine.canRecord(this)) return false
            try {
                enterForeground(buildNotification("Sharing screen and microphone", true), true)
                micForeground = true
            } catch (_: RuntimeException) {
                return false
            }
        }
        val applied = RustmoteNative.nativeSetAudio(session, 1, if (active) 1 else 0) == 0
        audio?.refresh()
        if (!active || !applied) dropMicrophoneType()
        return applied
    }

    private fun dropMicrophoneType() {
        if (!micForeground) return
        micForeground = false
        runCatching { enterForeground(buildNotification("Sharing screen with paired PC")) }
            .onFailure { mainHandler.post { stopEverything() } }
    }

    private fun startCaptureFromIntent(intent: Intent) {
        val requested = intent.getLongExtra(EXTRA_SESSION, 0L)
        val state = AudioState(RustmoteNative.nativeAudioState())
        if (!state.ownsProjection(requested)) {
            if (mediaProjection == null) {
                runCatching { enterForeground(buildNotification("Sharing request expired")) }
                stopSelf()
            }
            return
        }
        if (mediaProjection != null) {
            if (projectionSession != requested) return
            val newMaxWidth = intent.getIntExtra(EXTRA_MAX_WIDTH, maxWidth)
            val newMaxHeight = intent.getIntExtra(EXTRA_MAX_HEIGHT, maxHeight)
            val newFps = intent.getIntExtra(EXTRA_FPS, fps).coerceIn(1, 120)
            intent.getIntExtra(EXTRA_BITRATE_KBPS, 0)
                .takeIf { it > 0 }
                ?.let(::applyBitrateOnMain)
            if (newMaxWidth != maxWidth || newMaxHeight != maxHeight || newFps != fps) {
                maxWidth = newMaxWidth
                maxHeight = newMaxHeight
                fps = newFps
                scheduleReconfigure(contentWidth.coerceAtLeast(width), contentHeight.coerceAtLeast(height))
            }
            return
        }
        projectionSession = requested
        val resultCode = intent.getIntExtra(EXTRA_RESULT_CODE, Activity.RESULT_CANCELED)
        val resultData: Intent? = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
            intent.getParcelableExtra(EXTRA_RESULT_DATA, Intent::class.java)
        } else {
            @Suppress("DEPRECATION")
            intent.getParcelableExtra(EXTRA_RESULT_DATA)
        }
        if (resultCode != Activity.RESULT_OK || resultData == null) {
            // The service was started with startForegroundService(): it MUST
            // enter the foreground state before stopping or Android 12-16
            // throws ForegroundServiceDidNotStartInTimeException.
            runCatching { enterForeground(buildNotification("Screen sharing could not start")) }
            stopEverything()
            return
        }
        val w = CaptureGeometry.even(intent.getIntExtra(EXTRA_WIDTH, 1080))
        val h = CaptureGeometry.even(intent.getIntExtra(EXTRA_HEIGHT, 1920))
        rotationDeg = intent.getIntExtra(EXTRA_ROTATION, 0)
        densityDpi = intent.getIntExtra(EXTRA_DPI, 320)
        refreshMhz = intent.getIntExtra(EXTRA_REFRESH_MHZ, 60_000)
        fps = intent.getIntExtra(EXTRA_FPS, CaptureGeometry.DEFAULT_FPS).coerceIn(1, 120)
        maxWidth = intent.getIntExtra(EXTRA_MAX_WIDTH, 0)
        maxHeight = intent.getIntExtra(EXTRA_MAX_HEIGHT, 0)
        bitrateKbps = intent.getIntExtra(EXTRA_BITRATE_KBPS, 0)
            .takeIf { it > 0 }
            ?.let(CaptureGeometry::clampBitrate)
            ?: CaptureGeometry.DEFAULT_BITRATE_KBPS

        // Android 14-16: foreground service type MUST be active before
        // getMediaProjection(), and the notification must exist first.
        try {
            enterForeground(buildNotification("Sharing screen with paired PC"))
        } catch (t: Throwable) {
            HostEventBus.lastError = "startForeground failed: ${t.message}"
            stopSelf()
            return
        }

        val manager = getSystemService(MediaProjectionManager::class.java)
        val projection = try {
            manager?.getMediaProjection(resultCode, resultData)
        } catch (t: Throwable) {
            HostEventBus.lastError = "getMediaProjection failed: ${t.message}"
            null
        }
        if (projection == null) {
            HostEventBus.lastError = "MediaProjection token unavailable (re-request consent)"
            teardownInternal(closeSession = true)
            return
        }
        mediaProjection = projection
        // Register callback BEFORE createVirtualDisplay (Android 14+ requirement).
        projection.registerCallback(projectionCallback, mainHandler)

        val codec = try {
            buildEncoder(w, h, fps, bitrateKbps)
        } catch (t: Throwable) {
            HostEventBus.lastError = "encoder init failed: ${t.message}"
            teardownInternal(closeSession = true)
            return
        }
        val surface = try {
            codec.createInputSurface().also { codec.start() }
        } catch (t: Throwable) {
            runCatching { codec.release() }
            HostEventBus.lastError = "encoder surface failed: ${t.message}"
            teardownInternal(closeSession = true)
            return
        }
        encoder = codec
        encoderSurface = surface
        width = w
        height = h
        val sourceW = intent.getIntExtra(EXTRA_SOURCE_WIDTH, 0).takeIf { it > 0 } ?: w
        val sourceH = intent.getIntExtra(EXTRA_SOURCE_HEIGHT, 0).takeIf { it > 0 } ?: h
        contentWidth = sourceW
        contentHeight = sourceH
        encodedRotation = rotationDeg
        encodedFps = fps
        startEncoderThread(codec, w, h, rotationDeg)

        val display = try {
            projection.createVirtualDisplay(
                "Rustmote",
                w,
                h,
                densityDpi,
                DisplayManager.VIRTUAL_DISPLAY_FLAG_AUTO_MIRROR,
                surface,
                null,
                null,
            )
        } catch (t: Throwable) {
            HostEventBus.lastError = "createVirtualDisplay failed: ${t.message}"
            null
        }
        if (display == null) {
            teardownInternal(closeSession = true)
            return
        }
        virtualDisplay = display
        val displayManager = getSystemService(DisplayManager::class.java)
        runCatching {
            displayManager?.registerDisplayListener(displayListener, mainHandler)
            displayRegistered = true
        }
        if (!AudioState(RustmoteNative.nativeAudioState()).ownsProjection(projectionSession)) {
            teardownInternal(closeSession = false)
            return
        }
        HostEventBus.captureSession = projectionSession
        audio = AudioEngine(this, projection, projectionSession, ::dropMicrophoneType).also { it.start() }
        HostEventBus.pendingCapture = null
        HostEventBus.onConsentFinished()
        HostRequestNotifier.cancel(this)
        // Advertise the native panel size, never the preset-capped encode size:
        // the viewer computes its quality caps from this topology, and reporting
        // capped dimensions feeds back into ever-shrinking encoders.
        RustmoteBridge.reportDisplay(
            sourceW,
            sourceH,
            CaptureGeometry.dpiScale(densityDpi),
            refreshMhz,
            rotationDeg,
        )
    }

    private fun buildEncoder(w: Int, h: Int, fps: Int, bitrateKbps: Int): MediaCodec {
        fun configure(lowLatency: Boolean, extras: Boolean): MediaCodec {
            val format = MediaFormat.createVideoFormat(MediaFormat.MIMETYPE_VIDEO_AVC, w, h)
            format.setInteger(
                MediaFormat.KEY_COLOR_FORMAT,
                MediaCodecInfo.CodecCapabilities.COLOR_FormatSurface,
            )
            format.setInteger(
                MediaFormat.KEY_BIT_RATE,
                CaptureGeometry.clampBitrate(bitrateKbps) * 1000,
            )
            format.setInteger(MediaFormat.KEY_FRAME_RATE, fps.coerceIn(1, 120))
            format.setInteger(MediaFormat.KEY_I_FRAME_INTERVAL, 2)
            if (extras) {
                runCatching { format.setInteger(MediaFormat.KEY_MAX_B_FRAMES, 0) }
                runCatching { format.setInteger(MediaFormat.KEY_LATENCY, 0) }
                runCatching {
                    format.setLong(MediaFormat.KEY_REPEAT_PREVIOUS_FRAME_AFTER, 100_000L)
                }
            }
            if (lowLatency && Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
                runCatching { format.setInteger(MediaFormat.KEY_LOW_LATENCY, 1) }
            }
            val codec = MediaCodec.createEncoderByType(MediaFormat.MIMETYPE_VIDEO_AVC)
            try {
                codec.configure(format, null, null, MediaCodec.CONFIGURE_FLAG_ENCODE)
                return codec
            } catch (t: Throwable) {
                runCatching { codec.release() }
                throw t
            }
        }
        return try {
            configure(lowLatency = true, extras = true)
        } catch (_: Throwable) {
            try {
                configure(lowLatency = false, extras = true)
            } catch (_: Throwable) {
                configure(lowLatency = false, extras = false)
            }
        }
    }

    private fun startEncoderThread(codec: MediaCodec, w: Int, h: Int, rotation: Int) {
        encoding = true
        val buffer = ByteBuffer.allocateDirect(maxOf(2 * 1024 * 1024, (w * h) / 2))
        val owner = projectionSession
        val thread = Thread({ encodeLoop(codec, w, h, rotation, buffer, owner) }, "rustmote-encoder")
        thread.isDaemon = true
        encoderThread = thread
        thread.start()
    }

    private fun encodeLoop(
        codec: MediaCodec,
        w: Int,
        h: Int,
        rotation: Int,
        buffer: ByteBuffer,
        owner: Long,
    ) {
        val info = MediaCodec.BufferInfo()
        while (encoding) {
            val outIndex = try {
                codec.dequeueOutputBuffer(info, 20_000)
            } catch (_: IllegalStateException) {
                if (encoding) runCatching { Thread.sleep(10) }
                continue
            }
            if (outIndex == MediaCodec.INFO_OUTPUT_FORMAT_CHANGED ||
                outIndex == MediaCodec.INFO_TRY_AGAIN_LATER
            ) {
                continue
            }
            if (outIndex < 0) continue
            try {
                if (info.size > 0) {
                    val out = codec.getOutputBuffer(outIndex)
                    if (out != null) {
                        out.position(info.offset)
                        out.limit(info.offset + info.size)
                        val target = if (info.size <= buffer.capacity()) {
                            buffer
                        } else {
                            ByteBuffer.allocateDirect(info.size + 64)
                        }
                        target.clear()
                        target.put(out)
                        val flags = info.flags
                        var sent = RustmoteNative.nativeSendAccessUnit(
                            owner,
                            target,
                            0,
                            info.size,
                            w,
                            h,
                            rotation,
                            info.presentationTimeUs,
                            flags,
                        )
                        if (sent != 0 && flags and MediaCodec.BUFFER_FLAG_CODEC_CONFIG != 0) {
                            // Rust caches CSD when the frame channel is full; retry once
                            // so a config sample is never silently lost on a race.
                            runCatching { Thread.sleep(5) }
                            sent = RustmoteNative.nativeSendAccessUnit(
                                owner,
                                target,
                                0,
                                info.size,
                                w,
                                h,
                                rotation,
                                info.presentationTimeUs,
                                flags,
                            )
                        }
                        if (sent != 0) {
                            // Non-config frame dropped (slow viewer / no session); the
                            // next IDR requested by the viewer recovers the stream.
                        }
                    }
                }
            } catch (_: Throwable) {
                // Transient send failure: keep the encoder alive.
            } finally {
                runCatching { codec.releaseOutputBuffer(outIndex, false) }
            }
        }
    }

    /** Main thread only. */
    private fun requestKeyFrameOnMain() {
        val codec = encoder ?: return
        runCatching {
            codec.setParameters(
                Bundle().apply { putInt(MediaCodec.PARAMETER_KEY_REQUEST_SYNC_FRAME, 0) },
            )
        }
    }

    /** Main thread only. */
    private fun applyBitrateOnMain(kbps: Int) {
        bitrateKbps = CaptureGeometry.clampBitrate(kbps)
        val codec = encoder ?: return
        runCatching {
            codec.setParameters(
                Bundle().apply {
                    putInt(MediaCodec.PARAMETER_KEY_VIDEO_BITRATE, bitrateKbps * 1000)
                },
            )
        }
    }

    private fun applySelection(request: BridgeEvent.CaptureRequest) {
        if (tearingDown) return
        val newMaxWidth = request.maxWidth.coerceAtLeast(0)
        val newMaxHeight = request.maxHeight.coerceAtLeast(0)
        val newFps = request.targetFps.takeIf { it in 1..120 } ?: fps
        if (newMaxWidth != maxWidth || newMaxHeight != maxHeight || newFps != fps) {
            maxWidth = newMaxWidth
            maxHeight = newMaxHeight
            fps = newFps
            if (mediaProjection != null) {
                scheduleReconfigure(contentWidth.coerceAtLeast(width), contentHeight.coerceAtLeast(height))
            }
        }
    }

    private val projectionCallback = object : MediaProjection.Callback() {
        override fun onStop() {
            mainHandler.post {
                if (!tearingDown) teardownInternal(closeSession = true)
            }
        }

        override fun onCapturedContentResize(width: Int, height: Int) {
            if (tearingDown) return
            contentWidth = width
            contentHeight = height
            scheduleReconfigure(width, height)
        }

        override fun onCapturedContentVisibilityChanged(isVisible: Boolean) {
            if (tearingDown) return
            val message = if (isVisible) {
                "Sharing screen with paired PC"
            } else {
                "Sharing screen (protected content may appear black)"
            }
            runCatching {
                getSystemService(NotificationManager::class.java)
                    ?.notify(NOTIFICATION_ID, buildNotification(message))
            }
        }
    }

    private val displayListener = object : DisplayManager.DisplayListener {
        override fun onDisplayAdded(displayId: Int) = Unit
        override fun onDisplayRemoved(displayId: Int) = Unit
        override fun onDisplayChanged(displayId: Int) {
            if (displayId != Display.DEFAULT_DISPLAY || tearingDown || mediaProjection == null) return
            val metrics = DisplayMetrics()
            val display = getSystemService(WindowManager::class.java)?.defaultDisplay ?: return
            @Suppress("DEPRECATION")
            display.getRealMetrics(metrics)
            val rotation = CaptureGeometry.rotationDegrees(@Suppress("DEPRECATION") display.rotation)
            val currentW = metrics.widthPixels.coerceAtLeast(2)
            val currentH = metrics.heightPixels.coerceAtLeast(2)
            if (rotation != rotationDeg || currentW != contentWidth || currentH != contentHeight) {
                rotationDeg = rotation
                contentWidth = currentW
                contentHeight = currentH
                scheduleReconfigure(currentW, currentH)
            }
        }
    }

    private fun scheduleReconfigure(sourceWidth: Int, sourceHeight: Int) {
        if (tearingDown) return
        reconfigurePending = sourceWidth to sourceHeight
        if (reconfigureScheduled) return
        reconfigureScheduled = true
        mainHandler.postDelayed({
            reconfigureScheduled = false
            val pending = reconfigurePending
            reconfigurePending = null
            if (pending != null) performReconfigure(pending.first, pending.second)
        }, RECONFIGURE_DEBOUNCE_MS)
    }

    private fun performReconfigure(sourceWidth: Int, sourceHeight: Int) {
        if (tearingDown || mediaProjection == null) return
        val (newW, newH) = CaptureGeometry.fitMax(sourceWidth, sourceHeight, maxWidth, maxHeight)
        if (newW == width && newH == height && rotationDeg == encodedRotation && fps == encodedFps) return

        val newCodec = try {
            buildEncoder(newW, newH, fps, bitrateKbps)
        } catch (t: Throwable) {
            HostEventBus.lastError = "encoder reconfigure failed: ${t.message}"
            teardownInternal(closeSession = true)
            return
        }
        val newSurface = try {
            newCodec.createInputSurface().also { newCodec.start() }
        } catch (t: Throwable) {
            runCatching { newCodec.release() }
            HostEventBus.lastError = "encoder surface failed: ${t.message}"
            teardownInternal(closeSession = true)
            return
        }
        val display = virtualDisplay
        if (display == null) {
            teardownInternal(closeSession = true)
            runCatching { newCodec.stop() }
            runCatching { newCodec.release() }
            runCatching { newSurface.release() }
            return
        }
        // Attach the replacement surface BEFORE stopping/releasing the old
        // encoder surface: the VirtualDisplay must never target a freed Surface.
        val attached = runCatching {
            display.setSurface(newSurface)
            display.resize(newW, newH, densityDpi)
        }.isSuccess
        if (!attached) {
            HostEventBus.lastError = "VirtualDisplay reconfigure failed"
            teardownInternal(closeSession = true)
            runCatching { newCodec.stop() }
            runCatching { newCodec.release() }
            runCatching { newSurface.release() }
            return
        }
        // Old surface is no longer the display target; safe to stop/release it.
        stopEncoder()
        encoder = newCodec
        encoderSurface = newSurface
        width = newW
        height = newH
        contentWidth = sourceWidth
        contentHeight = sourceHeight
        encodedRotation = rotationDeg
        encodedFps = fps
        startEncoderThread(newCodec, newW, newH, rotationDeg)
        // New dims/rotation bump stream_gen in Rust; force an IDR carrying new SPS/PPS.
        requestKeyFrameOnMain()
        RustmoteBridge.reportDisplay(
            sourceWidth,
            sourceHeight,
            CaptureGeometry.dpiScale(densityDpi),
            refreshMhz,
            rotationDeg,
        )
    }

    /** Main thread only: stops the encoder thread and releases its codec/surface. */
    private fun stopEncoder() {
        encoding = false
        val thread = encoderThread
        encoderThread = null
        runCatching { thread?.join(700) }
        runCatching { encoder?.stop() }
        runCatching { encoder?.release() }
        runCatching { encoderSurface?.release() }
        encoder = null
        encoderSurface = null
    }

    private fun stopEverything() {
        teardownInternal(closeSession = false)
    }

    private fun teardownInternal(closeSession: Boolean) {
        if (tearingDown) return
        tearingDown = true
        try {
            if (displayRegistered) {
                runCatching {
                    getSystemService(DisplayManager::class.java)
                        ?.unregisterDisplayListener(displayListener)
                }
                displayRegistered = false
            }
            val display = virtualDisplay
            virtualDisplay = null
            if (display != null) {
                // Detach the display surface before the encoder surface is released.
                runCatching { display.setSurface(null) }
                runCatching { display.release() }
            }
            stopEncoder()
            audio?.stop()
            audio = null
            micForeground = false
            val projection = mediaProjection
            mediaProjection = null
            if (projection != null) {
                runCatching { projection.unregisterCallback(projectionCallback) }
                runCatching { projection.stop() }
            }
            if (closeSession) RustmoteBridge.hostCaptureStopped(projectionSession)
            if (HostEventBus.captureSession == projectionSession) HostEventBus.captureSession = 0
            if (HostEventBus.pendingSession == projectionSession) HostEventBus.pendingCapture = null
            projectionSession = 0
            if (instance === this) instance = null
            runCatching { stopForeground(STOP_FOREGROUND_REMOVE) }
            stopSelf()
        } finally {
            tearingDown = false
        }
    }

    private fun buildNotification(text: String, mic: Boolean = false): Notification {
        ensureChannel()
        val open = PendingIntent.getActivity(
            this,
            0,
            Intent(this, MainActivity::class.java).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK),
            PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
        )
        return Notification.Builder(this, CHANNEL_ID)
            .setSmallIcon(android.R.drawable.ic_menu_share)
            .setContentTitle("Rustmote screen sharing")
            .setContentText(text)
            .setContentIntent(open)
            .setOngoing(true)
            .setCategory(Notification.CATEGORY_SERVICE)
            .apply {
                if (mic) {
                    val mute = Intent(this@ScreenCaptureService, ScreenCaptureService::class.java)
                        .setAction(ACTION_MUTE).putExtra(EXTRA_SESSION, projectionSession)
                    val action = PendingIntent.getService(this@ScreenCaptureService, 1, mute,
                        PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE)
                    addAction(Notification.Action.Builder(null, "Mute mic", action).build())
                }
            }
            .build()
    }

    private fun ensureChannel() {
        val manager = getSystemService(NotificationManager::class.java) ?: return
        if (manager.getNotificationChannel(CHANNEL_ID) != null) return
        manager.createNotificationChannel(
            NotificationChannel(
                CHANNEL_ID,
                "Screen sharing",
                NotificationManager.IMPORTANCE_LOW,
            ),
        )
    }
}
