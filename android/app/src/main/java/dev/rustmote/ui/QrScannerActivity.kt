package dev.rustmote.ui

import android.Manifest
import android.app.Activity
import android.content.Intent
import android.content.pm.PackageManager
import android.graphics.Color
import android.graphics.ImageFormat
import android.graphics.Matrix
import android.graphics.RectF
import android.graphics.SurfaceTexture
import android.hardware.camera2.CameraCaptureSession
import android.hardware.camera2.CameraCharacteristics
import android.hardware.camera2.CameraDevice
import android.hardware.camera2.CameraManager
import android.hardware.camera2.CameraMetadata
import android.hardware.camera2.CaptureRequest
import android.hardware.camera2.params.OutputConfiguration
import android.hardware.camera2.params.SessionConfiguration
import android.media.ImageReader
import android.os.Build
import android.os.Bundle
import android.os.Handler
import android.os.HandlerThread
import android.os.Looper
import android.os.SystemClock
import android.util.Log
import android.util.Size
import android.view.Gravity
import android.view.Surface
import android.view.TextureView
import android.view.View
import android.widget.FrameLayout
import android.widget.TextView
import android.widget.Toast
import java.util.concurrent.atomic.AtomicLong
import kotlin.math.abs

/**
 * Camera2 QR scanner for the Rustmote pairing payload (zero Google Play Services).
 *
 * Uses Camera2 + ImageReader YUV frames for ZXing decoding and a TextureView for
 * preview so the preview does not depend on the deprecated Camera1 shim.
 */
class QrScannerActivity : Activity(), TextureView.SurfaceTextureListener {
    companion object {
        const val EXTRA_QR_RESULT = "qr_result"
        private const val REQUEST_CAMERA = 501
        private const val TAG = "RustmoteQr"
        private const val TARGET_WIDTH = 1280
        private const val TARGET_HEIGHT = 720
        private const val DECODE_INTERVAL_MS = 250L
    }

    private lateinit var textureView: TextureView
    private lateinit var statusView: TextView
    private val lastAttemptAt = AtomicLong(0L)
    private val mainHandler = Handler(Looper.getMainLooper())
    private var decoderThread: HandlerThread? = null
    private var decoderHandler: Handler? = null

    private val cameraManager by lazy { getSystemService(CameraManager::class.java) }

    // Camera state is only mutated on the main thread.
    private var cameraDevice: CameraDevice? = null
    private var captureSession: CameraCaptureSession? = null
    private var imageReader: ImageReader? = null
    private var previewSurface: Surface? = null
    private var previewSize = Size(TARGET_WIDTH, TARGET_HEIGHT)
    private var afModes: IntArray? = null
    private var openingCamera = false
    @Volatile
    private var cameraGeneration = 0
    private var resumed = false

    @Volatile
    private var finished = false

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        val thread = HandlerThread("RustmoteQrDecoder").apply { start() }
        decoderThread = thread
        decoderHandler = Handler(thread.looper)

        val root = FrameLayout(this).apply { setBackgroundColor(Color.BLACK) }
        textureView = TextureView(this).apply {
            surfaceTextureListener = this@QrScannerActivity
        }
        root.addView(
            textureView,
            FrameLayout.LayoutParams(
                FrameLayout.LayoutParams.MATCH_PARENT,
                FrameLayout.LayoutParams.MATCH_PARENT,
            ),
        )
        statusView = TextView(this).apply {
            setTextColor(Color.WHITE)
            textSize = 15f
            gravity = Gravity.CENTER
            setBackgroundColor(0x99000000.toInt())
            setPadding(32, 24, 32, 24)
            text = "Starting camera…"
        }
        root.addView(
            statusView,
            FrameLayout.LayoutParams(
                FrameLayout.LayoutParams.MATCH_PARENT,
                FrameLayout.LayoutParams.WRAP_CONTENT,
                Gravity.BOTTOM,
            ),
        )
        setContentView(root)

        if (!hasCameraPermission()) {
            statusView.text = "Camera permission is required to scan the QR code"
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
        if (requestCode != REQUEST_CAMERA) return
        if (grantResults.firstOrNull() == PackageManager.PERMISSION_GRANTED) {
            maybeStartCamera()
        } else {
            val message = "Camera permission is required to scan the QR code"
            showStatus(message)
            Toast.makeText(this, message, Toast.LENGTH_LONG).show()
            finish()
        }
    }

    override fun onResume() {
        super.onResume()
        resumed = true
        maybeStartCamera()
    }

    override fun onPause() {
        resumed = false
        closeCamera()
        super.onPause()
    }

    override fun onDestroy() {
        finished = true
        resumed = false
        closeCamera()
        decoderThread?.quitSafely()
        decoderThread = null
        decoderHandler = null
        super.onDestroy()
    }

    override fun onSurfaceTextureAvailable(surface: SurfaceTexture, width: Int, height: Int) {
        configureTransform(width, height)
        maybeStartCamera()
    }

    override fun onSurfaceTextureSizeChanged(surface: SurfaceTexture, width: Int, height: Int) {
        configureTransform(width, height)
    }

