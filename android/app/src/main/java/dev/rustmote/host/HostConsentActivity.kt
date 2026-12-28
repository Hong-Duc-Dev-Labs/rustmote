package dev.rustmote.host

import android.app.Activity
import android.content.Context
import android.content.Intent
import android.media.projection.MediaProjectionManager
import android.os.Bundle
import android.util.DisplayMetrics
import android.widget.Toast
import dev.rustmote.bridge.BridgeEvent

/**
 * Foreground consent activity for Android 14-16 MediaProjection rules.
 *
 * Launched directly from the UI when the app is foreground, or from the
 * high-priority notification when backgrounded (a background service may not
 * start a `mediaProjection` FGS and the projection token is single-use).
 */
class HostConsentActivity : Activity() {
    companion object {
        const val EXTRA_SOURCE = "source"
        private const val REQUEST_PROJECTION = 7001

        fun launch(context: Context) {
            val intent = Intent(context, HostConsentActivity::class.java)
                .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK or Intent.FLAG_ACTIVITY_SINGLE_TOP)
            runCatching { context.startActivity(intent) }
        }
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        if (savedInstanceState != null) return
        if (HostEventBus.pendingCapture == null) {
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

    override fun onActivityResult(requestCode: Int, resultCode: Int, data: Intent?) {
        super.onActivityResult(requestCode, resultCode, data)
        if (requestCode != REQUEST_PROJECTION) return
        HostRequestNotifier.cancel(this)
        if (resultCode != RESULT_OK || data == null) {
            HostEventBus.pendingCapture = null
            Toast.makeText(this, "Screen sharing was not allowed", Toast.LENGTH_SHORT).show()
            finish()
            return
        }
        val request = HostEventBus.pendingCapture
            ?: BridgeEvent.CaptureRequest(1, 0, 0, CaptureGeometry.DEFAULT_FPS)

        val metrics = DisplayMetrics()
        @Suppress("DEPRECATION")
        val display = windowManager.defaultDisplay
        @Suppress("DEPRECATION")
        display.getRealMetrics(metrics)
        val rotationDeg = CaptureGeometry.rotationDegrees(display.rotation)
        val (targetW, targetH) = CaptureGeometry.fitMax(
            metrics.widthPixels,
            metrics.heightPixels,
            request.maxWidth,
            request.maxHeight,
        )
        val serviceIntent = Intent(this, ScreenCaptureService::class.java)
            .setAction(ScreenCaptureService.ACTION_START)
            .putExtra(ScreenCaptureService.EXTRA_RESULT_CODE, resultCode)
            .putExtra(ScreenCaptureService.EXTRA_RESULT_DATA, data)
            .putExtra(ScreenCaptureService.EXTRA_WIDTH, targetW)
            .putExtra(ScreenCaptureService.EXTRA_HEIGHT, targetH)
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
        startForegroundService(serviceIntent)
        finish()
    }
}
