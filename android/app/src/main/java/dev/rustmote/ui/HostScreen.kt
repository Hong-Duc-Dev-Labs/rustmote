package dev.rustmote.ui

import android.Manifest
import android.app.NotificationManager
import android.content.pm.PackageManager
import android.graphics.Color
import android.graphics.Typeface
import android.os.Build
import android.view.Gravity
import android.view.View
import android.view.ViewGroup
import android.widget.Button
import android.widget.ImageView
import android.widget.LinearLayout
import android.widget.ScrollView
import android.widget.TextView
import android.widget.Toast
import dev.rustmote.bridge.BridgeEvent
import dev.rustmote.bridge.BridgeState
import dev.rustmote.bridge.RustmoteBridge
import dev.rustmote.bridge.SessionKind
import dev.rustmote.host.HostEventBus
import dev.rustmote.host.HostRequestNotifier
import dev.rustmote.host.ImeSetup
import dev.rustmote.host.RustmoteAccessibilityService

/**
 * Android Host panel: start/stop host, pairing QR + 6-digit PIN, SAS approval
 * prompts, Android 13-16 Restricted Settings onboarding, IME setup and the
 * foreground consent entry point for MediaProjection.
 */
class HostScreen(private val activity: MainActivity) {
    val root: ScrollView
    private val statusText = TextView(activity)
    private val endpointText = TextView(activity)
    private val hostToggle = Button(activity)
    private val pairBox = LinearLayout(activity)
    private val qrImage = ImageView(activity)
    private val pinText = TextView(activity)
    private val permsText = TextView(activity)
    private val capturePrompt = LinearLayout(activity)

    private var hosting = false

    init {
        val content = LinearLayout(activity).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(36, 48, 36, 48)
            setBackgroundColor(0xFF121212.toInt())
        }
        content.addView(
            button("← Back") { activity.showHome() },
            rowParams(),
        )
        content.addView(title("Host this phone (PC → Android)"))
        statusText.apply {
            setTextColor(0xFFB0BEC5.toInt())
            textSize = 13f
            setPadding(0, 8, 0, 8)
            text = "No paired PC connected."
        }
        content.addView(statusText)
        endpointText.apply {
            setTextColor(0xFFE0E0E0.toInt())
            textSize = 13f
            setTextIsSelectable(true)
            setPadding(0, 0, 0, 12)
        }
        content.addView(endpointText)

        hostToggle.apply {
            text = "Start Host"
            textSize = 15f
            setOnClickListener {
                if (hosting) {
                    RustmoteBridge.stopHost()
                    hosting = false
                    pairBox.visibility = View.GONE
                    statusText.text = "Host stopped."
                } else {
                    if (RustmoteBridge.startHost()) {
                        hosting = true
                        statusText.text = "Hosting. Open the pairing window to show a QR code and PIN."
                    } else {
                        toast("Start host failed: ${RustmoteBridge.lastError}")
                    }
                }
                refresh()
            }
        }
        content.addView(hostToggle, rowParams())
        content.addView(
            button("Show Pairing QR + 6-digit PIN") {
                if (!hosting) {
                    toast("Start Host first")
                } else if (!RustmoteBridge.openPairingWindow()) {
                    toast("Pairing window failed: ${RustmoteBridge.lastError}")
                }
            },
            rowParams(),
        )

        pairBox.apply {
            orientation = LinearLayout.VERTICAL
            gravity = Gravity.CENTER_HORIZONTAL
            setPadding(0, 16, 0, 8)
            visibility = View.GONE
        }
        qrImage.apply {
            layoutParams = LinearLayout.LayoutParams(dp(280), dp(280))
            scaleType = ImageView.ScaleType.FIT_CENTER
            setBackgroundColor(Color.WHITE)
        }
        pairBox.addView(qrImage)
        pinText.apply {
            setTextColor(0xFFFFD54F.toInt())
            textSize = 30f
            typeface = Typeface.MONOSPACE
            setPadding(0, 16, 0, 4)
        }
        pairBox.addView(pinText)
        pairBox.addView(
            bodyText(
                "Scan the QR code on the PC viewer or type the 6-digit PIN. " +
                    "Verify the 4-digit SAS on both screens before approving.",
            ),
        )
        pairBox.addView(
            button("Close Pairing Window") {
                RustmoteBridge.closePairingWindow()
                pairBox.visibility = View.GONE
            },
            rowParams(),
        )
        content.addView(pairBox)

        capturePrompt.apply {
            orientation = LinearLayout.VERTICAL
            setPadding(0, 12, 0, 12)
            visibility = View.GONE
        }
        capturePrompt.addView(
            TextView(activity).apply {
                setTextColor(0xFFFFCC80.toInt())
                textSize = 14f
                text = "A paired PC wants to view/control this phone."
            },
        )
        capturePrompt.addView(
            button("Accept & start screen sharing") {
                HostRequestNotifier.cancel(activity)
                dev.rustmote.host.HostConsentActivity.launch(activity)
            },
            rowParams(),
        )
        content.addView(capturePrompt)

        content.addView(sectionTitle("Permissions & services"))
        permsText.apply {
            setTextColor(0xFFE0E0E0.toInt())
            textSize = 13f
            setPadding(0, 4, 0, 8)
        }
        content.addView(permsText)

