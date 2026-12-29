package dev.rustmote.ui

import android.app.Activity
import android.app.AlertDialog
import android.content.res.ColorStateList
import android.text.InputType
import android.view.Gravity
import android.view.View
import android.view.ViewGroup
import android.widget.BaseAdapter
import android.widget.CheckBox
import android.widget.EditText
import android.widget.LinearLayout
import android.widget.ScrollView
import android.widget.TextView
import android.widget.Toast
import dev.rustmote.bridge.PeerAccess
import dev.rustmote.bridge.RustmoteBridge
import kotlin.concurrent.thread

/**
 * Network shutdown, binding and Keystore writes stay off the Activity thread.
 *
 * Every grant the bridge understands is exposed here, grouped by the surface it
 * opens: screen access (view/control/display/clipboard) and session privileges
 * (audio/files/unattended). A peer row always states both its endpoint
 * (`8…6`) and how many of the seven grants are on, so the list never hides the
 * per-peer exposure behind a bare name.
 */
class ConnectionSettings(private val activity: Activity) {
    private data class Grant(val title: String, val description: String, val bit: Int)

    private data class Row(val title: String, val detail: String)

    private val screenGrants = listOf(
        Grant("View", "See this device's screen", PeerAccess.VIEW),
        Grant("Control", "Move the mouse and type", PeerAccess.CONTROL),
        Grant("Display", "Use as an extra monitor", PeerAccess.DISPLAY),
        Grant("Clipboard", "Sync copied text both ways", PeerAccess.CLIPBOARD),
    )

    private val sessionGrants = listOf(
        Grant("Audio", "Hear sound and use the microphone", PeerAccess.AUDIO),
        Grant("Files", "Send files, receive with approval", PeerAccess.FILE_TRANSFER),
        Grant(
            "Auto-approve",
            "Skip the approval prompt on future connections; files arrive without asking",
            PeerAccess.UNATTENDED,
        ),
    )

    fun show() {
        val peers = RustmoteBridge.listPeers()
        val relay = RustmoteBridge.relaySetting()
        val current = when (relay) {
            "" -> "Default"
            "lan" -> "LAN only"
            else -> relay
        }
        val rows = listOf(Row("Relay · $current", "How this phone reaches the other device")) +
            peers.map {
                Row(
                    it.name,
                    "${PeerAccess.shortEndpoint(it.endpoint)} · ${PeerAccess.permissionSummary(it.bits)}",
                )
            }
        AlertDialog.Builder(activity)
            .setTitle("Network and paired devices")
            .setAdapter(PeerAdapter(rows)) { _, index ->
                if (index == 0) chooseRelay(relay) else permissions(peers[index - 1])
            }
            .setNegativeButton("Close", null)
            .show()
    }

