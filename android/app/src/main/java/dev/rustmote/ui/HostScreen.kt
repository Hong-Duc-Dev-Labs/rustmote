package dev.rustmote.ui

import android.Manifest
import android.app.NotificationManager
import android.content.pm.PackageManager
import android.graphics.Color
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
    private val statusDot = View(activity)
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
            setPadding(Cyber.dp(activity, 20), Cyber.dp(activity, 16), Cyber.dp(activity, 20), Cyber.dp(activity, 32))
            setBackgroundColor(Cyber.BG)
        }

        // Top bar: back + host badge.
        content.addView(
            LinearLayout(activity).apply {
                orientation = LinearLayout.HORIZONTAL
                gravity = Gravity.CENTER_VERTICAL
                addView(
                    Cyber.compactButton(activity, "← Back") { activity.showHome() },
                    LinearLayout.LayoutParams(ViewGroup.LayoutParams.WRAP_CONTENT, ViewGroup.LayoutParams.WRAP_CONTENT),
                )
                addView(
                    View(activity),
                    LinearLayout.LayoutParams(0, 1, 1f),
                )
                addView(Cyber.pill(activity, "HOST MODE", Cyber.EMERALD, Cyber.EMERALD_SOFT))
            },
            Cyber.wideParams(activity, 0, 4),
        )
        content.addView(Cyber.title(activity, "HOST PANEL", 24f).apply { letterSpacing = 0.06f })
        content.addView(
            Cyber.monoLabel(activity, "SHARE THIS PHONE · PC → ANDROID", Cyber.MUTED, 11f).apply {
                letterSpacing = 0.1f
                setPadding(0, Cyber.dp(activity, 2), 0, Cyber.dp(activity, 14))
            },
        )

        // Status + endpoint card.
        val statusCard = Cyber.card(activity).apply {
            background = Cyber.rounded(activity, Cyber.PANEL, 16f, Cyber.ACCENT_SOFT, 1f)
            addView(
                LinearLayout(activity).apply {
                    orientation = LinearLayout.HORIZONTAL
                    gravity = Gravity.CENTER_VERTICAL
                    statusDot.background = Cyber.rounded(activity, Cyber.MUTED, 4f)
                    statusDot.layoutParams = LinearLayout.LayoutParams(Cyber.dp(activity, 8), Cyber.dp(activity, 8))
                    addView(statusDot)
                    statusText.apply {
                        setTextColor(Cyber.TEXT)
                        textSize = 13f
                        typeface = Cyber.sans(activity)
                        setPadding(Cyber.dp(activity, 8), 0, 0, 0)
                        text = "No paired PC connected."
                    }
                    addView(statusText)
                },
            )
            addView(
                Cyber.monoLabel(activity, "THIS DEVICE · ENDPOINT ID", Cyber.MUTED, 11f).apply {
                    setPadding(0, Cyber.dp(activity, 12), 0, Cyber.dp(activity, 4))
                },
            )
            endpointText.apply {
                setTextColor(Cyber.ACCENT)
                textSize = 12f
                typeface = Cyber.mono(activity)
                setTextIsSelectable(true)
                setLineSpacing(2f, 1f)
            }
            addView(endpointText)
        }
        content.addView(statusCard, Cyber.wideParams(activity, 0, 10))

        // Host controls card.
        val controlsCard = Cyber.card(activity).apply {
            addView(Cyber.sectionHeader(activity, "Host Controls"))
            hostToggle.apply {
                text = "Start Host"
                textSize = 15f
                isAllCaps = false
                stateListAnimator = null
                minimumHeight = Cyber.dp(activity, 48)
                setTextColor(Cyber.BG)
                typeface = Cyber.sans(activity, Cyber.WEIGHT_MEDIUM)
                background = Cyber.rounded(activity, Cyber.ACCENT, 12f, Cyber.ACCENT, 1f)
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
            addView(hostToggle, Cyber.wideParams(activity, 2, 3))
            addView(
                Cyber.secondaryButton(activity, "Show Pairing QR + 6-digit PIN") {
                    if (!hosting) {
                        toast("Start Host first")
                    } else if (!RustmoteBridge.openPairingWindow()) {
                        toast("Pairing window failed: ${RustmoteBridge.lastError}")
                    }
                },
                Cyber.wideParams(activity, 3, 2),
            )
        }
        content.addView(controlsCard, Cyber.wideParams(activity, 0, 10))

        // Pairing window card.
        pairBox.apply {
            orientation = LinearLayout.VERTICAL
            gravity = Gravity.CENTER_HORIZONTAL
            setPadding(Cyber.dp(activity, 16), Cyber.dp(activity, 16), Cyber.dp(activity, 16), Cyber.dp(activity, 16))
            background = Cyber.rounded(activity, Cyber.CARD, 16f, Cyber.BORDER, 1f)
            visibility = View.GONE
        }
        pairBox.addView(
            Cyber.sectionHeader(activity, "Pairing Window · QR + PIN").apply {
                layoutParams = LinearLayout.LayoutParams(
                    ViewGroup.LayoutParams.MATCH_PARENT,
                    ViewGroup.LayoutParams.WRAP_CONTENT,
                )
            },
        )
        qrImage.apply {
            layoutParams = LinearLayout.LayoutParams(Cyber.dp(activity, 260), Cyber.dp(activity, 260)).apply {
                topMargin = Cyber.dp(activity, 6)
            }
            scaleType = ImageView.ScaleType.FIT_CENTER
            background = Cyber.rounded(activity, Color.WHITE, 12f, Cyber.ACCENT, 1f)
            setPadding(Cyber.dp(activity, 10), Cyber.dp(activity, 10), Cyber.dp(activity, 10), Cyber.dp(activity, 10))
        }
        pairBox.addView(qrImage)
        pinText.apply {
            setTextColor(Cyber.ACCENT)
            textSize = 34f
            typeface = Cyber.mono(activity, Cyber.WEIGHT_BOLD)
            letterSpacing = 0.14f
            setPadding(0, Cyber.dp(activity, 14), 0, Cyber.dp(activity, 2))
        }
        pairBox.addView(pinText)
        pairBox.addView(
            Cyber.label(
                activity,
                "Scan the QR code on the PC viewer or type the 6-digit PIN. " +
                    "Verify the 4-digit SAS on both screens before approving.",
                Cyber.TEXT_DIM,
                12f,
            ).apply {
                gravity = Gravity.CENTER
                setPadding(0, Cyber.dp(activity, 4), 0, Cyber.dp(activity, 8))
            },
        )
        pairBox.addView(
            Cyber.secondaryButton(activity, "Close Pairing Window") {
                RustmoteBridge.closePairingWindow()
                pairBox.visibility = View.GONE
            },
            LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT,
                ViewGroup.LayoutParams.WRAP_CONTENT,
            ),
        )
        content.addView(pairBox, Cyber.wideParams(activity, 0, 10))

        // Capture consent prompt.
        capturePrompt.apply {
            orientation = LinearLayout.VERTICAL
            setPadding(Cyber.dp(activity, 16), Cyber.dp(activity, 16), Cyber.dp(activity, 16), Cyber.dp(activity, 12))
            background = Cyber.rounded(activity, Cyber.AMBER_SOFT, 16f, Cyber.AMBER, 1f)
            visibility = View.GONE
        }
        capturePrompt.addView(
            TextView(activity).apply {
                setTextColor(Cyber.AMBER)
                textSize = 14f
                typeface = Cyber.sans(activity, Cyber.WEIGHT_SEMIBOLD)
                text = "A paired PC wants to view/control this phone."
            },
        )
        capturePrompt.addView(
            Cyber.primaryButton(activity, "Accept & start screen sharing") {
                HostRequestNotifier.cancel(activity)
                dev.rustmote.host.HostConsentActivity.launch(activity)
            },
            Cyber.wideParams(activity, 8, 2),
        )
        content.addView(capturePrompt, Cyber.wideParams(activity, 0, 10))

        // Permissions & services card.
        val permsCard = Cyber.card(activity).apply {
            addView(Cyber.sectionHeader(activity, "Permissions & Services"))
            permsText.apply {
                setTextColor(Cyber.TEXT)
                textSize = 12f
                typeface = Cyber.mono(activity)
                setPadding(0, Cyber.dp(activity, 2), 0, Cyber.dp(activity, 8))
                setLineSpacing(3f, 1f)
            }
            addView(permsText)
            addView(
                Cyber.secondaryButton(activity, "Enable Accessibility service") {
                    RustmoteAccessibilityService.openAccessibilitySettings(activity)
                },
            )
            addView(
                Cyber.secondaryButton(activity, "App info — Allow restricted settings (Android 13+)") {
                    RustmoteAccessibilityService.openAppDetails(activity)
                },
            )
            addView(
                Cyber.secondaryButton(activity, "IME settings (enable Rustmote Virtual Keyboard)") {
                    ImeSetup.openInputMethodSettings(activity)
                },
            )
            addView(
                Cyber.secondaryButton(activity, "Choose keyboard (1-tap picker)") {
                    ImeSetup.showPicker(activity)
                },
            )
            addView(
                Cyber.secondaryButton(activity, "Allow notifications") {
                    if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
                        activity.requestPermissions(
                            arrayOf(Manifest.permission.POST_NOTIFICATIONS),
                            MainActivity.REQUEST_NOTIFICATIONS,
                        )
                    } else {
                        toast("Notifications are enabled in system settings")
                    }
                },
            )
            addView(
                Cyber.secondaryButton(activity, "Ignore battery optimization") {
                    RustmoteBridge.requestIgnoreBatteryOptimization(activity)
                },
            )
            addView(
                Cyber.label(
                    activity,
                    "Sideloaded APKs show Accessibility greyed out until you open App info → 3-dot menu → " +
                        "\"Allow restricted settings\". Protected (FLAG_SECURE) apps appear black by design. " +
                        "Sharing stops immediately when you tap the system status-bar chip or when the PC " +
                        "disconnects, and your previous keyboard is restored automatically.",
                    Cyber.MUTED,
                    12f,
                ).apply {
                    setPadding(0, Cyber.dp(activity, 8), 0, 0)
                    setLineSpacing(3f, 1f)
                },
            )
        }
        content.addView(permsCard, Cyber.wideParams(activity, 0, 8))

        root = ScrollView(activity).apply {
            setBackgroundColor(Cyber.BG)
            isFillViewport = true
            addView(content)
            Cyber.applySystemBarPadding(this)
        }
    }

    fun refresh() {
        endpointText.text = RustmoteBridge.endpointId()
        hostToggle.text = if (hosting) "Stop Host" else "Start Host"
        hostToggle.setTextColor(if (hosting) Cyber.CORAL else Cyber.BG)
        hostToggle.background = Cyber.rounded(
            activity,
            if (hosting) Cyber.CORAL_SOFT else Cyber.ACCENT,
            12f,
            if (hosting) Cyber.CORAL else Cyber.ACCENT,
            1f,
        )
        statusDot.background = Cyber.rounded(
            activity,
            if (hosting) Cyber.EMERALD else Cyber.MUTED,
            4f,
        )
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
                pinText.text = event.pin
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

    private fun toast(message: String) = Toast.makeText(activity, message, Toast.LENGTH_SHORT).show()
}
