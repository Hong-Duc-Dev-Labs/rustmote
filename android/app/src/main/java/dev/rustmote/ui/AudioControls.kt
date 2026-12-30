package dev.rustmote.ui

import android.Manifest
import android.app.Activity
import android.view.Gravity
import android.view.HapticFeedbackConstants
import android.view.View
import android.widget.ImageButton
import android.widget.LinearLayout
import android.widget.Toast
import dev.rustmote.android.R
import dev.rustmote.bridge.RustmoteNative
import dev.rustmote.host.ScreenCaptureService
import dev.rustmote.media.AudioEngine
import dev.rustmote.media.AudioState
import kotlin.math.roundToInt

/**
 * Session-bound controls for the host panel and the two viewer surfaces.
 *
 * [iconsOnly] is the phone-friendly variant: 48dp icon buttons instead of
 * text labels, so the viewer's action bar keeps the status line readable on a
 * narrow screen. The host panel keeps the wider text chips.
 */
class AudioControls(
    private val activity: Activity,
    private val host: Boolean,
    private val iconsOnly: Boolean = false,
) : LinearLayout(activity) {
    companion object { const val REQUEST_MIC = 603 }

    private var requested = 0L
    private val engine = if (!host) AudioEngine(activity.applicationContext) else null
    private val speakerText = Studio.compactButton(
        activity,
        "Speaker",
        iconRes = R.drawable.ic_k_volume,
    ) { toggle(false) }
    private val micText = Studio.compactButton(
        activity,
        "Mic off",
        iconRes = R.drawable.ic_k_mic_off,
    ) { toggle(true) }
    private val speakerIcon = iconButton(R.drawable.ic_k_volume) { toggle(false) }
    private val micIcon = iconButton(R.drawable.ic_k_mic_off) { toggle(true) }
    private val refresh = object : Runnable {
        override fun run() {
            val state = AudioState(RustmoteNative.nativeAudioState())
            visibility = if (state.available && state.host == host) View.VISIBLE else View.GONE
            if (iconsOnly) {
                speakerIcon.setImageResource(
                    if (state.speaker) R.drawable.ic_k_volume else R.drawable.ic_k_volume_off,
                )
                speakerIcon.setColorFilter(if (state.speaker) Studio.INK else Studio.MUTE)
                speakerIcon.contentDescription =
                    if (state.speaker) "Speaker on, tap to mute" else "Speaker muted, tap to unmute"
                micIcon.setImageResource(
                    if (state.microphone) R.drawable.ic_k_mic else R.drawable.ic_k_mic_off,
                )
                micIcon.setColorFilter(if (state.microphone) Studio.BAD else Studio.MUTE)
                micIcon.contentDescription =
                    if (state.microphone) "Microphone live, tap to mute" else "Microphone off, tap to talk"
            } else {
                speakerText.text = if (state.speaker) "Sound on" else "Muted"
                Studio.applyLeadingIcon(
                    activity,
                    speakerText,
                    if (state.speaker) R.drawable.ic_k_volume else R.drawable.ic_k_volume_off,
                    if (state.speaker) Studio.INK else Studio.MUTE,
                )
                speakerText.setTextColor(if (state.speaker) Studio.INK else Studio.MUTE)
                micText.text = if (state.microphone) "Mic live" else "Mic off"
                Studio.applyLeadingIcon(
                    activity,
                    micText,
                    if (state.microphone) R.drawable.ic_k_mic else R.drawable.ic_k_mic_off,
                    if (state.microphone) Studio.BAD else Studio.INK,
                )
                micText.setTextColor(if (state.microphone) Studio.BAD else Studio.INK)
            }
            postDelayed(this, 200)
        }
    }

    init {
        orientation = HORIZONTAL
        gravity = Gravity.CENTER_VERTICAL
        if (iconsOnly) {
            speakerIcon.background = Studio.rippled(activity, Studio.CTL, 999f)
            micIcon.background = Studio.rippled(activity, Studio.CTL, 999f)
            addView(speakerIcon)
            addView(micIcon)
        } else {
            addView(speakerText)
            addView(micText)
        }
    }

    private fun dp(value: Int): Int = (value * resources.displayMetrics.density).roundToInt()

    private fun iconButton(icon: Int, onClick: () -> Unit): ImageButton =
        ImageButton(activity).apply {
            setImageResource(icon)
            setColorFilter(Studio.INK)
            scaleType = android.widget.ImageView.ScaleType.FIT_CENTER
            setPadding(dp(12), dp(12), dp(12), dp(12))
            minimumWidth = 0
            minimumHeight = 0
            layoutParams = LinearLayout.LayoutParams(dp(48), dp(48)).apply {
                marginEnd = dp(4)
            }
            setOnClickListener {
                performHapticFeedback(HapticFeedbackConstants.KEYBOARD_TAP)
                onClick()
            }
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
