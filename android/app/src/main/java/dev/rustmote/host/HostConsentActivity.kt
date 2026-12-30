package dev.rustmote.host

import android.Manifest
import android.app.Activity
import android.os.Build
import dev.rustmote.bridge.RustmoteNative
import dev.rustmote.media.AudioEngine
import dev.rustmote.media.AudioState
import android.content.Context
import android.content.Intent
import android.media.projection.MediaProjectionManager
import android.os.Bundle
import android.util.DisplayMetrics
import android.widget.Toast

/**
 * Foreground consent activity for Android 14-16 MediaProjection rules.
 *
 * Launched directly from the UI when the app is foreground, or from the
 * high-priority notification when backgrounded (a background service may not
 * start a `mediaProjection` FGS and the projection token is single-use).
 */
class HostConsentActivity : Activity() {
    companion object {
        private const val REQUEST_PLAYBACK = 7000
        private const val REQUEST_PROJECTION = 7001

        fun launch(context: Context): Boolean {
            val intent = Intent(context, HostConsentActivity::class.java)
                .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK or Intent.FLAG_ACTIVITY_SINGLE_TOP)
            return runCatching { context.startActivity(intent) }.isSuccess
        }
    }

    private var owner = 0L

    private fun stillPending(): Boolean =
        HostEventBus.pendingCapture != null && HostEventBus.pendingSession == owner &&
            AudioState(RustmoteNative.nativeAudioState()).ownsProjection(owner)

    override fun onSaveInstanceState(outState: Bundle) {
        outState.putLong(ScreenCaptureService.EXTRA_SESSION, owner)
        super.onSaveInstanceState(outState)
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        owner = savedInstanceState?.getLong(ScreenCaptureService.EXTRA_SESSION) ?: HostEventBus.pendingSession
        if (!stillPending()) { finish(); return }
        if (savedInstanceState != null) return
        if (Build.VERSION.SDK_INT >= 29 && AudioState(RustmoteNative.nativeAudioState()).available &&
            !AudioEngine.canRecord(this)) {
            requestPermissions(arrayOf(Manifest.permission.RECORD_AUDIO), REQUEST_PLAYBACK)
        } else requestProjection()
    }

    override fun onRequestPermissionsResult(code: Int, permissions: Array<out String>, results: IntArray) {
        super.onRequestPermissionsResult(code, permissions, results)
        // Denying playback capture must still allow video. Never turn on voice here.
        if (code == REQUEST_PLAYBACK) requestProjection()
    }

    private fun requestProjection() {
        if (!stillPending()) {
            finish()
            return
        }
        val manager = getSystemService(MediaProjectionManager::class.java)
        if (manager == null) {
            Toast.makeText(this, "MediaProjection unavailable", Toast.LENGTH_SHORT).show()
            finish()
            return
        }
        runCatching {
            startActivityForResult(manager.createScreenCaptureIntent(), REQUEST_PROJECTION)
        }.onFailure {
            Toast.makeText(this, "Cannot request screen capture: ${it.message}", Toast.LENGTH_SHORT).show()
            finish()
        }
    }

    override fun onResume() {
        super.onResume()
        AppVisibility.onActivityResumed()
    }

    override fun onPause() {
        AppVisibility.onActivityPaused()
        super.onPause()
    }

    override fun onDestroy() {
        HostEventBus.onConsentFinished()
        super.onDestroy()
    }

    override fun onActivityResult(requestCode: Int, resultCode: Int, data: Intent?) {
        super.onActivityResult(requestCode, resultCode, data)
        if (requestCode != REQUEST_PROJECTION) return
        val request = HostEventBus.pendingCapture
        if (request == null || !stillPending()) {
            // The PC disconnected while the consent dialog was up: starting a
            // foreground capture now would record into a dead session.
            Toast.makeText(this, "Screen sharing request was cancelled", Toast.LENGTH_SHORT).show()
            finish()
            return
        }
        HostRequestNotifier.cancel(this)
        if (resultCode != RESULT_OK || data == null) {
            HostEventBus.pendingCapture = null
            Toast.makeText(this, "Screen sharing was not allowed", Toast.LENGTH_SHORT).show()
            finish()
            return
        }

        val metrics = DisplayMetrics()
        @Suppress("DEPRECATION")
        val display = windowManager.defaultDisplay
        @Suppress("DEPRECATION")
        display.getRealMetrics(metrics)
        val sourceW = metrics.widthPixels.coerceAtLeast(2)
        val sourceH = metrics.heightPixels.coerceAtLeast(2)
        val rotationDeg = CaptureGeometry.rotationDegrees(display.rotation)
        val (targetW, targetH) = CaptureGeometry.fitMax(
            sourceW,
            sourceH,
            request.maxWidth,
            request.maxHeight,
        )
        val serviceIntent = Intent(this, ScreenCaptureService::class.java)
            .setAction(ScreenCaptureService.ACTION_START)
            .putExtra(ScreenCaptureService.EXTRA_SESSION, owner)
            .putExtra(ScreenCaptureService.EXTRA_RESULT_CODE, resultCode)
            .putExtra(ScreenCaptureService.EXTRA_RESULT_DATA, data)
            .putExtra(ScreenCaptureService.EXTRA_WIDTH, targetW)
            .putExtra(ScreenCaptureService.EXTRA_HEIGHT, targetH)
            .putExtra(ScreenCaptureService.EXTRA_SOURCE_WIDTH, sourceW)
            .putExtra(ScreenCaptureService.EXTRA_SOURCE_HEIGHT, sourceH)
            .putExtra(ScreenCaptureService.EXTRA_ROTATION, rotationDeg)
            .putExtra(ScreenCaptureService.EXTRA_DPI, metrics.densityDpi)
            .putExtra(
                ScreenCaptureService.EXTRA_REFRESH_MHZ,
                CaptureGeometry.refreshMhz(@Suppress("DEPRECATION") display.refreshRate),
            )
            .putExtra(
                ScreenCaptureService.EXTRA_FPS,
                request.targetFps.coerceIn(1, 120).takeIf { it > 0 } ?: CaptureGeometry.DEFAULT_FPS,
            )
            .putExtra(ScreenCaptureService.EXTRA_MAX_WIDTH, request.maxWidth)
            .putExtra(ScreenCaptureService.EXTRA_MAX_HEIGHT, request.maxHeight)
            .putExtra(ScreenCaptureService.EXTRA_BITRATE_KBPS, HostEventBus.pendingBitrateKbps)
        startForegroundService(serviceIntent)
        finish()
    }
}
