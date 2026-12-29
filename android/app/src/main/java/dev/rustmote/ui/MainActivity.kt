package dev.rustmote.ui

import android.app.Activity
import android.app.AlertDialog
import android.content.Intent
import android.os.Bundle
import android.text.InputType
import android.view.View
import android.view.ViewGroup
import android.widget.Button
import android.widget.EditText
import android.widget.LinearLayout
import android.widget.ScrollView
import android.widget.TextView
import android.widget.Toast
import dev.rustmote.android.BuildConfig
import dev.rustmote.bridge.BridgeEvent
import dev.rustmote.bridge.RustmoteBridge
import dev.rustmote.bridge.SessionKind
import dev.rustmote.host.AppVisibility

/** Single-activity shell: Home (pairing), Host panel, Viewer screen. */
class MainActivity : Activity(), RustmoteBridge.Listener {
    companion object {
        const val REQUEST_NOTIFICATIONS = 601
        private const val REQUEST_SCAN_QR = 602
        private const val PERMISSIONS_ALL = 0x0F
    }

    private var homeScroll: ScrollView? = null
    private var homeStatus: TextView? = null
    private var homeEndpoint: TextView? = null
    private var homeHostId: EditText? = null
    private var homePin: EditText? = null
    private var homeQr: EditText? = null
    private var homeHostModeButton: Button? = null
    private var homeConnectModeButton: Button? = null
    private var homeHostCard: ViewGroup? = null
    private var homeConnectCard: ViewGroup? = null
    private var hostScreen: HostScreen? = null
    private var viewerScreen: ViewerScreen? = null
    private var viewerShown = false
    private var hostShown = false
    private var awaitingPairResult = false

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        Cyber.applyWindow(this)
        // Diagnostic extras are debug-only; release builds never expose them.
        if (BuildConfig.DEBUG && intent?.getBooleanExtra("loopback", false) == true) {
            showLoopbackCheck()
            return
        }
        if (BuildConfig.DEBUG && intent?.getBooleanExtra("selfcheck", false) == true) {
            showSelfCheck()
            return
        }
        if (!RustmoteBridge.ensureInit(this)) {
            showInitError()
            return
        }
        showHome()
    }

    private fun showLoopbackCheck() {
        val content = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(36, 96, 36, 36)
            setBackgroundColor(Cyber.BG)
        }
        content.addView(
            TextView(this).apply {
                text = "Rustmote MediaCodec loopback check"
                setTextColor(Cyber.ACCENT)
                textSize = 20f
                typeface = Cyber.sans(this@MainActivity, Cyber.WEIGHT_BOLD)
                setPadding(0, 0, 0, 24)
            },
        )
        LoopbackCheck.showAndRun(this, content)
        setContentView(ScrollView(this).apply { addView(content) })
    }

    /** Non-blocking on-device JNI/host/pairing-window smoke check (`--ez selfcheck true`). */
    private fun showSelfCheck() {
        val status = TextView(this).apply {
            setTextColor(Cyber.TEXT)
            textSize = 14f
            typeface = Cyber.sans(this@MainActivity)
            setPadding(36, 96, 36, 36)
            text = "Rustmote self-check starting…"
        }
        setContentView(ScrollView(this).apply {
            setBackgroundColor(Cyber.BG)
            addView(status)
        })
        val lines = java.util.Collections.synchronizedList(ArrayList<String>())
        val logTag = "RustmoteSelfCheck"
        val publish = {
            val snapshot = synchronized(lines) { lines.joinToString("\n") }
            android.util.Log.i(logTag, snapshot.replace("\n", " | "))
            runOnUiThread { status.text = snapshot }
        }
        val listener = object : RustmoteBridge.Listener {
            override fun onBridgeEvent(event: BridgeEvent) {
                when (event) {
                    is BridgeEvent.State -> {
                        lines.add("STATE ${event.state} ${event.detail.take(24)}")
                        publish()
                    }
                    is BridgeEvent.PairingWindow -> {
                        lines.add(
                            "PAIRING_WINDOW pin=${event.pin.length}d qr=${event.qrText.length}B " +
                                "endpoint=${event.endpointId.take(12)}…",
                        )
                        lines.add("SELFCHECK_OK")
                        publish()
                        RustmoteBridge.closePairingWindow()
                        RustmoteBridge.stopHost()
                    }
                    is BridgeEvent.Error -> {
                        lines.add("ERROR ${event.code}: ${event.detail}")
                        publish()
                    }
                    else -> Unit
                }
            }
        }
        Thread({
            val ok = RustmoteBridge.ensureInit(this)
            lines.add("INIT ${if (ok) "OK" else "FAIL ${RustmoteBridge.lastError}"}")
            lines.add("ENDPOINT ${RustmoteBridge.endpointId().take(16)}…")
            publish()
            if (ok) {
                RustmoteBridge.addListener(listener)
                val hostOk = RustmoteBridge.startHost()
                lines.add("START_HOST ${if (hostOk) "OK" else "FAIL ${RustmoteBridge.lastError}"}")
                if (hostOk) {
                    val winOk = RustmoteBridge.openPairingWindow()
                    lines.add("OPEN_WINDOW ${if (winOk) "OK" else "FAIL ${RustmoteBridge.lastError}"}")
                }
                publish()
                val deadline = android.os.SystemClock.elapsedRealtime() + 6000
                while (android.os.SystemClock.elapsedRealtime() < deadline &&
                    synchronized(lines) { lines.none { it.startsWith("SELFCHECK_OK") } }
                ) {
                    Thread.sleep(50)
                }
                if (synchronized(lines) { lines.none { it.startsWith("SELFCHECK_OK") } }) {
                    lines.add("SELFCHECK_TIMEOUT")
                    publish()
                    RustmoteBridge.stopHost()
                }
                RustmoteBridge.removeListener(listener)
            }
        }, "rustmote-selfcheck").apply {
            isDaemon = true
            start()
        }
    }

    private fun showInitError() {
        val content = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(40, 120, 40, 48)
            setBackgroundColor(Cyber.BG)
        }
        content.addView(
            TextView(this).apply {
                text = "Rustmote native bridge failed to initialize:\n\n${RustmoteBridge.lastError}"
                setTextColor(Cyber.CORAL)
                textSize = 15f
                typeface = Cyber.mono(this@MainActivity)
            },
        )
        content.addView(
            Cyber.primaryButton(this, "Retry") { recreate() },
        )
        setContentView(content)
        Cyber.applySystemBarPadding(content)
    }

    override fun onResume() {
        super.onResume()
        AppVisibility.onActivityResumed()
        RustmoteBridge.addListener(this)
        if (hostShown) hostScreen?.refresh()
        if (!viewerShown && !hostShown) refreshHome()
    }

    override fun onPause() {
        RustmoteBridge.removeListener(this)
        AppVisibility.onActivityPaused()
        super.onPause()
    }

    override fun onDestroy() {
        if (viewerScreen != null) viewerScreen?.onHidden()
        super.onDestroy()
    }

    @Deprecated("Deprecated in Java")
    override fun onBackPressed() {
        when {
            viewerShown -> leaveViewer()
            hostShown -> showHome()
            else -> @Suppress("DEPRECATION") super.onBackPressed()
        }
    }

    // ------------------------------------------------------------------
    // Screen navigation
    // ------------------------------------------------------------------

    fun showHome() {
        viewerShown = false
        hostShown = false
        if (homeScroll == null) homeScroll = buildHome()
        setContentView(homeScroll)
        homeScroll?.requestApplyInsets()
        refreshHome()
    }

    fun showHost() {
        if (hostScreen == null) hostScreen = HostScreen(this)
        viewerShown = false
        hostShown = true
        setContentView(hostScreen!!.root)
        hostScreen?.refresh()
    }

    fun leaveViewer() {
        viewerScreen?.onHidden()
        viewerScreen = null
        showHome()
    }

    private fun showViewer(hostEndpointId: String) {
        viewerScreen?.onHidden()
        val screen = ViewerScreen(this, hostEndpointId)
        viewerScreen = screen
        viewerShown = true
        hostShown = false
        setContentView(screen.root)
        screen.onShown()
    }

    // ------------------------------------------------------------------
    // Home (pairing + mode entry)
    // ------------------------------------------------------------------

    private fun buildHome(): ScrollView {
        val pad = Cyber.dp(this, 20)
        val content = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(pad, Cyber.dp(this@MainActivity, 18), pad, Cyber.dp(this@MainActivity, 32))
            setBackgroundColor(Cyber.BG)
        }

        // Brand header: glowing status dot + title + subtitle + mode badge.
        content.addView(
            LinearLayout(this).apply {
                orientation = LinearLayout.HORIZONTAL
                gravity = android.view.Gravity.CENTER_VERTICAL
                addView(Cyber.statusDot(this@MainActivity, Cyber.ACCENT, 10))
                addView(
                    Cyber.title(this@MainActivity, "RUSTMOTE", 26f).apply {
                        letterSpacing = 0.08f
                        setPadding(Cyber.dp(this@MainActivity, 10), 0, 0, 0)
                    },
                    LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f),
                )
                addView(Cyber.pill(this@MainActivity, "PRO LINK", Cyber.ACCENT, Cyber.ACCENT_SOFT))
            },
            Cyber.wideParams(this@MainActivity, 0, 0),
        )
        content.addView(
            Cyber.monoLabel(
                this@MainActivity,
                "CYBER REMOTE DESKTOP · ANDROID",
                Cyber.MUTED,
                11f,
            ).apply {
                letterSpacing = 0.12f
                setPadding(0, Cyber.dp(this@MainActivity, 4), 0, Cyber.dp(this@MainActivity, 16))
            },
        )

        // Hero status card.
        val hero = Cyber.card(this@MainActivity).apply {
            background = Cyber.rounded(this@MainActivity, Cyber.PANEL, 18f, Cyber.ACCENT_SOFT, 1f)
        }
        hero.addView(
            LinearLayout(this@MainActivity).apply {
                orientation = LinearLayout.HORIZONTAL
                gravity = android.view.Gravity.CENTER_VERTICAL
                addView(Cyber.statusDot(this@MainActivity, Cyber.EMERALD, 8))
                homeStatus = TextView(this@MainActivity).apply {
                    setTextColor(Cyber.TEXT)
                    textSize = 13f
                    typeface = Cyber.sans(this@MainActivity)
                    setPadding(Cyber.dp(this@MainActivity, 8), 0, 0, 0)
                    text = "Pair Android with your PC over LAN or relay (no ADB, no root)."
                }
                addView(homeStatus)
            },
        )
        hero.addView(
            Cyber.monoLabel(
                this@MainActivity,
                "THIS PHONE · ENDPOINT ID",
                Cyber.MUTED,
                11f,
            ).apply {
                setPadding(0, Cyber.dp(this@MainActivity, 14), 0, Cyber.dp(this@MainActivity, 4))
            },
        )
        homeEndpoint = TextView(this@MainActivity).apply {
            setTextColor(Cyber.ACCENT)
            textSize = 12f
            typeface = Cyber.mono(this@MainActivity)
            setTextIsSelectable(true)
            setLineSpacing(2f, 1f)
        }
        hero.addView(homeEndpoint)
        content.addView(hero, Cyber.wideParams(this@MainActivity, 0, 10))

        // Hero mode switch: Host this phone / Connect to PC.
        val switchRow = LinearLayout(this@MainActivity).apply {
            orientation = LinearLayout.HORIZONTAL
        }
        val hostModeButton = Cyber.compactButton(this@MainActivity, "HOST PHONE\nPC → Android", false) {}
        val connectModeButton = Cyber.compactButton(this@MainActivity, "CONNECT PC\nAndroid → Windows", true) {}
        hostModeButton.textSize = 12f
        connectModeButton.textSize = 12f
        hostModeButton.minimumHeight = Cyber.dp(this@MainActivity, 56)
        connectModeButton.minimumHeight = Cyber.dp(this@MainActivity, 56)
        switchRow.addView(
            hostModeButton,
            LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f).apply {
                marginEnd = Cyber.dp(this@MainActivity, 5)
            },
        )
        switchRow.addView(
            connectModeButton,
            LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f).apply {
                marginStart = Cyber.dp(this@MainActivity, 5)
            },
        )
        content.addView(switchRow, Cyber.wideParams(this@MainActivity, 0, 10))

        // Host mode card.
        val hostCard = Cyber.card(this@MainActivity).apply {
            addView(Cyber.sectionHeader(this@MainActivity, "Host Mode · PC → Android"))
            addView(
                Cyber.label(
                    this@MainActivity,
                    "Share this phone screen with a paired PC viewer. Open the Host panel to start " +
                        "hosting, show the pairing QR + 6-digit PIN and enable the input services.",
                    Cyber.TEXT_DIM,
                    13f,
                ),
            )
            addView(
                Cyber.primaryButton(this@MainActivity, "Open Host Panel") { showHost() },
                Cyber.wideParams(this@MainActivity, 10, 2),
            )
            visibility = View.GONE
        }
        content.addView(hostCard, Cyber.wideParams(this@MainActivity, 0, 8))

        // Connect mode card.
        val connectCard = Cyber.card(this@MainActivity).apply {
            addView(Cyber.sectionHeader(this@MainActivity, "Connect To PC · Android → Windows"))
            addView(
                Cyber.label(
                    this@MainActivity,
                    "On the PC host open the pairing window, then enter its Endpoint ID and " +
                        "6-digit PIN here, or scan its QR code. Verify the 4-digit SAS on both screens.",
                    Cyber.TEXT_DIM,
                    13f,
                ),
            )
            addView(
                Cyber.monoLabel(this@MainActivity, "HOST ENDPOINT ID", Cyber.MUTED, 11f).apply {
                    setPadding(0, Cyber.dp(this@MainActivity, 14), 0, 0)
                },
            )
            homeHostId = Cyber.styledInput(
                this@MainActivity,
                "Host Endpoint ID",
                InputType.TYPE_CLASS_TEXT,
                RustmoteBridge.pairedHostId(this@MainActivity),
                13f,
            )
            addView(homeHostId)
            addView(
                Cyber.monoLabel(this@MainActivity, "PAIRING PIN", Cyber.MUTED, 11f).apply {
                    setPadding(0, Cyber.dp(this@MainActivity, 8), 0, 0)
                },
            )
            homePin = Cyber.styledInput(
                this@MainActivity,
                "6-digit PIN",
                InputType.TYPE_CLASS_NUMBER or InputType.TYPE_NUMBER_VARIATION_PASSWORD,
                "",
                16f,
            ).apply {
                typeface = Cyber.mono(this@MainActivity, Cyber.WEIGHT_SEMIBOLD)
                letterSpacing = 0.18f
                maxLines = 1
            }
            addView(homePin)
            addView(
                Cyber.primaryButton(this@MainActivity, "Pair with PIN") { pairWithPin() },
                Cyber.wideParams(this@MainActivity, 10, 3),
            )
            addView(
                Cyber.violetButton(this@MainActivity, "Scan QR code") {
                    runCatching {
                        startActivityForResult(
                            Intent(this@MainActivity, QrScannerActivity::class.java),
                            REQUEST_SCAN_QR,
                        )
                    }.onFailure { toast("Camera scanner unavailable: ${it.message}") }
                },
                Cyber.wideParams(this@MainActivity, 3, 3),
            )
            addView(
                Cyber.primaryButton(this@MainActivity, "Connect to paired host") {
                    val id = homeHostId?.text?.toString()?.trim().orEmpty()
                    if (id.isEmpty()) {
                        toast("Enter or pair a host endpoint ID first")
                    } else {
                        showViewer(id)
                    }
                },
                Cyber.wideParams(this@MainActivity, 8, 3),
            )
            addView(
                Cyber.monoLabel(this@MainActivity, "OR PASTE QR PAYLOAD", Cyber.MUTED, 11f).apply {
                    setPadding(0, Cyber.dp(this@MainActivity, 14), 0, 0)
                },
            )
            homeQr = Cyber.styledInput(
                this@MainActivity,
                "QR pairing JSON (paste from PC)",
                InputType.TYPE_CLASS_TEXT,
                "",
                12f,
                multiLine = true,
            )
            addView(homeQr)
            addView(
                Cyber.secondaryButton(this@MainActivity, "Pair with pasted QR") {
                    pairWithQrText(homeQr?.text?.toString().orEmpty())
                },
                Cyber.wideParams(this@MainActivity, 3, 3),
            )
        }
        content.addView(connectCard, Cyber.wideParams(this@MainActivity, 0, 10))

        // Quick Extended Display launch card.
        val extendedCard = Cyber.card(this@MainActivity).apply {
            background = Cyber.rounded(this@MainActivity, Cyber.PANEL, 16f, Cyber.VIOLET, 1f)
            addView(Cyber.sectionHeader(this@MainActivity, "Extended Display · Second Screen", Cyber.VIOLET))
            addView(
                Cyber.label(
                    this@MainActivity,
                    "Turn this phone into a wireless extended monitor for your PC (SudoVDA virtual display).",
                    Cyber.TEXT_DIM,
                    13f,
                ),
            )
            addView(
                Cyber.violetButton(this@MainActivity, "Launch Extended Display") {
                    val id = homeHostId?.text?.toString()?.trim().orEmpty()
                    if (id.isEmpty()) {
                        toast("Pair or enter the host Endpoint ID first")
                    } else {
                        val intent = Intent(this@MainActivity, ExtendedDisplayActivity::class.java)
                        intent.putExtra(ExtendedDisplayActivity.EXTRA_HOST_ENDPOINT_ID, id)
                        startActivity(intent)
                    }
                },
                Cyber.wideParams(this@MainActivity, 10, 2),
            )
        }
        content.addView(extendedCard, Cyber.wideParams(this@MainActivity, 0, 10))

        content.addView(
            Cyber.dangerButton(this@MainActivity, "Forget paired host on this phone") {
                val id = homeHostId?.text?.toString()?.trim().orEmpty()
                Thread({
                    val revoked = id.isEmpty() || RustmoteBridge.revokePeer(id)
                    runOnUiThread {
                        if (revoked) {
                            RustmoteBridge.clearPairedHost(this@MainActivity)
                            homeHostId?.setText("")
                            toast("Forgot paired host and revoked its access")
                        } else {
                            toast("Forget failed: ${RustmoteBridge.lastError}")
                        }
                    }
                }, "rustmote-forget").apply { isDaemon = true }.start()
            },
            Cyber.wideParams(this@MainActivity, 12, 2),
        )

        hostModeButton.setOnClickListener { selectHomeMode(host = true) }
        connectModeButton.setOnClickListener { selectHomeMode(host = false) }
        homeHostModeButton = hostModeButton
        homeConnectModeButton = connectModeButton
        homeHostCard = hostCard
        homeConnectCard = connectCard
        selectHomeMode(host = false)

        return ScrollView(this).apply {
            setBackgroundColor(Cyber.BG)
            isFillViewport = true
            addView(content)
            Cyber.applySystemBarPadding(this)
        }
    }

    private fun selectHomeMode(host: Boolean) {
        homeHostCard?.visibility = if (host) View.VISIBLE else View.GONE
        homeConnectCard?.visibility = if (host) View.GONE else View.VISIBLE
        styleModeButton(homeHostModeButton, host)
        styleModeButton(homeConnectModeButton, !host)
    }

    private fun styleModeButton(button: Button?, active: Boolean) {
        button ?: return
        button.setTextColor(if (active) Cyber.ACCENT else Cyber.TEXT_DIM)
        button.background = Cyber.rounded(
            this,
            if (active) Cyber.ACCENT_SOFT else Cyber.CARD_HI,
            12f,
            if (active) Cyber.ACCENT else Cyber.BORDER,
            1f,
        )
    }

    private fun refreshHome() {
        homeEndpoint?.text = RustmoteBridge.endpointId()
        if (homeHostId != null && homeHostId?.text.isNullOrEmpty()) {
            homeHostId?.setText(RustmoteBridge.pairedHostId(this))
        }
    }

    private fun setHomeStatus(message: String) {
        homeStatus?.text = message
    }

    private fun pairWithPin() {
        val hostId = homeHostId?.text?.toString()?.trim().orEmpty()
        val pin = homePin?.text?.toString()?.trim().orEmpty()
        if (hostId.isEmpty()) {
            toast("Enter the host endpoint ID")
            return
        }
        if (pin.length != 6 || !pin.all { it.isDigit() }) {
            toast("PIN must be 6 digits")
            return
        }
        awaitingPairResult = true
        if (!RustmoteBridge.startPairingPin(hostId, pin)) {
            awaitingPairResult = false
            toast("Pairing start failed: ${RustmoteBridge.lastError}")
        } else {
            setHomeStatus("Connecting to host for SPAKE2 pairing…")
        }
    }

    private fun pairWithQrText(qr: String) {
        val text = qr.trim()
        if (text.isEmpty()) {
            toast("Scan or paste the pairing QR payload first")
            return
        }
        awaitingPairResult = true
        if (!RustmoteBridge.startPairingQr(text)) {
            awaitingPairResult = false
            toast("QR pairing failed: ${RustmoteBridge.lastError}")
        } else {
            setHomeStatus("Pairing via QR ticket…")
        }
    }

    // ------------------------------------------------------------------
    // Bridge events
    // ------------------------------------------------------------------

    override fun onBridgeEvent(event: BridgeEvent) {
        runOnUiThread { handleEvent(event) }
    }

    private fun handleEvent(event: BridgeEvent) {
        when (event) {
            is BridgeEvent.PairSas -> {
                val sas = "%04d".format(event.sas)
                toast("SAS: $sas — confirm it on the host")
                setHomeStatus("SAS $sas — verify it matches the PC, then approve on the PC.")
            }
            is BridgeEvent.PairApproval -> showApprovalDialog(event)
            is BridgeEvent.PairResult -> {
                if (event.accepted) {
                    val id = event.detail.trim()
                    val isEndpoint = id.length >= 32 && id.all { it.isLetterOrDigit() }
                    if (isEndpoint) {
                        homeHostId?.setText(id)
                        toast("Paired with host")
                        setHomeStatus("Paired. Connecting…")
                        if (awaitingPairResult) {
                            awaitingPairResult = false
                            showViewer(id)
                        }
                    } else {
                        toast("Pairing approved")
                    }
                } else if (awaitingPairResult) {
                    awaitingPairResult = false
                    toast("Pairing failed: ${event.detail}")
                    setHomeStatus("Pairing failed: ${event.detail}")
                }
                hostScreen?.onEvent(event)
            }
            is BridgeEvent.PairingWindow -> hostScreen?.onEvent(event)
            is BridgeEvent.CaptureRequest -> {
                hostScreen?.onEvent(event)
                if (hostShown) hostScreen?.refresh()
            }
            is BridgeEvent.Session -> {
                if (viewerShown) viewerScreen?.onEvent(event)
                hostScreen?.onEvent(event)
                if (event.kind == SessionKind.DISCONNECTED) awaitingPairResult = false
            }
            is BridgeEvent.Topology,
            is BridgeEvent.VideoConfig,
            is BridgeEvent.CursorPos,
            is BridgeEvent.Clipboard,
            is BridgeEvent.Bitrate,
            -> if (viewerShown) viewerScreen?.onEvent(event)
            is BridgeEvent.State, is BridgeEvent.Error -> {
                if (viewerShown) viewerScreen?.onEvent(event)
                hostScreen?.onEvent(event)
                if (event is BridgeEvent.Error) setHomeStatus("Error: ${event.detail}")
            }
            else -> Unit
        }
    }

    private fun showApprovalDialog(event: BridgeEvent.PairApproval) {
        val sas = "%04d".format(event.sas)
        val message = "Device: ${event.deviceName}\nEndpoint: ${event.endpointId}\n\n" +
            "SAS code: $sas\n\nApprove only if this code matches the one shown on the PC."
        AlertDialog.Builder(this)
            .setTitle("Pairing request")
            .setMessage(message)
            .setPositiveButton("Approve (View + Control)") { _, _ ->
                RustmoteBridge.approvePairing(event.requestId, PERMISSIONS_ALL)
            }
            .setNegativeButton("Reject") { _, _ ->
                RustmoteBridge.approvePairing(event.requestId, 0)
            }
            .setCancelable(false)
            .show()
    }

    override fun onActivityResult(requestCode: Int, resultCode: Int, data: Intent?) {
        super.onActivityResult(requestCode, resultCode, data)
        if (requestCode == REQUEST_SCAN_QR && resultCode == RESULT_OK) {
            val qr = data?.getStringExtra(QrScannerActivity.EXTRA_QR_RESULT)
            if (!qr.isNullOrBlank()) {
                homeQr?.setText(qr)
                pairWithQrText(qr)
            }
        }
    }

    override fun onRequestPermissionsResult(
        requestCode: Int,
        permissions: Array<out String>,
        grantResults: IntArray,
    ) {
        super.onRequestPermissionsResult(requestCode, permissions, grantResults)
        if (requestCode == REQUEST_NOTIFICATIONS) hostScreen?.refresh()
    }

    private fun toast(message: String) = Toast.makeText(this, message, Toast.LENGTH_SHORT).show()
}