    override fun onSurfaceTextureDestroyed(surface: SurfaceTexture): Boolean {
        closeCamera()
        return true
    }

    override fun onSurfaceTextureUpdated(surface: SurfaceTexture) = Unit

    private fun maybeStartCamera() {
        if (finished || !resumed || !hasCameraPermission()) return
        if (cameraDevice != null || openingCamera) return
        if (!textureView.isAvailable) return
        val decodeHandler = decoderHandler ?: return
        val surfaceTexture = textureView.surfaceTexture ?: return
        try {
            val cameraId = findCameraId()
            if (cameraId == null) {
                failCamera("No camera available")
                return
            }
            val characteristics = cameraManager.getCameraCharacteristics(cameraId)
            val map = characteristics.get(CameraCharacteristics.SCALER_STREAM_CONFIGURATION_MAP)
            val sizes = candidatePreviewSizes(map)
            if (sizes.isEmpty()) {
                failCamera("Camera has no preview sizes")
                return
            }
            val size = sizes.minByOrNull {
                abs(it.width - TARGET_WIDTH) + abs(it.height - TARGET_HEIGHT)
            } ?: sizes.first()
            previewSize = size
            afModes = characteristics.get(CameraCharacteristics.CONTROL_AF_AVAILABLE_MODES)

            surfaceTexture.setDefaultBufferSize(size.width, size.height)
            val surface = Surface(surfaceTexture)
            val reader = ImageReader.newInstance(size.width, size.height, ImageFormat.YUV_420_888, 2)
            val generation = ++cameraGeneration
            previewSurface = surface
            imageReader = reader
            openingCamera = true
            reader.setOnImageAvailableListener(imageListener(generation, reader), decodeHandler)
            configureTransform(textureView.width, textureView.height)
            cameraManager.openCamera(cameraId, deviceCallback(generation), mainHandler)
            Log.d(TAG, "opening camera $cameraId preview=${size.width}x${size.height}")
        } catch (t: Throwable) {
            failCamera("Camera unavailable: ${t.message ?: t.javaClass.simpleName}")
        }
    }

    private fun findCameraId(): String? {
        val ids = cameraManager.cameraIdList
        if (ids.isEmpty()) return null
        var fallback: String? = null
        for (id in ids) {
            val facing = runCatching {
                cameraManager.getCameraCharacteristics(id).get(CameraCharacteristics.LENS_FACING)
            }.getOrNull()
            if (facing == CameraCharacteristics.LENS_FACING_BACK) return id
            if (fallback == null && facing != CameraCharacteristics.LENS_FACING_FRONT) fallback = id
        }
        return fallback ?: ids.firstOrNull()
    }

    private fun candidatePreviewSizes(map: android.hardware.camera2.params.StreamConfigurationMap?): List<Size> {
        val yuv = map?.getOutputSizes(ImageFormat.YUV_420_888)?.toList().orEmpty()
        val texture = map?.getOutputSizes(SurfaceTexture::class.java)?.toList().orEmpty()
        val shared = if (yuv.isNotEmpty() && texture.isNotEmpty()) {
            val supported = texture.toSet()
            yuv.filter { it in supported }
        } else {
            emptyList()
        }
        return shared.ifEmpty { yuv }.ifEmpty { texture }.filter { it.width > 0 && it.height > 0 }
    }

    private fun deviceCallback(generation: Int) = object : CameraDevice.StateCallback() {
        override fun onOpened(camera: CameraDevice) {
            if (generation != cameraGeneration || finished || !resumed) {
                camera.close()
                return
            }
            openingCamera = false
            cameraDevice = camera
            Log.d(TAG, "camera opened")
            createPreviewSession(camera, generation)
        }

        override fun onDisconnected(camera: CameraDevice) {
            camera.close()
            if (generation != cameraGeneration) return
            cameraDevice = null
            openingCamera = false
            failCamera("Camera disconnected")
        }

        override fun onError(camera: CameraDevice, error: Int) {
            camera.close()
            if (generation != cameraGeneration) return
            cameraDevice = null
            openingCamera = false
            failCamera("Camera error ($error)")
        }
    }