        content.addView(
            button("Enable Accessibility service") {
                RustmoteAccessibilityService.openAccessibilitySettings(activity)
            },
            rowParams(),
        )
        content.addView(
            button("App info — Allow restricted settings (Android 13+)") {
                RustmoteAccessibilityService.openAppDetails(activity)
            },
            rowParams(),
        )
        content.addView(
            button("IME settings (enable Rustmote Virtual Keyboard)") {
                ImeSetup.openInputMethodSettings(activity)
            },
            rowParams(),
        )
        content.addView(
            button("Choose keyboard (1-tap picker)") {
                ImeSetup.showPicker(activity)
            },
            rowParams(),
        )
        content.addView(
            button("Allow notifications") {
                if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
                    activity.requestPermissions(arrayOf(Manifest.permission.POST_NOTIFICATIONS), MainActivity.REQUEST_NOTIFICATIONS)
                } else {
                    toast("Notifications are enabled in system settings")
                }
            },
            rowParams(),
        )
        content.addView(
            button("Ignore battery optimization") {
                RustmoteBridge.requestIgnoreBatteryOptimization(activity)
            },
            rowParams(),
        )
        content.addView(
            bodyText(
                "Sideloaded APKs show Accessibility greyed out until you open App info → 3-dot menu → " +
                    "\"Allow restricted settings\". Protected (FLAG_SECURE) apps appear black by design. " +
                    "Sharing stops immediately when you tap the system status-bar chip or when the PC " +
                    "disconnects, and your previous keyboard is restored automatically.",
            ),
        )

        root = ScrollView(activity).apply {
            setBackgroundColor(0xFF121212.toInt())
            addView(content)
        }
    }

    fun refresh() {
        endpointText.text = "This device Endpoint ID:\n${RustmoteBridge.endpointId()}"
        hostToggle.text = if (hosting) "Stop Host" else "Start Host"
        val accessibility = RustmoteAccessibilityService.instance != null ||
            RustmoteAccessibilityService.isServiceEnabledInSettings(activity)
        val imeSelected = ImeSetup.isRustmoteSelected(activity)
        val imeEnabled = ImeSetup.isEnabledInSettings(activity)
        val notifications = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
            activity.checkSelfPermission(Manifest.permission.POST_NOTIFICATIONS) ==
                PackageManager.PERMISSION_GRANTED
        } else {
            activity.getSystemService(NotificationManager::class.java)?.areNotificationsEnabled() == true
        }
        permsText.text = buildString {
            appendLine("Accessibility service: ${if (accessibility) "Enabled" else "Not enabled"}")
            appendLine(
                "Rustmote Virtual Keyboard: " + when {
                    imeSelected -> "Selected"
                    imeEnabled -> "Enabled (not selected — use Choose keyboard)"
                    else -> "Disabled"
                },
            )
            appendLine("Notifications: ${if (notifications) "Allowed" else "Not allowed"}")
            append("Screen capture: ${if (HostEventBus.captureActive) "Active" else "Inactive"}")
        }
        capturePrompt.visibility = if (HostEventBus.pendingCapture != null && !HostEventBus.captureActive) {
            View.VISIBLE
        } else {
            View.GONE
        }
    }

    fun onEvent(event: BridgeEvent) {
        when (event) {
            is BridgeEvent.PairingWindow -> {
                pairBox.visibility = View.VISIBLE
                qrImage.setImageBitmap(QrUtil.encode(event.qrText, 640))
                pinText.text = "PIN: ${event.pin}"
                statusText.text = "Pairing window open (120 s). Endpoint: ${event.endpointId}"
            }
            is BridgeEvent.PairResult -> {
                statusText.text = if (event.accepted) "Pairing approved." else "Pairing rejected."
                refresh()
            }
            is BridgeEvent.PairApproval -> {
                statusText.text = "Pairing request from ${event.deviceName} (SAS ${"%04d".format(event.sas)})"
            }
            is BridgeEvent.CaptureRequest -> {
                statusText.text = "PC requested screen capture — accept the system prompt."
                refresh()
            }
            is BridgeEvent.State -> {
                if (event.state == BridgeState.HOSTING) hosting = true
                if (event.state == BridgeState.IDLE && hosting) statusText.text = "Host idle."
                if (event.state == BridgeState.CONNECTED) statusText.text = "Paired PC connected."
                if (event.state == BridgeState.DISCONNECTED) statusText.text = "Paired PC disconnected."
                refresh()
            }
            is BridgeEvent.Session -> {
                statusText.text = if (event.kind == SessionKind.CONNECTED) {
                    "Paired PC connected: ${event.detail.ifBlank { "PC" }}"
                } else {
                    "Session ended."
                }
                refresh()
            }
            is BridgeEvent.Error -> {
                statusText.text = "Error: ${event.detail}"
            }
            else -> Unit
        }
    }

    private fun title(text: String): TextView = TextView(activity).apply {
        this.text = text
        setTextColor(Color.WHITE)
        textSize = 20f
        setTypeface(typeface, Typeface.BOLD)
        setPadding(0, 8, 0, 12)
    }

    private fun sectionTitle(text: String): TextView = TextView(activity).apply {
        this.text = text
        setTextColor(0xFFFFD54F.toInt())
        textSize = 16f
        setTypeface(typeface, Typeface.BOLD)
        setPadding(0, 20, 0, 6)
    }

    private fun bodyText(text: String): TextView = TextView(activity).apply {
        this.text = text
        setTextColor(0xFFB0BEC5.toInt())
        textSize = 12f
        setPadding(0, 6, 0, 6)
    }

    private fun button(label: String, onClick: () -> Unit): Button = Button(activity).apply {
        text = label
        textSize = 13f
        isAllCaps = false
        setOnClickListener { onClick() }
    }

    private fun rowParams(): LinearLayout.LayoutParams =
        LinearLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT).apply {
            topMargin = dp(4)
            bottomMargin = dp(4)
        }

    private fun dp(value: Int): Int = (value * activity.resources.displayMetrics.density).toInt()

    private fun toast(message: String) = Toast.makeText(activity, message, Toast.LENGTH_SHORT).show()
}
