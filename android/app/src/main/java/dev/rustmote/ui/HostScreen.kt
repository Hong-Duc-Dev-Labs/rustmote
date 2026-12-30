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
import dev.rustmote.android.R
import dev.rustmote.bridge.BridgeEvent
import dev.rustmote.bridge.BridgeState
import dev.rustmote.bridge.RustmoteBridge
import dev.rustmote.bridge.SessionKind
import dev.rustmote.host.HostEventBus
import dev.rustmote.host.HostRequestNotifier
import dev.rustmote.host.ImeSetup
import dev.rustmote.host.RustmoteAccessibilityService
import kotlin.math.min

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
    val audioControls = AudioControls(activity, host = true)
    val transferPanel = TransfersPanel(activity, overlay = false)
    private val hostToggle = Button(activity)
    private val pairBox = LinearLayout(activity)
    private val qrImage = ImageView(activity)
    private val pinText = TextView(activity)
    private val permsText = TextView(activity)
    private val capturePrompt = LinearLayout(activity)
    private val sessionCard = LinearLayout(activity)
    private val sessionTitle = TextView(activity)
    private val sessionDetail = TextView(activity)
    private lateinit var pauseInputButton: Button
    private lateinit var clipButton: Button
    private lateinit var disconnectButton: Button

    private var hosting = false
    private var connected = false
    private var connectedPeer = ""
    private var inputPaused = false

    /** The manifest keeps the activity alive across rotation, so the QR side
     *  is recomputed on configuration changes instead of freezing at open. */
    fun updateQrSize() {
        // Cap the QR on short screens: 42% of the panel height keeps the PIN
        // and its instructions on-screen in landscape and on small phones.
        val side = min(
            Studio.dp(activity, 260),
            (activity.resources.displayMetrics.heightPixels * 0.42f).toInt(),
        ).coerceAtLeast(Studio.dp(activity, 120))
        qrImage.layoutParams = LinearLayout.LayoutParams(side, side).apply {
            topMargin = Studio.dp(activity, 6)
        }
    }

    init {
        val content = LinearLayout(activity).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(Studio.dp(activity, 20), Studio.dp(activity, 16), Studio.dp(activity, 20), Studio.dp(activity, 32))
            setBackgroundColor(Studio.STAGE)
        }

        // Top bar: back + host badge.
        content.addView(
            LinearLayout(activity).apply {
                orientation = LinearLayout.HORIZONTAL
                gravity = Gravity.CENTER_VERTICAL
                addView(
                    Studio.compactButton(
                        activity,
                        "Back",
                        iconRes = R.drawable.ic_k_arrow_left,
                    ) { activity.showHome() }.apply {
                        contentDescription = "Back"
                    },
                    LinearLayout.LayoutParams(ViewGroup.LayoutParams.WRAP_CONTENT, ViewGroup.LayoutParams.WRAP_CONTENT),
                )
                addView(
                    View(activity),
                    LinearLayout.LayoutParams(0, 1, 1f),
                )
                addView(Studio.pill(activity, "Host mode", Studio.GOOD, Studio.GOOD_SOFT))
            },
            Studio.wideParams(activity, 0, 10),
        )
        content.addView(
            LinearLayout(activity).apply {
                orientation = LinearLayout.HORIZONTAL
                gravity = Gravity.CENTER_VERTICAL
                addView(
                    Studio.iconBadge(
                        activity,
                        R.drawable.ic_k_cast,
                        Studio.COMMIT,
                        Studio.GOOD_SOFT,
                        40,
                    ),
                )
                addView(
                    LinearLayout(activity).apply {
                        orientation = LinearLayout.VERTICAL
                        addView(Studio.title(activity, "Host panel", 24f))
                        addView(
                            Studio.label(activity, "Share this phone with a paired PC", Studio.MUTE, 12f).apply {
                                setPadding(0, Studio.dp(activity, 2), 0, 0)
                            },
                        )
                    },
                    LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f).apply {
                        marginStart = Studio.dp(activity, 12)
                    },
                )
            },
            Studio.wideParams(activity, 0, 14),
        )

        // Status + endpoint card.
        val statusCard = Studio.card(activity).apply {
            addView(
                LinearLayout(activity).apply {
                    orientation = LinearLayout.HORIZONTAL
                    gravity = Gravity.CENTER_VERTICAL
                    statusDot.background = Studio.rounded(activity, Studio.MUTE, 4f)
                    statusDot.layoutParams = LinearLayout.LayoutParams(Studio.dp(activity, 8), Studio.dp(activity, 8))
                    addView(statusDot)
                    statusText.apply {
                        setTextColor(Studio.INK)
                        textSize = 13f
                        typeface = Studio.sans(activity)
                        setPadding(Studio.dp(activity, 8), 0, 0, 0)
                        text = "No paired PC connected."
                        // Host state changes (connected / pairing / error) are
                        // announced without stealing focus from the QR or PIN.
                        accessibilityLiveRegion = View.ACCESSIBILITY_LIVE_REGION_POLITE
                    }
                    addView(statusText)
                },
            )
            addView(
                LinearLayout(activity).apply {
                    orientation = LinearLayout.HORIZONTAL
                    gravity = Gravity.CENTER_VERTICAL
                    addView(
                        Studio.monoLabel(activity, "Device endpoint", Studio.MUTE, 11f)
                            .apply { setPadding(0, Studio.dp(activity, 8), 0, 0) },
                        LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f),
                    )
                    addView(
                        Studio.iconButton(
                            activity,
                            R.drawable.ic_k_copy,
                            "Copy device endpoint",
                        ) { copyEndpoint() },
                    )
                },
            )
            endpointText.apply {
                setTextColor(Studio.INK)
                textSize = 12f
                typeface = Studio.mono(activity)
                fontFeatureSettings = "tnum"
                setTextIsSelectable(true)
                setLineSpacing(2f, 1f)
            }
            addView(endpointText)
        }
        content.addView(statusCard, Studio.wideParams(activity, 0, 10))

        // Active viewer card: appears only while a PC holds a live host session.
        sessionCard.apply {
            orientation = LinearLayout.VERTICAL
            setPadding(Studio.dp(activity, 16), Studio.dp(activity, 14), Studio.dp(activity, 16), Studio.dp(activity, 14))
            background = Studio.rounded(activity, Studio.TILE, 18f, Studio.EDGE, 1f)
            visibility = View.GONE
        }
        sessionCard.addView(
            Studio.sectionHeader(activity, "Active viewer", R.drawable.ic_k_monitor_check),
        )
        sessionTitle.apply {
            setTextColor(Studio.INK)
            textSize = 15f
            typeface = Studio.sans(activity, Studio.WEIGHT_SEMIBOLD)
            setPadding(0, Studio.dp(activity, 2), 0, 0)
        }
        sessionCard.addView(sessionTitle)
        sessionDetail.apply {
            setTextColor(Studio.MUTE)
            textSize = 12f
            typeface = Studio.sans(activity)
            setPadding(0, Studio.dp(activity, 3), 0, Studio.dp(activity, 8))
        }
        sessionCard.addView(sessionDetail)
        pauseInputButton = Studio.compactButton(
            activity,
            "Pause input",
            iconRes = R.drawable.ic_k_pause,
        ) {
            inputPaused = !inputPaused
            HostEventBus.setHostInputPaused(inputPaused)
            refresh()
        }
        clipButton = Studio.compactButton(
            activity,
            "Send clipboard",
            iconRes = R.drawable.ic_k_clipboard,
        ) { sendClipboardToPc() }.apply {
            contentDescription = "Send phone clipboard to PC"
        }
        val sessionActions = LinearLayout(activity).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
        }
        sessionActions.addView(
            pauseInputButton,
            LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f).apply {
                marginEnd = Studio.dp(activity, 4)
            },
        )
        sessionActions.addView(
            clipButton,
            LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f),
        )
        sessionCard.addView(sessionActions)
        disconnectButton = Studio.dangerButton(
            activity,
            "Disconnect viewer",
            R.drawable.ic_k_unplug,
        ) {
            if (!RustmoteBridge.disconnectHostSession()) {
                toast("Disconnect failed: ${RustmoteBridge.lastError.ifBlank { "no active session" }}")
            } else {
                statusText.text = "Disconnecting viewer…"
            }
        }
        sessionCard.addView(disconnectButton)
        content.addView(sessionCard, Studio.wideParams(activity, 0, 10))

        // Host controls card.
        val controlsCard = Studio.card(activity).apply {
            addView(
                Studio.sectionHeader(activity, "Host controls", R.drawable.ic_k_sliders),
            )
            hostToggle.apply {
                text = "Start host"
                textSize = 15f
                isAllCaps = false
                stateListAnimator = null
                gravity = Gravity.CENTER_VERTICAL or Gravity.START
                minimumHeight = Studio.dp(activity, 48)
                setPadding(
                    Studio.dp(activity, 16),
                    Studio.dp(activity, 10),
                    Studio.dp(activity, 18),
                    Studio.dp(activity, 10),
                )
                Studio.applyLeadingIcon(activity, this, R.drawable.ic_k_play, Studio.ON_COMMIT)
                setTextColor(Studio.ON_COMMIT)
                typeface = Studio.sans(activity, Studio.WEIGHT_SEMIBOLD)
                background = Studio.rippled(activity, Studio.COMMIT, 999f)
                setOnClickListener {
                    if (hosting) {
                        RustmoteBridge.stopHost()
                        hosting = false
                        connected = false
                        connectedPeer = ""
                        inputPaused = false
                        HostEventBus.setHostInputPaused(false)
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
            addView(hostToggle, Studio.wideParams(activity, 2, 3))
            addView(
                Studio.secondaryButton(
                    activity,
                    "Show pairing QR + 6-digit PIN",
                    R.drawable.ic_k_qr_code,
                ) {
                    if (!hosting) {
                        toast("Start Host first")
                    } else if (!RustmoteBridge.openPairingWindow()) {
                        toast("Pairing window failed: ${RustmoteBridge.lastError}")
                    }
                },
                Studio.wideParams(activity, 3, 2),
            )
        }
        controlsCard.addView(audioControls, Studio.wideParams(activity, 2, 2))
        controlsCard.addView(
            Studio.navRow(
                activity,
                R.drawable.ic_k_network,
                "Network & paired devices",
                "Relay, LAN and access list",
            ) { ConnectionSettings(activity).show() },
            Studio.wideParams(activity, 2, 2),
        )
        content.addView(controlsCard, Studio.wideParams(activity, 0, 10))

        // Files live in their own card: the transfer strip is a self-contained
        // list and must not nest its own surface inside the TILE controls card.
        val filesCard = Studio.card(activity).apply {
            addView(Studio.sectionHeader(activity, "Files", R.drawable.ic_k_folder))
            addView(transferPanel, Studio.wideParams(activity, 0, 2))
        }
        content.addView(filesCard, Studio.wideParams(activity, 0, 10))

        // Pairing window card.
        pairBox.apply {
            orientation = LinearLayout.VERTICAL
            gravity = Gravity.CENTER_HORIZONTAL
            setPadding(Studio.dp(activity, 16), Studio.dp(activity, 16), Studio.dp(activity, 16), Studio.dp(activity, 16))
            background = Studio.rounded(activity, Studio.TILE, 18f, Studio.EDGE, 1f)
            visibility = View.GONE
        }
        pairBox.addView(
            Studio.sectionHeader(
                activity,
                "Pairing window · QR + PIN",
                R.drawable.ic_k_qr_code,
            ).apply {
                layoutParams = LinearLayout.LayoutParams(
                    ViewGroup.LayoutParams.MATCH_PARENT,
                    ViewGroup.LayoutParams.WRAP_CONTENT,
                )
            },
        )
        qrImage.apply {
            updateQrSize()
            scaleType = ImageView.ScaleType.FIT_CENTER
            background = Studio.rounded(activity, Color.WHITE, 14f)
            setPadding(Studio.dp(activity, 12), Studio.dp(activity, 12), Studio.dp(activity, 12), Studio.dp(activity, 12))
        }
        pairBox.addView(qrImage)
        pinText.apply {
            setTextColor(Studio.INK)
            textSize = 32f
            typeface = Studio.mono(activity, Studio.WEIGHT_SEMIBOLD)
            fontFeatureSettings = "tnum"
            letterSpacing = 0.12f
            setPadding(0, Studio.dp(activity, 14), 0, Studio.dp(activity, 2))
        }
        pairBox.addView(pinText)
        pairBox.addView(
            Studio.label(
                activity,
                "Scan the QR code on the PC viewer or type the 6-digit PIN. " +
                    "Verify the 4-digit SAS on both screens before approving.",
                Studio.MUTE,
                12f,
            ).apply {
                gravity = Gravity.CENTER
                setPadding(0, Studio.dp(activity, 4), 0, Studio.dp(activity, 8))
            },
        )
        pairBox.addView(
            Studio.secondaryButton(
                activity,
                "Close pairing window",
                R.drawable.ic_k_close,
            ) {
                RustmoteBridge.closePairingWindow()
                pairBox.visibility = View.GONE
            },
            LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT,
                ViewGroup.LayoutParams.WRAP_CONTENT,
            ),
        )
        content.addView(pairBox, Studio.wideParams(activity, 0, 10))

        // Capture consent prompt.
        capturePrompt.apply {
            orientation = LinearLayout.VERTICAL
            setPadding(Studio.dp(activity, 16), Studio.dp(activity, 16), Studio.dp(activity, 16), Studio.dp(activity, 12))
            background = Studio.rounded(activity, Studio.WARN_SOFT, 18f, Studio.WARN, 1f)
            visibility = View.GONE
        }
        capturePrompt.addView(
            LinearLayout(activity).apply {
                orientation = LinearLayout.HORIZONTAL
                gravity = Gravity.CENTER_VERTICAL
                addView(
                    Studio.iconBadge(
                        activity,
                        R.drawable.ic_k_cast,
                        Studio.WARN,
                        Studio.WARN_SOFT,
                        32,
                    ),
                )
                addView(
                    TextView(activity).apply {
                        setTextColor(Studio.WARN)
                        textSize = 14f
                        typeface = Studio.sans(activity, Studio.WEIGHT_SEMIBOLD)
                        text = "A paired PC wants to view/control this phone."
                    },
                    LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f).apply {
                        marginStart = Studio.dp(activity, 10)
                    },
                )
            },
        )
        capturePrompt.addView(
            Studio.primaryButton(
                activity,
                "Accept & start screen sharing",
                R.drawable.ic_k_cast,
            ) {
                HostRequestNotifier.cancel(activity)
                dev.rustmote.host.HostConsentActivity.launch(activity)
            },
            Studio.wideParams(activity, 8, 2),
        )
        content.addView(capturePrompt, Studio.wideParams(activity, 0, 10))

        // Permissions & services card.
        val permsCard = Studio.card(activity).apply {
            addView(
                Studio.sectionHeader(
                    activity,
                    "Permissions & services",
                    R.drawable.ic_k_shield_check,
                ),
            )
            permsText.apply {
                setTextColor(Studio.INK)
                textSize = 12f
                typeface = Studio.mono(activity)
                setPadding(0, Studio.dp(activity, 2), 0, Studio.dp(activity, 8))
                setLineSpacing(3f, 1f)
            }
            addView(permsText)
            addView(
                Studio.secondaryButton(
                    activity,
                    "Enable Accessibility service",
                    R.drawable.ic_k_accessibility,
                ) {
                    RustmoteAccessibilityService.openAccessibilitySettings(activity)
                },
            )
            addView(
                Studio.secondaryButton(
                    activity,
                    "App info · allow restricted settings",
                    R.drawable.ic_k_info,
                ) {
                    RustmoteAccessibilityService.openAppDetails(activity)
                },
            )
            addView(
                Studio.secondaryButton(
                    activity,
                    "IME settings · enable virtual keyboard",
                    R.drawable.ic_k_keyboard,
                ) {
                    ImeSetup.openInputMethodSettings(activity)
                },
            )
            addView(
                Studio.secondaryButton(
                    activity,
                    "Choose keyboard",
                    R.drawable.ic_k_keyboard,
                ) {
                    ImeSetup.showPicker(activity)
                },
            )
            addView(
                Studio.secondaryButton(
                    activity,
                    "Allow notifications",
                    R.drawable.ic_k_bell,
                ) {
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
                Studio.secondaryButton(
                    activity,
                    "Ignore battery optimization",
                    R.drawable.ic_k_zap,
                ) {
                    RustmoteBridge.requestIgnoreBatteryOptimization(activity)
                },
            )
            addView(
                Studio.label(
                    activity,
                    "Sideloaded APKs show Accessibility greyed out until you open App info → 3-dot menu → " +
                        "\"Allow restricted settings\". Protected (FLAG_SECURE) apps appear black by design. " +
                        "Sharing stops immediately when you tap the system status-bar chip or when the PC " +
                        "disconnects, and your previous keyboard is restored automatically.",
                    Studio.MUTE,
                    12f,
                ).apply {
                    setPadding(0, Studio.dp(activity, 8), 0, 0)
                    setLineSpacing(3f, 1f)
                },
            )
        }
        content.addView(permsCard, Studio.wideParams(activity, 0, 8))

        root = ScrollView(activity).apply {
            setBackgroundColor(Studio.STAGE)
            isFillViewport = true
            addView(content)
            Studio.applySystemBarPadding(this)
        }
    }

    fun refresh() {
        endpointText.text = RustmoteBridge.endpointId()
        hostToggle.text = if (hosting) "Stop host" else "Start host"
        Studio.applyLeadingIcon(
            activity,
            hostToggle,
            if (hosting) R.drawable.ic_k_stop else R.drawable.ic_k_play,
            if (hosting) Studio.BAD else Studio.ON_COMMIT,
        )
        hostToggle.setTextColor(if (hosting) Studio.BAD else Studio.ON_COMMIT)
        hostToggle.typeface = Studio.sans(activity, Studio.WEIGHT_SEMIBOLD)
        hostToggle.background = Studio.rippled(
            activity,
            if (hosting) Studio.CTL else Studio.COMMIT,
            999f,
        )
        statusDot.background = Studio.rounded(
            activity,
            if (hosting) Studio.GOOD else Studio.MUTE,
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
        sessionCard.visibility = if (connected) View.VISIBLE else View.GONE
        if (connected) {
            val peer = connectedPeer.ifBlank { "PC" }
            statusText.text = if (inputPaused) {
                "Paired PC connected: $peer · input paused"
            } else {
                "Paired PC connected: $peer"
            }
            sessionTitle.text = connectedPeer.ifBlank { "Paired PC" }
            sessionDetail.text = if (inputPaused) {
                "Screen shared · input paused (view-only)"
            } else {
                "Screen shared · control active"
            }
            pauseInputButton.text = if (inputPaused) "Resume input" else "Pause input"
            pauseInputButton.contentDescription =
                if (inputPaused) "Resume remote input" else "Pause remote input"
            pauseInputButton.isSelected = inputPaused
            Studio.applyLeadingIcon(
                activity,
                pauseInputButton,
                if (inputPaused) R.drawable.ic_k_play else R.drawable.ic_k_pause,
                if (inputPaused) Studio.WARN else Studio.INK,
            )
            pauseInputButton.setTextColor(if (inputPaused) Studio.WARN else Studio.INK)
            pauseInputButton.background = Studio.rippled(
                activity,
                if (inputPaused) Studio.WARN_SOFT else Studio.CTL,
                999f,
            )
        }
    }

    private fun copyEndpoint() {
        val value = RustmoteBridge.endpointId()
        if (value.isEmpty()) {
            toast("Endpoint not ready")
            return
        }
        if (Studio.copyText(activity, "Rustmote endpoint", value)) {
            toast("Endpoint copied")
        } else {
            toast("Copy failed")
        }
    }

    private fun sendClipboardToPc() {
        val text = ClipboardText.read(activity)
        if (text.isEmpty()) {
            toast("Phone clipboard is empty")
            return
        }
        if (RustmoteBridge.sendClipboardText(text)) {
            statusText.text = "Clipboard sent to PC (${text.length} chars)"
        } else {
            toast("Send clipboard failed: ${RustmoteBridge.lastError.ifBlank { "no active session" }}")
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
                if (event.state == BridgeState.DISCONNECTED) {
                    statusText.text = "Paired PC disconnected."
                    connected = false
                    connectedPeer = ""
                    inputPaused = false
                    HostEventBus.setHostInputPaused(false)
                }
                refresh()
            }
            is BridgeEvent.Session -> {
                if (hosting && event.kind == SessionKind.CONNECTED) {
                    connected = true
                    connectedPeer = event.detail.ifBlank { "PC" }
                    inputPaused = false
                    HostEventBus.setHostInputPaused(false)
                } else if (event.kind == SessionKind.DISCONNECTED) {
                    connected = false
                    connectedPeer = ""
                    inputPaused = false
                    HostEventBus.setHostInputPaused(false)
                }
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
