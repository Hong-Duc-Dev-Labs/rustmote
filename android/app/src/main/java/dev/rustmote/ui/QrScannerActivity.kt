package dev.rustmote.ui

import android.Manifest
import android.app.Activity
import android.content.Intent
import android.content.pm.PackageManager
import android.graphics.Color
import android.hardware.Camera
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.os.SystemClock
import android.view.SurfaceHolder
import android.view.SurfaceView
import android.widget.Toast
import java.util.concurrent.Executors
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicLong
import kotlin.math.abs

/** Camera QR scanner for the Rustmote pairing payload (zero Google Play Services). */
class QrScannerActivity : Activity(), SurfaceHolder.Callback {
    companion object {
        const val EXTRA_QR_RESULT = "qr_result"
        private const val REQUEST_CAMERA = 501
    }

    private lateinit var surfaceView: SurfaceView
    private var camera: Camera? = null
    private val decoderExecutor = Executors.newSingleThreadExecutor()
    private val decoding = AtomicBoolean(false)
    private val lastAttemptAt = AtomicLong(0L)
    private val mainHandler = Handler(Looper.getMainLooper())

    @Volatile
    private var finished = false

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        surfaceView = SurfaceView(this).apply {
            setBackgroundColor(Color.BLACK)
            holder.addCallback(this@QrScannerActivity)
        }
        setContentView(surfaceView)
        if (!hasCameraPermission()) {
            requestPermissions(arrayOf(Manifest.permission.CAMERA), REQUEST_CAMERA)
        }
    }

    private fun hasCameraPermission(): Boolean =
        checkSelfPermission(Manifest.permission.CAMERA) == PackageManager.PERMISSION_GRANTED

    override fun onRequestPermissionsResult(
        requestCode: Int,
        permissions: Array<out String>,
        grantResults: IntArray,
    ) {
        super.onRequestPermissionsResult(requestCode, permissions, grantResults)
        if (requestCode == REQUEST_CAMERA) {
            if (grantResults.firstOrNull() == PackageManager.PERMISSION_GRANTED) {
                if (surfaceView.holder.surface.isValid) startCamera(surfaceView.holder)
            } else {
                Toast.makeText(this, "Camera permission is required to scan the QR code", Toast.LENGTH_LONG).show()
                finish()
            }
        }
    }

    override fun surfaceCreated(holder: SurfaceHolder) {
        if (hasCameraPermission()) startCamera(holder)
    }

    override fun surfaceChanged(holder: SurfaceHolder, format: Int, width: Int, height: Int) = Unit

    override fun surfaceDestroyed(holder: SurfaceHolder) {
        stopCamera()
    }

    @Suppress("DEPRECATION")
    private fun startCamera(holder: SurfaceHolder) {
        if (camera != null) return
        try {
            val cam = Camera.open()
            val params = cam.parameters
            val sizes = params.supportedPreviewSizes ?: emptyList()
            val size = sizes.minByOrNull { abs(it.width - 1280) + abs(it.height - 720) }
                ?: sizes.firstOrNull()
                ?: throw IllegalStateException("no preview size")
            params.setPreviewSize(size.width, size.height)
            val focusModes = params.supportedFocusModes
            if (focusModes != null && focusModes.contains(Camera.Parameters.FOCUS_MODE_CONTINUOUS_PICTURE)) {
                params.focusMode = Camera.Parameters.FOCUS_MODE_CONTINUOUS_PICTURE
            }
            cam.parameters = params
            cam.setDisplayOrientation(90)
            cam.setPreviewDisplay(holder)
            val bufferSize = size.width * size.height * 3 / 2
            cam.addCallbackBuffer(ByteArray(bufferSize))
            cam.setPreviewCallbackWithBuffer { data, _ ->
                val camRef = camera
                try {
                    if (data == null || camRef == null || finished) return@setPreviewCallbackWithBuffer
                    val now = SystemClock.elapsedRealtime()
                    if (now - lastAttemptAt.get() < 250L) return@setPreviewCallbackWithBuffer
                    if (!decoding.compareAndSet(false, true)) return@setPreviewCallbackWithBuffer
                    lastAttemptAt.set(now)
                    val width = size.width
                    val height = size.height
                    // Copy the luminance plane before returning the buffer to the camera.
                    val luminance = data.copyOfRange(0, minOf(width * height, data.size))
                    decoderExecutor.execute {
                        try {
                            val text = QrUtil.decodeLuminance(luminance, width, height)
                            if (text != null && !finished) {
                                finished = true
                                mainHandler.post {
                                    setResult(RESULT_OK, Intent().putExtra(EXTRA_QR_RESULT, text))
                                    finish()
                                }
                            }
                        } finally {
                            decoding.set(false)
                        }
                    }
                } finally {
                    // Camera1 delivers exactly one frame per queued callback buffer:
                    // without re-adding it, live scanning stops after the first frame.
                    if (data != null && camRef != null && camera === camRef) {
                        runCatching { camRef.addCallbackBuffer(data) }
                    }
                }
            }
            cam.startPreview()
            camera = cam
        } catch (t: Throwable) {
            Toast.makeText(this, "Camera unavailable: ${t.message}", Toast.LENGTH_LONG).show()
            finish()
        }
    }

    private fun stopCamera() {
        val cam = camera ?: return
        camera = null
        runCatching {
            cam.setPreviewCallbackWithBuffer(null)
            cam.stopPreview()
            cam.release()
        }
    }

    override fun onDestroy() {
        finished = true
        stopCamera()
        decoderExecutor.shutdownNow()
        super.onDestroy()
    }
}
