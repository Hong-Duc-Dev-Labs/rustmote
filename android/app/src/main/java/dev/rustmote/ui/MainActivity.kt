package dev.rustmote.ui

import android.app.Activity
import android.app.AlertDialog
import android.content.Intent
import android.net.Uri
import android.os.Bundle
import android.provider.OpenableColumns
import android.text.InputType
import android.view.HapticFeedbackConstants
import android.view.View
import android.view.ViewGroup
import android.widget.Button
import android.widget.EditText
import android.widget.LinearLayout
import android.widget.ScrollView
import android.widget.TextView
import android.widget.Toast
import dev.rustmote.android.BuildConfig
import dev.rustmote.android.R
import dev.rustmote.bridge.BridgeEvent
import dev.rustmote.bridge.RustmoteBridge
import dev.rustmote.bridge.SessionKind
import dev.rustmote.host.AppVisibility

/** Single-activity shell: Home (pairing), Host panel, Viewer screen. */
class MainActivity : Activity(), RustmoteBridge.Listener {
    companion object {
        const val REQUEST_NOTIFICATIONS = 601
        private const val REQUEST_SCAN_QR = 602
        private const val REQUEST_SEND_FILE = 604
        private const val DEFAULT_PAIRED = dev.rustmote.bridge.PeerAccess.DEFAULT_PAIRED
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
    private var homePairedCard: ViewGroup? = null
    private var homePairedId: TextView? = null
    private var homeHostMode = false
    private var hostScreen: HostScreen? = null
    private var viewerScreen: ViewerScreen? = null
    private var viewerShown = false
    private var hostShown = false
    private var awaitingPairResult = false

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        Studio.applyWindow(this)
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
            setBackgroundColor(Studio.STAGE)
        }
        content.addView(
            TextView(this).apply {
                text = "Rustmote MediaCodec loopback check"
                setTextColor(Studio.COMMIT)
                textSize = 20f
                typeface = Studio.sans(this@MainActivity, Studio.WEIGHT_BOLD)
                setPadding(0, 0, 0, 24)
            },
        )
        LoopbackCheck.showAndRun(this, content)
        setContentView(ScrollView(this).apply { addView(content) })
    }

    /** Non-blocking on-device JNI/host/pairing-window smoke check (`--ez selfcheck true`). */
    private fun showSelfCheck() {
        val status = TextView(this).apply {
            setTextColor(Studio.INK)
            textSize = 14f
            typeface = Studio.sans(this@MainActivity)
            setPadding(36, 96, 36, 36)
            text = "Rustmote self-check starting…"
        }
        setContentView(ScrollView(this).apply {
            setBackgroundColor(Studio.STAGE)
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
            setBackgroundColor(Studio.STAGE)
        }
        content.addView(
            TextView(this).apply {
                text = "Rustmote native bridge failed to initialize:\n\n${RustmoteBridge.lastError}"
                setTextColor(Studio.BAD)
                textSize = 15f
                typeface = Studio.mono(this@MainActivity)
            },
        )
        content.addView(
            Studio.primaryButton(this, "Retry") { recreate() },
        )
        setContentView(content)
        Studio.applySystemBarPadding(content)
    }

    override fun onResume() {
        super.onResume()
        AppVisibility.onActivityResumed()
        RustmoteBridge.addListener(this)
        if (viewerShown) viewerScreen?.audioControls?.resume()
        viewerScreen?.transferPanel?.resume()
        hostScreen?.transferPanel?.resume()
        if (hostShown) hostScreen?.refresh()
        if (!viewerShown && !hostShown) refreshHome()
    }

    override fun onConfigurationChanged(newConfig: android.content.res.Configuration) {
        super.onConfigurationChanged(newConfig)
        hostScreen?.updateQrSize()
    }

    override fun onPause() {
        viewerScreen?.audioControls?.pause()
        hostScreen?.transferPanel?.pause()
        viewerScreen?.transferPanel?.pause()
        RustmoteBridge.removeListener(this)
        AppVisibility.onActivityPaused()
        super.onPause()
    }

    override fun onDestroy() {
        if (viewerScreen != null) viewerScreen?.onHidden()
        super.onDestroy()
    }

    /** SAF picker for the "Send file" action; zero AndroidX dependencies. */
    fun pickFileForTransfer() {
        val intent = Intent(Intent.ACTION_OPEN_DOCUMENT).apply {
            addCategory(Intent.CATEGORY_OPENABLE)
            type = "*/*"
            addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
        }
        try {
            startActivityForResult(intent, REQUEST_SEND_FILE)
        } catch (t: Throwable) {
            Toast.makeText(this, "No document picker: ${t.message}", Toast.LENGTH_SHORT).show()
        }
    }

    private fun sendPickedFile(uri: Uri) {
        val name = displayName(uri) ?: "transfer.bin"
        val sent = runCatching {
            contentResolver.openFileDescriptor(uri, "r")?.use { pfd ->
                RustmoteBridge.sendFileDescriptor(pfd.detachFd(), name)
            } ?: -1L
        }.getOrDefault(-1L)
        if (sent < 0) {
            Toast.makeText(this, "Cannot send file: ${RustmoteBridge.lastError}", Toast.LENGTH_LONG).show()
        }
    }

    private fun displayName(uri: Uri): String? = runCatching {
        contentResolver.query(uri, arrayOf(OpenableColumns.DISPLAY_NAME), null, null, null)?.use { cursor ->
            if (cursor.moveToFirst()) cursor.getString(0) else null
        }
    }.getOrNull()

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
        val pad = Studio.dp(this, 20)
        val content = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(pad, Studio.dp(this@MainActivity, 16), pad, Studio.dp(this@MainActivity, 32))
            setBackgroundColor(Studio.STAGE)
        }

        // Brand header: Kubai cast tile + product name + platform pill.
        content.addView(
            LinearLayout(this).apply {
                orientation = LinearLayout.HORIZONTAL
                gravity = android.view.Gravity.CENTER_VERTICAL
                addView(
                    Studio.iconBadge(
                        this@MainActivity,
                        R.drawable.ic_k_cast,
                        Studio.COMMIT,
                        Studio.GOOD_SOFT,
                        42,
                    ),
                )
                addView(
                    LinearLayout(this@MainActivity).apply {
                        orientation = LinearLayout.VERTICAL
                        addView(Studio.title(this@MainActivity, "Rustmote", 24f))
                        addView(
                            Studio.label(
                                this@MainActivity,
                                "Remote desktop · PC ↔ phone",
                                Studio.MUTE,
                                12f,
                            ),
                        )
                    },
                    LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f).apply {
                        marginStart = Studio.dp(this@MainActivity, 12)
                    },
                )
                addView(
                    Studio.pill(
                        this@MainActivity,
                        "Android",
                        Studio.MUTE,
                        Studio.TILE,
                        Studio.EDGE_HI,
                    ),
                )
            },
            Studio.wideParams(this@MainActivity, 0, 12),
        )

        // Mode switch: icon-above-label segmented control.
        val switchRow = LinearLayout(this@MainActivity).apply {
            orientation = LinearLayout.HORIZONTAL
            background = Studio.rounded(this@MainActivity, Studio.CTL, 999f)
            setPadding(
                Studio.dp(this@MainActivity, 4),
                Studio.dp(this@MainActivity, 4),
                Studio.dp(this@MainActivity, 4),
                Studio.dp(this@MainActivity, 4),
            )
        }
        val hostModeButton = Studio.toggleButton(
            this@MainActivity,
            "Host phone",
            R.drawable.ic_k_smartphone,
            false,
        ) {}
        val connectModeButton = Studio.toggleButton(
            this@MainActivity,
            "Connect PC",
            R.drawable.ic_k_monitor,
            true,
        ) {}
        switchRow.addView(
            hostModeButton,
            LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f).apply {
                marginEnd = Studio.dp(this@MainActivity, 2)
            },
        )
        switchRow.addView(
            connectModeButton,
            LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f).apply {
                marginStart = Studio.dp(this@MainActivity, 2)
            },
        )
        content.addView(switchRow, Studio.wideParams(this@MainActivity, 0, 10))

        // Paired-host quick connect: one tap to the most recent PC.
        val pairedCard = Studio.card(this@MainActivity).apply { visibility = View.GONE }
        pairedCard.addView(
            LinearLayout(this@MainActivity).apply {
                orientation = LinearLayout.HORIZONTAL
                gravity = android.view.Gravity.CENTER_VERTICAL
                addView(
                    Studio.iconBadge(
                        this@MainActivity,
                        R.drawable.ic_k_monitor,
                        Studio.INK,
                        Studio.CTL,
                        36,
                    ),
                )
                val pairedText = LinearLayout(this@MainActivity).apply {
                    orientation = LinearLayout.VERTICAL
                    addView(
                        Studio.monoLabel(
                            this@MainActivity,
                            "PAIRED PC",
                            Studio.MUTE,
                            10.5f,
                            bold = true,
                        ),
                    )
                    addView(
                        Studio.label(
                            this@MainActivity,
                            "Saved for one-tap reconnect",
                            Studio.MUTE,
                            11f,
                        ),
                    )
                }
                addView(
                    pairedText,
                    LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f).apply {
                        marginStart = Studio.dp(this@MainActivity, 12)
                    },
                )
                addView(
                    Studio.iconButton(
                        this@MainActivity,
                        R.drawable.ic_k_copy,
                        "Copy paired PC endpoint",
                    ) { copyPairedEndpoint() },
                )
            },
        )
        homePairedId = Studio.monoLabel(this@MainActivity, "", Studio.INK, 13f, bold = true).apply {
            setPadding(0, Studio.dp(this@MainActivity, 8), 0, Studio.dp(this@MainActivity, 2))
        }
        pairedCard.addView(homePairedId)
        val pairedConnect = Studio.primaryButton(
            this@MainActivity,
            "Connect to paired PC",
            R.drawable.ic_k_link,
        ) {}
        pairedConnect.setOnClickListener {
            haptic(pairedConnect)
            val id = RustmoteBridge.pairedHostId(this@MainActivity)
            if (id.isEmpty()) toast("Pair a host first") else showViewer(id)
        }
        pairedCard.addView(pairedConnect, Studio.wideParams(this@MainActivity, 6, 2))
        content.addView(pairedCard, Studio.wideParams(this@MainActivity, 0, 10))
        homePairedCard = pairedCard

        // Host mode card.
        val hostCard = Studio.card(this@MainActivity).apply {
            addView(
                Studio.sectionHeader(
                    this@MainActivity,
                    "Host mode · PC → Android",
                    R.drawable.ic_k_cast,
                ),
            )
            addView(
                Studio.label(
                    this@MainActivity,
                    "Share this phone with a paired PC. Start hosting, show a QR + PIN, and approve the capture request.",
                    Studio.MUTE,
                    13f,
                ),
            )
            addView(
                LinearLayout(this@MainActivity).apply {
                    orientation = LinearLayout.HORIZONTAL
                    gravity = android.view.Gravity.CENTER_VERTICAL
                    val chips = listOf(
                        Studio.featureChip(this@MainActivity, R.drawable.ic_k_cast, "Screen"),
                        Studio.featureChip(this@MainActivity, R.drawable.ic_k_pointer, "Control"),
                        Studio.featureChip(this@MainActivity, R.drawable.ic_k_send, "Files"),
                    )
                    chips.forEachIndexed { index, chip ->
                        addView(
                            chip,
                            LinearLayout.LayoutParams(
                                ViewGroup.LayoutParams.WRAP_CONTENT,
                                ViewGroup.LayoutParams.WRAP_CONTENT,
                            ).apply {
                                if (index < chips.lastIndex) {
                                    marginEnd = Studio.dp(this@MainActivity, 6)
                                }
                            },
                        )
                    }
                },
                Studio.wideParams(this@MainActivity, 8, 2),
            )
            addView(
                Studio.primaryButton(
                    this@MainActivity,
                    "Open host panel",
                    R.drawable.ic_k_arrow_right_to_line,
                ) { showHost() },
                Studio.wideParams(this@MainActivity, 6, 2),
            )
            visibility = View.GONE
        }
        content.addView(hostCard, Studio.wideParams(this@MainActivity, 0, 10))

        // Connect mode card.
        val connectCard = Studio.card(this@MainActivity).apply {
            addView(
                Studio.sectionHeader(
                    this@MainActivity,
                    "Connect to PC · Android → Windows",
                    R.drawable.ic_k_link,
                ),
            )
            addView(
                Studio.label(
                    this@MainActivity,
                    "Open the pairing window on the PC, then enter its Endpoint ID and 6-digit PIN, or scan its QR code.",
                    Studio.MUTE,
                    13f,
                ),
            )
            addView(
                Studio.monoLabel(this@MainActivity, "Host endpoint ID", Studio.MUTE, 11f).apply {
                    setPadding(0, Studio.dp(this@MainActivity, 12), 0, 0)
                },
            )
            homeHostId = Studio.styledInput(
                this@MainActivity,
                "Host Endpoint ID",
                InputType.TYPE_CLASS_TEXT,
                RustmoteBridge.pairedHostId(this@MainActivity),
                13f,
                iconRes = R.drawable.ic_k_link,
            )
            addView(homeHostId)
            addView(
                Studio.monoLabel(this@MainActivity, "Pairing PIN", Studio.MUTE, 11f).apply {
                    setPadding(0, Studio.dp(this@MainActivity, 8), 0, 0)
                },
            )
            homePin = Studio.styledInput(
                this@MainActivity,
                "6-digit PIN",
                InputType.TYPE_CLASS_NUMBER or InputType.TYPE_NUMBER_VARIATION_PASSWORD,
                "",
                16f,
                iconRes = R.drawable.ic_k_key,
            ).apply {
                typeface = Studio.mono(this@MainActivity, Studio.WEIGHT_SEMIBOLD)
                letterSpacing = 0.18f
                maxLines = 1
            }
            addView(homePin)
            addView(
                Studio.primaryButton(
                    this@MainActivity,
                    "Pair with PIN",
                    R.drawable.ic_k_key,
                ) { pairWithPin() },
                Studio.wideParams(this@MainActivity, 10, 2),
            )
            addView(
                Studio.secondaryButton(
                    this@MainActivity,
                    "Scan QR code",
                    R.drawable.ic_k_scan_qr,
                ) {
                    runCatching {
                        startActivityForResult(
                            Intent(this@MainActivity, QrScannerActivity::class.java),
                            REQUEST_SCAN_QR,
                        )
                    }.onFailure { toast("Camera scanner unavailable: ${it.message}") }
                },
                Studio.wideParams(this@MainActivity, 2, 2),
            )
            addView(
                Studio.secondaryButton(
                    this@MainActivity,
                    "Connect with this ID",
                    R.drawable.ic_k_plug,
                ) {
                    val id = homeHostId?.text?.toString()?.trim().orEmpty()
                    if (id.isEmpty()) {
                        toast("Enter or pair a host endpoint ID first")
                    } else {
                        showViewer(id)
                    }
                },
                Studio.wideParams(this@MainActivity, 2, 6),
            )

            // Pasted QR payload is an advanced path: collapsed by default so
            // the phone shows the common PIN / scanner actions first.
            val qrBox = LinearLayout(this@MainActivity).apply {
                orientation = LinearLayout.VERTICAL
                visibility = View.GONE
            }
            qrBox.addView(
                Studio.monoLabel(this@MainActivity, "Or paste QR payload", Studio.MUTE, 11f).apply {
                    setPadding(0, Studio.dp(this@MainActivity, 4), 0, 0)
                },
            )
            homeQr = Studio.styledInput(
                this@MainActivity,
                "QR pairing JSON (paste from PC)",
                InputType.TYPE_CLASS_TEXT,
                "",
                12f,
                multiLine = true,
                iconRes = R.drawable.ic_k_clipboard_paste,
            )
            qrBox.addView(homeQr)
            qrBox.addView(
                Studio.secondaryButton(
                    this@MainActivity,
                    "Pair with pasted QR",
                    R.drawable.ic_k_qr_code,
                ) { pairWithQrText(homeQr?.text?.toString().orEmpty()) },
                Studio.wideParams(this@MainActivity, 4, 2),
            )
            val qrToggle = Studio.secondaryButton(
                this@MainActivity,
                "Pair with pasted QR code",
                R.drawable.ic_k_clipboard_paste,
            ) {}
            Studio.applyIcons(
                this@MainActivity,
                qrToggle,
                R.drawable.ic_k_clipboard_paste,
                R.drawable.ic_k_chevron_down,
                Studio.INK,
            )
            qrToggle.setOnClickListener {
                val show = qrBox.visibility != View.VISIBLE
                qrBox.visibility = if (show) View.VISIBLE else View.GONE
                Studio.applyIcons(
                    this@MainActivity,
                    qrToggle,
                    R.drawable.ic_k_clipboard_paste,
                    if (show) R.drawable.ic_k_chevron_up else R.drawable.ic_k_chevron_down,
                    Studio.INK,
                )
                qrToggle.isSelected = show
                qrToggle.contentDescription =
                    "Pair with pasted QR code, ${if (show) "expanded" else "collapsed"}"
            }
            addView(qrToggle, Studio.wideParams(this@MainActivity, 2, 2))
            addView(qrBox, Studio.wideParams(this@MainActivity, 0, 2))
        }
        content.addView(connectCard, Studio.wideParams(this@MainActivity, 0, 10))

        // This-phone card: local endpoint and live pairing / session status.
        val hero = Studio.card(this@MainActivity).apply {
            addView(
                LinearLayout(this@MainActivity).apply {
                    orientation = LinearLayout.HORIZONTAL
                    gravity = android.view.Gravity.CENTER_VERTICAL
                    addView(
                        Studio.iconBadge(
                            this@MainActivity,
                            R.drawable.ic_k_smartphone,
                            Studio.COMMIT,
                            Studio.GOOD_SOFT,
                            36,
                        ),
                    )
                    val statusColumn = LinearLayout(this@MainActivity).apply {
                        orientation = LinearLayout.VERTICAL
                        addView(
                            Studio.monoLabel(
                                this@MainActivity,
                                "THIS PHONE",
                                Studio.MUTE,
                                10.5f,
                                bold = true,
                            ),
                        )
                        homeStatus = TextView(this@MainActivity).apply {
                            setTextColor(Studio.INK)
                            textSize = 12.5f
                            typeface = Studio.sans(this@MainActivity)
                            text = "Ready to pair over LAN or relay — no ADB, no root."
                        }
                        addView(homeStatus)
                    }
                    addView(
                        statusColumn,
                        LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f).apply {
                            marginStart = Studio.dp(this@MainActivity, 10)
                        },
                    )
                },
            )
            addView(
                LinearLayout(this@MainActivity).apply {
                    orientation = LinearLayout.HORIZONTAL
                    gravity = android.view.Gravity.CENTER_VERTICAL
                    addView(
                        Studio.monoLabel(this@MainActivity, "Device endpoint", Studio.MUTE, 11f)
                            .apply { setPadding(0, Studio.dp(this@MainActivity, 6), 0, 0) },
                        LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f),
                    )
                    addView(
                        Studio.iconButton(
                            this@MainActivity,
                            R.drawable.ic_k_copy,
                            "Copy device endpoint",
                        ) { copyEndpoint() },
                    )
                },
            )
            homeEndpoint = TextView(this@MainActivity).apply {
                setTextColor(Studio.INK)
                textSize = 12f
                typeface = Studio.mono(this@MainActivity)
                fontFeatureSettings = "tnum"
                setTextIsSelectable(true)
                setLineSpacing(2f, 1f)
            }
            addView(homeEndpoint)
        }
        content.addView(hero, Studio.wideParams(this@MainActivity, 0, 10))

        // Extended display card.
        val extendedCard = Studio.card(this@MainActivity).apply {
            addView(
                Studio.sectionHeader(
                    this@MainActivity,
                    "Extended display · Second screen",
                    R.drawable.ic_k_monitor_smartphone,
                ),
            )
            addView(
                Studio.label(
                    this@MainActivity,
                    "Turn this phone into a wireless second monitor for your PC.",
                    Studio.MUTE,
                    13f,
                ),
            )
            addView(
                Studio.secondaryButton(
                    this@MainActivity,
                    "Launch Extended Display",
                    R.drawable.ic_k_cast,
                ) {
                    val id = homeHostId?.text?.toString()?.trim().orEmpty()
                    if (id.isEmpty()) {
                        toast("Pair or enter the host Endpoint ID first")
                    } else {
                        val intent = Intent(this@MainActivity, ExtendedDisplayActivity::class.java)
                        intent.putExtra(ExtendedDisplayActivity.EXTRA_HOST_ENDPOINT_ID, id)
                        startActivity(intent)
                    }
                },
                Studio.wideParams(this@MainActivity, 10, 2),
            )
        }
        content.addView(extendedCard, Studio.wideParams(this@MainActivity, 0, 10))

        content.addView(
            Studio.navRow(
                this@MainActivity,
                R.drawable.ic_k_network,
                "Network & paired devices",
                "LAN, relay and access list",
            ) { ConnectionSettings(this).show() },
            Studio.wideParams(this@MainActivity, 0, 8),
        )

        content.addView(
            Studio.dangerButton(
                this@MainActivity,
                "Forget paired host on this phone",
                R.drawable.ic_k_close,
            ) {
                val id = homeHostId?.text?.toString()?.trim().orEmpty()
                Thread({
                    val revoked = id.isEmpty() || RustmoteBridge.revokePeer(id)
                    runOnUiThread {
                        if (revoked) {
                            RustmoteBridge.clearPairedHost(this@MainActivity)
                            homeHostId?.setText("")
                            updatePairedCard()
                            toast("Forgot paired host and revoked its access")
                        } else {
                            toast("Forget failed: ${RustmoteBridge.lastError}")
                        }
                    }
                }, "rustmote-forget").apply { isDaemon = true }.start()
            },
            Studio.wideParams(this@MainActivity, 4, 2),
        )

        hostModeButton.setOnClickListener { selectHomeMode(host = true) }
        connectModeButton.setOnClickListener { selectHomeMode(host = false) }
        homeHostModeButton = hostModeButton
        homeConnectModeButton = connectModeButton
        homeHostCard = hostCard
        homeConnectCard = connectCard
        selectHomeMode(host = false)

        return ScrollView(this).apply {
            setBackgroundColor(Studio.STAGE)
            isFillViewport = true
            addView(content)
            Studio.applySystemBarPadding(this)
        }
    }

    private fun shortEndpoint(id: String): String =
        if (id.length <= 18) id else "${id.take(8)}…${id.takeLast(6)}"

    private fun selectHomeMode(host: Boolean) {
        homeHostMode = host
        homeHostCard?.visibility = if (host) View.VISIBLE else View.GONE
        homeConnectCard?.visibility = if (host) View.GONE else View.VISIBLE
        styleModeButton(homeHostModeButton, host, R.drawable.ic_k_smartphone)
        styleModeButton(homeConnectModeButton, !host, R.drawable.ic_k_monitor)
        updatePairedCard()
    }

    private fun styleModeButton(button: Button?, active: Boolean, iconRes: Int) {
        button ?: return
        Studio.styleToggleButton(this, button, iconRes, active)
    }

    private fun refreshHome() {
        homeEndpoint?.text = RustmoteBridge.endpointId()
        if (homeHostId != null && homeHostId?.text.isNullOrEmpty()) {
            homeHostId?.setText(RustmoteBridge.pairedHostId(this))
        }
        updatePairedCard()
    }

    private fun updatePairedCard() {
        val paired = RustmoteBridge.pairedHostId(this)
        val card = homePairedCard ?: return
        card.visibility = if (!homeHostMode && paired.isNotEmpty()) View.VISIBLE else View.GONE
        homePairedId?.text = shortEndpoint(paired)
        homePairedId?.contentDescription =
            if (paired.isEmpty()) null else "Paired PC endpoint $paired"
    }

    private fun haptic(view: View) {
        view.performHapticFeedback(HapticFeedbackConstants.KEYBOARD_TAP)
    }

    private fun copyEndpoint() {
        val value = RustmoteBridge.endpointId()
        if (value.isEmpty()) {
            toast("Endpoint not ready")
            return
        }
        if (Studio.copyText(this, "Rustmote endpoint", value)) {
            toast("Endpoint copied")
        } else {
            toast("Copy failed")
        }
    }

    private fun copyPairedEndpoint() {
        val value = RustmoteBridge.pairedHostId(this)
        if (value.isEmpty()) {
            toast("No paired PC yet")
            return
        }
        if (Studio.copyText(this, "Rustmote paired PC", value)) {
            toast("Paired PC endpoint copied")
        } else {
            toast("Copy failed")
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
                    updatePairedCard()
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
                RustmoteBridge.approvePairing(event.requestId, DEFAULT_PAIRED)
            }
            .setNegativeButton("Reject") { _, _ ->
                RustmoteBridge.approvePairing(event.requestId, 0)
            }
            .setCancelable(false)
            .show()
    }

    override fun onActivityResult(requestCode: Int, resultCode: Int, data: Intent?) {
        super.onActivityResult(requestCode, resultCode, data)
        if (requestCode == REQUEST_SEND_FILE && resultCode == RESULT_OK) {
            data?.data?.let(::sendPickedFile)
        }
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
        if (requestCode == AudioControls.REQUEST_MIC) {
            if (viewerShown) viewerScreen?.audioControls?.permissionResult()
            if (hostShown) hostScreen?.audioControls?.permissionResult()
        }
    }

    private fun toast(message: String) = Toast.makeText(this, message, Toast.LENGTH_SHORT).show()
}