    private fun permissions(peer: PeerAccess) {
        var updated = peer
        val content = LinearLayout(activity).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(dp(20), dp(4), dp(20), dp(4))
        }
        val summary = Studio.monoLabel(
            activity,
            "${PeerAccess.shortEndpoint(peer.endpoint)} · ${PeerAccess.permissionSummary(peer.bits)}",
            Studio.MUTE,
            12f,
        ).apply {
            setPadding(0, dp(4), 0, dp(6))
            setLineSpacing(dp(2).toFloat(), 1f)
        }
        content.addView(summary)
        val onToggle: (Grant, Boolean) -> Unit = { grant, enabled ->
            updated = updated.withPermission(grant.bit, enabled)
            summary.text =
                "${PeerAccess.shortEndpoint(peer.endpoint)} · ${PeerAccess.permissionSummary(updated.bits)}"
        }
        addGroup(content, "Screen · what this device shows", screenGrants, peer.bits, onToggle)
        addGroup(content, "Session · what this device shares", sessionGrants, peer.bits, onToggle)
        AlertDialog.Builder(activity)
            .setTitle("${peer.name} · Permissions")
            .setView(ScrollView(activity).apply { addView(content) })
            .setPositiveButton("Save") { _, _ ->
                save { RustmoteBridge.setPeerPermissions(peer.endpoint, updated.bits) }
            }
            .setNegativeButton("Cancel", null)
            .show()
    }

    /** One titled checkbox + a one-line explanation per grant. */
    private fun addGroup(
        parent: LinearLayout,
        title: String,
        group: List<Grant>,
        initialBits: Int,
        onToggle: (Grant, Boolean) -> Unit,
    ) {
        parent.addView(
            Studio.sectionHeader(activity, title).apply {
                setPadding(0, dp(12), 0, dp(2))
            },
        )
        group.forEach { grant ->
            val box = CheckBox(activity).apply {
                text = grant.title
                textSize = 14f
                isAllCaps = false
                setTextColor(Studio.INK)
                typeface = Studio.sans(activity, Studio.WEIGHT_MEDIUM)
                buttonTintList = ColorStateList.valueOf(Studio.COMMIT)
                setPadding(0, dp(2), 0, 0)
                minimumHeight = dp(48)
                // Seed the state before wiring the listener so opening the
                // dialog never counts as a grant change.
                isChecked = initialBits and grant.bit != 0
                setOnCheckedChangeListener { _, enabled -> onToggle(grant, enabled) }
            }
            val description = Studio.label(activity, grant.description, Studio.MUTE, 11.5f).apply {
                setPadding(dp(36), 0, 0, dp(4))
                // The checkbox already announces the merged title+description.
                importantForAccessibility = View.IMPORTANT_FOR_ACCESSIBILITY_NO
            }
            box.contentDescription = "${grant.title}. ${grant.description}"
            val row = LinearLayout(activity).apply {
                orientation = LinearLayout.VERTICAL
                // Tapping the description toggles the grant too: the row is one
                // target, and the checkbox stays the single source of state.
                isClickable = true
                setOnClickListener { box.toggle() }
                addView(box)
                addView(description)
            }
            parent.addView(
                row,
                LinearLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT),
            )
        }
    }

    /** Two-line peer row: name on top, `8…6 · 3 of 7 permissions` below. */
    private inner class PeerAdapter(private val rows: List<Row>) : BaseAdapter() {
        override fun getCount(): Int = rows.size

        override fun getItem(position: Int): Any = rows[position]

        override fun getItemId(position: Int): Long = position.toLong()

        override fun getView(position: Int, convertView: View?, parent: ViewGroup?): View {
            val row = rows[position]
            return LinearLayout(activity).apply {
                orientation = LinearLayout.VERTICAL
                gravity = Gravity.CENTER_VERTICAL
                setPadding(dp(20), dp(10), dp(20), dp(10))
                addView(
                    TextView(activity).apply {
                        text = row.title
                        textSize = 15f
                        setTextColor(Studio.INK)
                        typeface = Studio.sans(activity, Studio.WEIGHT_MEDIUM)
                    },
                )
                addView(
                    Studio.monoLabel(activity, row.detail, Studio.MUTE, 11f).apply {
                        setPadding(0, dp(3), 0, 0)
                    },
                )
            }
        }
    }

    private fun chooseRelay(current: String) {
        val url = EditText(activity).apply {
            inputType = InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_VARIATION_URI
            hint = "https://relay.example.org"
            setSingleLine()
            if (current != "lan") setText(current)
        }
        var mode = when (current) { "" -> 0; "lan" -> 1; else -> 2 }
        url.isEnabled = mode == 2
        AlertDialog.Builder(activity)
            .setTitle("Changing relay ends active sessions")
            .setSingleChoiceItems(arrayOf("Default", "LAN only", "Custom HTTPS"), mode) { _, index ->
                mode = index
                url.isEnabled = index == 2
            }
            .setView(url)
            .setPositiveButton("Apply") { _, _ ->
                val setting = when (mode) {
                    0 -> ""
                    1 -> "lan"
                    else -> url.text.toString().trim()
                }
                if (mode == 2 && !setting.startsWith("https://", ignoreCase = true)) {
                    message("Enter a custom HTTPS relay URL.")
                } else {
                    save { RustmoteBridge.rebindEndpoint(setting) }
                }
            }
            .setNegativeButton("Cancel", null)
            .show()
    }

    private fun save(block: () -> Boolean) {
        thread(name = "rustmote-settings") {
            val result = if (block()) "Settings saved" else RustmoteBridge.lastError
            activity.runOnUiThread {
                if (!activity.isDestroyed && !activity.isFinishing) message(result)
            }
        }
    }

    private fun message(text: String) = Toast.makeText(activity, text, Toast.LENGTH_LONG).show()

    private fun dp(value: Int): Int = Studio.dp(activity, value)
}
