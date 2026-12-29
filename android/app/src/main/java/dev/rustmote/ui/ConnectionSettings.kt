package dev.rustmote.ui

import android.app.Activity
import android.app.AlertDialog
import android.text.InputType
import android.widget.EditText
import android.widget.Toast
import dev.rustmote.bridge.PeerAccess
import dev.rustmote.bridge.RustmoteBridge
import kotlin.concurrent.thread

/** Network shutdown, binding and Keystore writes stay off the Activity thread. */
class ConnectionSettings(private val activity: Activity) {
    private val grants = listOf(
        "Audio and voice" to PeerAccess.AUDIO,
        "Send and receive files" to PeerAccess.FILE_TRANSFER,
        "Unattended files (screen still requires approval)" to PeerAccess.UNATTENDED,
    )

    fun show() {
        val peers = RustmoteBridge.listPeers()
        val relay = RustmoteBridge.relaySetting()
        val current = when (relay) {
            "" -> "Default"
            "lan" -> "LAN only"
            else -> relay
        }
        val labels = listOf("Relay · $current") + peers.map { "${it.name} · ${it.endpoint.take(12)}" }
        AlertDialog.Builder(activity)
            .setTitle("Network and paired devices")
            .setItems(labels.toTypedArray()) { _, index ->
                if (index == 0) chooseRelay(relay) else permissions(peers[index - 1])
            }
            .setNegativeButton("Close", null)
            .show()
    }

    private fun permissions(peer: PeerAccess) {
        var updated = peer
        AlertDialog.Builder(activity)
            .setTitle("${peer.name} · ${peer.endpoint.take(12)}")
            .setMultiChoiceItems(
                grants.map { it.first }.toTypedArray(),
                BooleanArray(grants.size) { peer.bits and grants[it].second != 0 },
            ) { _, index, enabled ->
                updated = updated.withPermission(grants[index].second, enabled)
            }
            .setPositiveButton("Save") { _, _ ->
                save { RustmoteBridge.setPeerPermissions(peer.endpoint, updated.bits) }
            }
            .setNegativeButton("Cancel", null)
            .show()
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
}
