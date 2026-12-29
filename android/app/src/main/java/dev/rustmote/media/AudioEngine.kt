package dev.rustmote.media

import android.Manifest
import android.content.Context
import android.content.pm.PackageManager
import android.media.AudioAttributes
import android.media.AudioFormat
import android.media.AudioPlaybackCaptureConfiguration
import android.media.AudioRecord
import android.media.AudioTrack
import android.media.MediaRecorder
import android.media.audiofx.AcousticEchoCanceler
import android.media.audiofx.NoiseSuppressor
import android.media.projection.MediaProjection
import android.os.Build
import android.os.Handler
import android.os.Looper
import android.os.Process
import dev.rustmote.bridge.RustmoteNative
import java.nio.ByteBuffer
import java.nio.ByteOrder
import kotlin.concurrent.thread

/** Rust owns Opus, mixing and jitter. Each worker owns one device and one
 * reusable 20 ms buffer. Every JNI call includes the session that opened it. */
class AudioEngine(
    private val context: Context,
    private val projection: MediaProjection? = null,
    private val hostSession: Long = 0,
    private val onMicStopped: () -> Unit = {},
) {
    companion object {
        const val RATE = 48_000
        const val SAMPLES = 960
        fun canRecord(context: Context) =
            context.checkSelfPermission(Manifest.permission.RECORD_AUDIO) == PackageManager.PERMISSION_GRANTED
    }

    private val main = Handler(Looper.getMainLooper())
    private var active = 0L
    private var running = false
    private var system: Worker? = null
    private var mic: Worker? = null
    private var playback: Worker? = null
    private val update = object : Runnable {
        override fun run() {
            if (!running) return
            refresh()
            main.postDelayed(this, 80)
        }
    }

    fun start() {
        if (!running) {
            running = true
            update.run()
        }
    }

    fun refresh() {
        if (!running) return
        val state = AudioState(RustmoteNative.nativeAudioState())
        val host = projection != null
        if (state.id != active) {
            stopDevices()
            active = state.id
        }
        val authorized = state.available && state.host == host && (!host || state.id == hostSession)
        val capture = authorized && canRecord(context)
        val wantMic = capture && state.microphone
        if (authorized && state.microphone && !capture) {
            RustmoteNative.nativeSetAudio(state.id, 1, 0)
        }
        system = reconcile(system, capture && state.system && Build.VERSION.SDK_INT >= 29, 0)
        mic = reconcile(mic, wantMic, 1)
        if (!wantMic) onMicStopped()
        playback = reconcile(playback, authorized && state.playback, if (wantMic) 3 else 2)
    }

    private fun reconcile(old: Worker?, enabled: Boolean, mode: Int): Worker? {
        if (enabled && old != null && old.mode == mode && old.alive()) return old
        old?.stop()
        if (!enabled) return null
        return Worker(active, mode).also { it.start() }
    }

    fun stop() {
        running = false
        main.removeCallbacks(update)
        if (active != 0L) {
            val state = AudioState(RustmoteNative.nativeAudioState())
            if (state.id == active && state.microphone && state.host == (projection != null)) {
                RustmoteNative.nativeSetAudio(active, 1, 0)
            }
        }
        stopDevices()
        active = 0
    }

    private fun stopDevices() {
        system?.stop()
        mic?.stop()
        playback?.stop()
        system = null
        mic = null
        playback = null
    }

    private inner class Worker(val session: Long, val mode: Int) {
        @Volatile private var live = true
        private lateinit var task: Thread

        fun start() {
            task = thread(name = "rustmote-audio-$mode") {
                Process.setThreadPriority(Process.THREAD_PRIORITY_AUDIO)
                while (live) {
                    try {
                        if (mode <= 1) capture(mode == 1) else render(mode == 3)
                        return@thread
                    } catch (e: Exception) {
                        if (!live) return@thread
                        if (mode == 1 && e is SecurityException) {
                            RustmoteNative.nativeSetAudio(session, 1, 0)
                            return@thread
                        }
                        // Device route changed, capture permission revoked or device busy.
                        android.util.Log.w("RustmoteAudio", "Device unavailable: ${e.javaClass.simpleName}")
                        repeat(25) { if (live) Thread.sleep(20) }
                    }
                }
            }
        }

        fun alive() = live && task.isAlive

        fun stop() {
            live = false
            // All device reads and writes are nonblocking. Release the recorder
            // on its own worker before the projection token is stopped.
            task.join()
        }

        private fun capture(voice: Boolean) {
            if (!canRecord(context)) return
            val mask = if (voice) AudioFormat.CHANNEL_IN_MONO else AudioFormat.CHANNEL_IN_STEREO
            val count = if (voice) SAMPLES else SAMPLES * 2
            val format = AudioFormat.Builder().setEncoding(AudioFormat.ENCODING_PCM_16BIT)
                .setSampleRate(RATE).setChannelMask(mask).build()
            val minimum = AudioRecord.getMinBufferSize(RATE, mask, AudioFormat.ENCODING_PCM_16BIT)
            val builder = AudioRecord.Builder().setAudioFormat(format).setBufferSizeInBytes(maxOf(minimum, count * 4))
            if (voice) {
                builder.setAudioSource(MediaRecorder.AudioSource.VOICE_COMMUNICATION)
            } else if (Build.VERSION.SDK_INT >= 29 && projection != null) {
                builder.setAudioPlaybackCaptureConfig(
                    AudioPlaybackCaptureConfiguration.Builder(projection)
                        .addMatchingUsage(AudioAttributes.USAGE_MEDIA)
                        .addMatchingUsage(AudioAttributes.USAGE_GAME)
                        .addMatchingUsage(AudioAttributes.USAGE_UNKNOWN)
                        .excludeUid(Process.myUid())
                        .build(),
                )
            } else return
            val recorder = builder.build()
            var echo: AcousticEchoCanceler? = null
            var noise: NoiseSuppressor? = null
            try {
                if (voice) {
                    if (AcousticEchoCanceler.isAvailable()) {
                        echo = runCatching { AcousticEchoCanceler.create(recorder.audioSessionId) }.getOrNull()
                        runCatching { echo?.enabled = true }
                    }
                    if (NoiseSuppressor.isAvailable()) {
                        noise = runCatching { NoiseSuppressor.create(recorder.audioSessionId) }.getOrNull()
                        runCatching { noise?.enabled = true }
                    }
                }
                val samples = ShortArray(count)
                val buffer = ByteBuffer.allocateDirect(count * 2).order(ByteOrder.nativeOrder())
                val words = buffer.asShortBuffer()
                recorder.startRecording()
                check(recorder.recordingState == AudioRecord.RECORDSTATE_RECORDING)
                var cursor = 0
                var restart = 1
                while (live) {
                    val n = recorder.read(samples, cursor, count - cursor, AudioRecord.READ_NON_BLOCKING)
                    check(n >= 0)
                    if (n == 0) { Thread.sleep(2); continue }
                    cursor += n
                    if (cursor == count && live) {
                        words.position(0)
                        words.put(samples)
                        if (RustmoteNative.nativePushAudioPcm(session, mode, buffer, restart) < 0) break
                        cursor = 0
                        restart = 0
                    }
                }
            } finally {
                runCatching { recorder.stop() }
                echo?.release()
                noise?.release()
                recorder.release()
            }
        }

        private fun render(voice: Boolean) {
            val mask = AudioFormat.CHANNEL_OUT_STEREO
            val minimum = AudioTrack.getMinBufferSize(RATE, mask, AudioFormat.ENCODING_PCM_16BIT)
            val attributes = AudioAttributes.Builder()
                .setUsage(if (voice) AudioAttributes.USAGE_VOICE_COMMUNICATION else AudioAttributes.USAGE_MEDIA)
                .setContentType(if (voice) AudioAttributes.CONTENT_TYPE_SPEECH else AudioAttributes.CONTENT_TYPE_MUSIC)
                .build()
            val format = AudioFormat.Builder().setEncoding(AudioFormat.ENCODING_PCM_16BIT)
                .setSampleRate(RATE).setChannelMask(mask).build()
            val buffer = ByteBuffer.allocateDirect(SAMPLES * 4).order(ByteOrder.nativeOrder())
            val track = AudioTrack.Builder().setAudioAttributes(attributes).setAudioFormat(format)
                .setPerformanceMode(AudioTrack.PERFORMANCE_MODE_LOW_LATENCY)
                .setBufferSizeInBytes(maxOf(minimum, buffer.capacity())).setTransferMode(AudioTrack.MODE_STREAM).build()
            try {
                track.play()
                var deadline = System.nanoTime()
                while (live) {
                    val now = System.nanoTime()
                    if (now < deadline) { Thread.sleep(1); continue }
                    deadline = maxOf(deadline + 20_000_000, now + 1_000_000)
                    buffer.clear()
                    if (RustmoteNative.nativePullAudioPcm(session, buffer) != 0) break
                    while (live && buffer.hasRemaining()) {
                        val sent = track.write(buffer, buffer.remaining(), AudioTrack.WRITE_NON_BLOCKING)
                        check(sent >= 0)
                        if (sent == 0) Thread.sleep(2)
                    }
                }
            } finally {
                runCatching { track.pause() }
                runCatching { track.flush() }
                track.release()
            }
        }
    }
}
