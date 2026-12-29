package dev.rustmote.ui

import android.Manifest
import android.app.Activity
import android.view.Gravity
import android.view.View
import android.widget.LinearLayout
import android.widget.Toast
import dev.rustmote.bridge.RustmoteNative
import dev.rustmote.host.ScreenCaptureService
import dev.rustmote.media.AudioEngine
import dev.rustmote.media.AudioState

/** Session-bound buttons for both the host panel and the two viewer surfaces. */
class AudioControls(private val activity: Activity, private val host: Boolean) : LinearLayout(activity) {
    companion object { const val REQUEST_MIC = 603 }

    private var requested = 0L
    private val engine = if (!host) AudioEngine(activity.applicationContext) else null
    private val speaker = Studio.compactButton(activity, "Speaker") { toggle(false) }
    private val mic = Studio.compactButton(activity, "Mic off") { toggle(true) }
    private val refresh = object : Runnable {
        override fun run() {
            val state = AudioState(RustmoteNative.nativeAudioState())
            visibility = if (state.available && state.host == host) View.VISIBLE else View.GONE
            speaker.text = if (state.speaker) "Sound on" else "Muted"
            mic.text = if (state.microphone) "Mic live" else "Mic off"
            mic.setTextColor(if (state.microphone) Studio.BAD else Studio.INK)
            postDelayed(this, 200)
        }
    }

    init {
        orientation = HORIZONTAL
        gravity = Gravity.CENTER_VERTICAL
        addView(speaker)
        addView(mic)
    }

    override fun onAttachedToWindow() {
        super.onAttachedToWindow()
        resume()
    }

    override fun onDetachedFromWindow() {
        pause()
        requested = 0
        super.onDetachedFromWindow()
    }

    fun resume() {
        if (!isAttachedToWindow) return
        removeCallbacks(refresh)
        refresh.run()
        engine?.start()
    }

    fun pause() {
        removeCallbacks(refresh)
        engine?.stop()
    }

    private fun toggle(microphone: Boolean) {
        val state = AudioState(RustmoteNative.nativeAudioState())
        if (!state.available || state.host != host) return
        if (!microphone) {
            RustmoteNative.nativeSetAudio(state.id, 0, if (state.speaker) 0 else 1)
        } else if (state.microphone) {
            setMic(state.id, false)
        } else if (AudioEngine.canRecord(activity)) {
            setMic(state.id, true)
        } else {
            requested = state.id
            activity.requestPermissions(arrayOf(Manifest.permission.RECORD_AUDIO), REQUEST_MIC)
        }
    }

    fun permissionResult() {
        val state = AudioState(RustmoteNative.nativeAudioState())
        val granted = AudioEngine.canRecord(activity)
        if (state.host == host && state.acceptsMicResult(requested, granted)) {
            setMic(state.id, true)
        } else if (!granted) {
            Toast.makeText(activity, "Microphone permission denied. Voice stays off.", Toast.LENGTH_SHORT).show()
        }
        requested = 0
    }

    private fun setMic(session: Long, active: Boolean) {
        val ok = if (host) ScreenCaptureService.setMicrophone(session, active)
            else RustmoteNative.nativeSetAudio(session, 1, if (active) 1 else 0) == 0
        if (!ok) Toast.makeText(activity, "Microphone unavailable. Check screen sharing and audio access.", Toast.LENGTH_LONG).show()
        engine?.refresh()
    }
}
