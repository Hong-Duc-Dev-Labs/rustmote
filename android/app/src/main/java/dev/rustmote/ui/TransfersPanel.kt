package dev.rustmote.ui

import android.view.Gravity
import android.view.View
import android.view.ViewGroup.LayoutParams.WRAP_CONTENT as WRAP
import android.widget.LinearLayout
import android.widget.TextView
import dev.rustmote.bridge.RustmoteBridge
import dev.rustmote.bridge.TransferRow

/**
 * File-transfer strip shared by the Host and Viewer screens: a "Send file"
 * button plus one row per active/recent transfer with progress, Accept/Decline
 * for incoming files above the confirmation threshold, and Cancel.
 */
class TransfersPanel(private val activity: MainActivity) : LinearLayout(activity) {
    private val send = Studio.compactButton(activity, "Send file") { activity.pickFileForTransfer() }
    private val summary = TextView(activity).apply {
        setTextColor(Studio.MUTE)
        textSize = 10.5f
        typeface = Studio.mono(activity, Studio.WEIGHT_SEMIBOLD)
        fontFeatureSettings = "tnum"
        text = ""
    }
    private val rows = LinearLayout(activity).apply {
        orientation = VERTICAL
        visibility = View.GONE
    }
    private var shown: List<TransferRow> = emptyList()
    private val refresh = object : Runnable {
        override fun run() {
            refresh()
            postDelayed(this, 300L)
        }
    }

    init {
        orientation = VERTICAL
        background = Studio.rounded(activity, Studio.OVERLAY, 14f, Studio.EDGE, 1f)
        setPadding(
            Studio.dp(activity, 10), Studio.dp(activity, 6),
            Studio.dp(activity, 10), Studio.dp(activity, 6),
        )
        val header = LinearLayout(activity).apply {
            orientation = HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
        }
        header.addView(summary, LayoutParams(0, WRAP, 1f))
        header.addView(send)
        addView(header)
        addView(rows)
    }

    override fun onAttachedToWindow() {
        super.onAttachedToWindow()
        resume()
    }

    override fun onDetachedFromWindow() {
        pause()
        super.onDetachedFromWindow()
    }

    fun resume() {
        if (!isAttachedToWindow) return
        removeCallbacks(refresh)
        refresh.run()
    }

    fun pause() = removeCallbacks(refresh)

    private fun refresh() {
        val current = RustmoteBridge.transfers().filter { !it.finished || it.state == TransferRow.FAILED }
        summary.text = when {
            current.isEmpty() -> "Files · Downloads/Rustmote"
            else -> "Files · ${current.size} transfer(s)"
        }
        val active = current.filter { !it.finished }
        if (active.isEmpty()) {
            rows.visibility = View.GONE
            if (rows.childCount > 0) {
                rows.removeAllViews()
                shown = emptyList()
            }
            return
        }
        val signature = active.map { it.id to it.state }
        if (signature == shown.map { it.id to it.state } && rows.childCount == active.size) {
            active.forEachIndexed { index, transfer ->
                (rows.getChildAt(index) as? TransferRowView)?.bind(transfer)
            }
            return
        }
        rows.removeAllViews()
        active.forEach { transfer ->
            rows.addView(TransferRowView(activity, transfer))
        }
        shown = active
        rows.visibility = View.VISIBLE
    }

    /** One transfer line: name + state on top, progress and actions below. */
    private class TransferRowView(activity: MainActivity, var transfer: TransferRow) :
        LinearLayout(activity) {
        private val label = TextView(activity).apply {
            textSize = 11.5f
            setTextColor(Studio.INK)
            typeface = Studio.sans(activity, Studio.WEIGHT_SEMIBOLD)
        }
        private val detail = TextView(activity).apply {
            textSize = 10.5f
            setTextColor(Studio.MUTE)
            typeface = Studio.mono(activity, Studio.WEIGHT_SEMIBOLD)
            fontFeatureSettings = "tnum"
        }
        private val accept = Studio.compactButton(activity, "Accept") { decide(true) }
        private val decline = Studio.compactButton(activity, "Decline") { decide(false) }
        private val cancel = Studio.compactButton(activity, "Cancel") { cancel() }

        init {
            orientation = HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
            setPadding(0, Studio.dp(activity, 4), 0, 0)
            val text = LinearLayout(activity).apply {
                orientation = VERTICAL
                addView(label)
                addView(detail)
            }
            addView(text, LayoutParams(0, WRAP, 1f))
            addView(accept)
            addView(decline)
            addView(cancel)
            bind(transfer)
        }

        fun bind(next: TransferRow) {
            transfer = next
            val arrow = if (next.incoming) "↓" else "↑"
            label.text = "$arrow ${next.name}"
            detail.text = "${next.statusLabel()} · ${next.sizeLabel()}"
            val confirming = next.needsDecision
            accept.visibility = if (confirming) VISIBLE else GONE
            decline.visibility = if (confirming) VISIBLE else GONE
            cancel.visibility = if (confirming || next.finished) GONE else VISIBLE
        }

        private fun decide(grant: Boolean) {
            RustmoteBridge.decideTransfer(transfer.id, grant)
        }

        private fun cancel() {
            RustmoteBridge.cancelTransfer(transfer.id)
        }
    }
}
