package dev.rustmote.ui

import android.app.Activity
import android.app.AlertDialog
import android.content.Intent
import android.graphics.Color
import android.graphics.Typeface
import android.os.Bundle
import android.text.InputType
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
    private var hostScreen: HostScreen? = null
    private var viewerScreen: ViewerScreen? = null
    private var viewerShown = false
    private var hostShown = false
    private var awaitingPairResult = false

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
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
            setBackgroundColor(0xFF121212.toInt())
        }
        content.addView(
            TextView(this).apply {
                text = "Rustmote MediaCodec loopback check"
                setTextColor(Color.WHITE)
                textSize = 20f
                setTypeface(typeface, Typeface.BOLD)
                setPadding(0, 0, 0, 24)
            },
        )
        LoopbackCheck.showAndRun(this, content)
        setContentView(ScrollView(this).apply { addView(content) })
    }

    /** Non-blocking on-device JNI/host/pairing-window smoke check (`--ez selfcheck true`). */
    private fun showSelfCheck() {
        val status = TextView(this).apply {
            setTextColor(Color.WHITE)
            textSize = 14f
            setPadding(36, 96, 36, 36)
            text = "Rustmote self-check starting…"
        }
        setContentView(ScrollView(this).apply {
            setBackgroundColor(0xFF121212.toInt())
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
            setPadding(48, 120, 48, 48)
            setBackgroundColor(0xFF121212.toInt())
        }
        content.addView(
            TextView(this).apply {
                text = "Rustmote native bridge failed to initialize:\n\n${RustmoteBridge.lastError}"
                setTextColor(0xFFFF8A80.toInt())
                textSize = 15f
            },
        )
        content.addView(
            Button(this).apply {
                text = "Retry"
                setOnClickListener { recreate() }
            },
        )
        setContentView(content)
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
        val content = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(36, 56, 36, 48)
            setBackgroundColor(0xFF121212.toInt())
        }
        content.addView(
            TextView(this).apply {
                text = "Rustmote"
                setTextColor(Color.WHITE)
                textSize = 28f
                setTypeface(typeface, Typeface.BOLD)
            },
        )
        homeStatus = TextView(this).apply {
            setTextColor(0xFFB0BEC5.toInt())
            textSize = 13f
            setPadding(0, 8, 0, 4)
            text = "Pair Android with your PC over LAN or relay (no ADB, no root)."
        }
        content.addView(homeStatus)
        homeEndpoint = TextView(this).apply {
            setTextColor(0xFFE0E0E0.toInt())
            textSize = 12f
            setTextIsSelectable(true)
            setPadding(0, 0, 0, 16)
        }
        content.addView(homeEndpoint)

        content.addView(
            Button(this).apply {
                text = "Host this phone (PC → Android)"
                textSize = 15f
                isAllCaps = false
                setOnClickListener { showHost() }
            },
            wideParams(),
        )

        content.addView(sectionTitle("Control a PC (Android → Windows)"))
        content.addView(
            TextView(this).apply {
                text = "On the PC host open the pairing window, then enter its Endpoint ID and " +
                    "6-digit PIN here, or scan its QR code. Verify the 4-digit SAS on both screens."
                setTextColor(0xFFB0BEC5.toInt())
                textSize = 13f
                setPadding(0, 0, 0, 12)
            },
        )
        homeHostId = EditText(this).apply {
            hint = "Host Endpoint ID"
            inputType = InputType.TYPE_CLASS_TEXT
            setTextColor(Color.WHITE)
            setHintTextColor(0xFF888888.toInt())
            textSize = 13f
            setText(RustmoteBridge.pairedHostId(this@MainActivity))
        }
        content.addView(homeHostId, wideParams())
        homePin = EditText(this).apply {
            hint = "6-digit PIN"
            inputType = InputType.TYPE_CLASS_NUMBER or InputType.TYPE_NUMBER_VARIATION_PASSWORD
            setTextColor(Color.WHITE)
            setHintTextColor(0xFF888888.toInt())
            textSize = 15f
            maxLines = 1
        }
        content.addView(homePin, wideParams())
        content.addView(
            Button(this).apply {
                text = "Pair with PIN"
                isAllCaps = false
                setOnClickListener { pairWithPin() }
            },
            wideParams(),
        )
        content.addView(
            Button(this).apply {
                text = "Scan QR code"
                isAllCaps = false
                setOnClickListener {
                    runCatching {
                        startActivityForResult(Intent(this@MainActivity, QrScannerActivity::class.java), REQUEST_SCAN_QR)
                    }.onFailure { toast("Camera scanner unavailable: ${it.message}") }
                }
            },
            wideParams(),
        )
        homeQr = EditText(this).apply {
            hint = "QR pairing JSON (paste from PC)"
            inputType = InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_FLAG_MULTI_LINE
            setTextColor(Color.WHITE)
            setHintTextColor(0xFF888888.toInt())
            textSize = 12f
            minLines = 2
        }
        content.addView(homeQr, wideParams())
        content.addView(
            Button(this).apply {
                text = "Pair with pasted QR"
                isAllCaps = false
                setOnClickListener { pairWithQrText(homeQr?.text?.toString().orEmpty()) }
            },
            wideParams(),
        )
        content.addView(
            Button(this).apply {
                text = "Connect to paired host"
                isAllCaps = false
                setOnClickListener {
                    val id = homeHostId?.text?.toString()?.trim().orEmpty()
                    if (id.isEmpty()) toast("Enter or pair a host endpoint ID first") else showViewer(id)
                }
            },
            wideParams(),
        )
        content.addView(
            Button(this).apply {
                text = "Extended Display (PC second screen)"
                isAllCaps = false
                setOnClickListener {
                    val id = homeHostId?.text?.toString()?.trim().orEmpty()
                    if (id.isEmpty()) {
                        toast("Pair or enter the host Endpoint ID first")
                    } else {
                        val intent = Intent(this@MainActivity, ExtendedDisplayActivity::class.java)
                        intent.putExtra(ExtendedDisplayActivity.EXTRA_HOST_ENDPOINT_ID, id)
                        startActivity(intent)
                    }
                }
            },
            wideParams(),
        )
        content.addView(
            Button(this).apply {
                text = "Forget paired host on this phone"
                isAllCaps = false
                setOnClickListener {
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
                }
            },
            wideParams(),
        )
        return ScrollView(this).apply {
            setBackgroundColor(0xFF121212.toInt())
            addView(content)
        }
    }

    private fun refreshHome() {
        homeEndpoint?.text = "This phone's Endpoint ID:\n${RustmoteBridge.endpointId()}"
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

    private fun sectionTitle(text: String): TextView = TextView(this).apply {
        this.text = text
        setTextColor(0xFFFFD54F.toInt())
        textSize = 16f
        setTypeface(typeface, Typeface.BOLD)
        setPadding(0, 24, 0, 8)
    }

    private fun wideParams(): LinearLayout.LayoutParams =
        LinearLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT).apply {
            topMargin = 6
            bottomMargin = 6
        }

    private fun toast(message: String) = Toast.makeText(this, message, Toast.LENGTH_SHORT).show()
}