    private fun createPreviewSession(camera: CameraDevice, generation: Int) {
        val surface = previewSurface ?: return
        val reader = imageReader ?: return
        val callback = object : CameraCaptureSession.StateCallback() {
            override fun onConfigured(session: CameraCaptureSession) {
                if (generation != cameraGeneration || cameraDevice !== camera || finished) {
                    session.close()
                    return
                }
                captureSession = session
                try {
                    val request = camera.createCaptureRequest(CameraDevice.TEMPLATE_PREVIEW)
                    request.addTarget(surface)
                    request.addTarget(reader.surface)
                    request.set(CaptureRequest.CONTROL_MODE, CameraMetadata.CONTROL_MODE_AUTO)
                    val modes = afModes
                    if (modes != null && modes.contains(CaptureRequest.CONTROL_AF_MODE_CONTINUOUS_PICTURE)) {
                        request.set(
                            CaptureRequest.CONTROL_AF_MODE,
                            CaptureRequest.CONTROL_AF_MODE_CONTINUOUS_PICTURE,
                        )
                    }
                    session.setRepeatingRequest(request.build(), null, mainHandler)
                    hideStatus()
                    Log.d(TAG, "preview streaming ${previewSize.width}x${previewSize.height}")
                } catch (t: Throwable) {
                    failCamera("Camera preview failed: ${t.message ?: t.javaClass.simpleName}")
                }
            }

            override fun onConfigureFailed(session: CameraCaptureSession) {
                session.close()
                if (generation == cameraGeneration) failCamera("Camera preview configuration failed")
            }
        }
        try {
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.P) {
                val config = SessionConfiguration(
                    SessionConfiguration.SESSION_REGULAR,
                    listOf(OutputConfiguration(surface), OutputConfiguration(reader.surface)),
                    mainExecutor,
                    callback,
                )
                camera.createCaptureSession(config)
            } else {
                @Suppress("DEPRECATION")
                camera.createCaptureSession(listOf(surface, reader.surface), callback, mainHandler)
            }
        } catch (t: Throwable) {
            failCamera("Camera preview failed: ${t.message ?: t.javaClass.simpleName}")
        }
    }

    private fun imageListener(generation: Int, reader: ImageReader): ImageReader.OnImageAvailableListener {
        return ImageReader.OnImageAvailableListener {
            if (finished || generation != cameraGeneration) {
                runCatching { reader.acquireLatestImage()?.close() }
                return@OnImageAvailableListener
            }
            val image = runCatching { reader.acquireLatestImage() }.getOrNull() ?: return@OnImageAvailableListener
            try {
                if (finished || generation != cameraGeneration) return@OnImageAvailableListener
                val now = SystemClock.elapsedRealtime()
                if (now - lastAttemptAt.get() < DECODE_INTERVAL_MS) return@OnImageAvailableListener
                lastAttemptAt.set(now)
                val plane = image.planes.firstOrNull() ?: return@OnImageAvailableListener
                val luminance = YuvLuminance.copyYPlane(
                    plane.buffer,
                    image.width,
                    image.height,
                    plane.rowStride,
                    plane.pixelStride,
                ) ?: return@OnImageAvailableListener
                val text = QrUtil.decodeLuminance(luminance, image.width, image.height)
                if (text != null && !finished) {
                    finished = true
                    mainHandler.post {
                        if (!isFinishing && !isDestroyed) {
                            setResult(RESULT_OK, Intent().putExtra(EXTRA_QR_RESULT, text))
                            finish()
                        }
                    }
                }
            } catch (_: Throwable) {
                // A corrupt frame must never crash the scanner.
            } finally {
                image.close()
            }
        }
    }

    private fun closeCamera() {
        cameraGeneration++
        openingCamera = false
        runCatching { captureSession?.close() }
        captureSession = null
        runCatching { cameraDevice?.close() }
        cameraDevice = null
        runCatching { imageReader?.close() }
        imageReader = null
        runCatching { previewSurface?.release() }
        previewSurface = null
    }

    private fun configureTransform(viewWidth: Int, viewHeight: Int) {
        if (viewWidth <= 0 || viewHeight <= 0) return
        val rotation = currentDisplayRotation()
        val matrix = Matrix()
        val viewRect = RectF(0f, 0f, viewWidth.toFloat(), viewHeight.toFloat())
        val bufferRect = RectF(0f, 0f, previewSize.height.toFloat(), previewSize.width.toFloat())
        val centerX = viewRect.centerX()
        val centerY = viewRect.centerY()
        if (rotation == Surface.ROTATION_90 || rotation == Surface.ROTATION_270) {
            bufferRect.offset(centerX - bufferRect.centerX(), centerY - bufferRect.centerY())
            val scale = maxOf(
                viewHeight.toFloat() / previewSize.height,
                viewWidth.toFloat() / previewSize.width,
            )
            matrix.setRectToRect(viewRect, bufferRect, Matrix.ScaleToFit.FILL)
            matrix.postScale(scale, scale, centerX, centerY)
            matrix.postRotate(90f * (rotation - 2), centerX, centerY)
        } else if (rotation == Surface.ROTATION_180) {
            matrix.postRotate(180f, centerX, centerY)
        }
        textureView.setTransform(matrix)
    }

    @Suppress("DEPRECATION")
    private fun currentDisplayRotation(): Int =
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            display?.rotation ?: Surface.ROTATION_0
        } else {
            windowManager.defaultDisplay.rotation
        }

    private fun showStatus(message: String) {
        if (isDestroyed) return
        statusView.text = message
        statusView.visibility = View.VISIBLE
    }

    private fun hideStatus() {
        statusView.visibility = View.GONE
    }

    private fun failCamera(message: String) {
        closeCamera()
        if (finished || isFinishing || isDestroyed) return
        Log.w(TAG, message)
        showStatus(message)
        Toast.makeText(this, message, Toast.LENGTH_LONG).show()
    }
}
