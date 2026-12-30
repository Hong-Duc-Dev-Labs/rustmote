package dev.rustmote.ui

import android.view.Gravity
import android.view.View
import android.view.ViewGroup.LayoutParams.WRAP_CONTENT as WRAP
import android.widget.ImageButton
import android.widget.ImageView
import android.widget.LinearLayout
import android.widget.TextView
import dev.rustmote.android.R
import dev.rustmote.bridge.RustmoteBridge
import dev.rustmote.bridge.TransferRow

/**
 * File-transfer strip shared by the Host and Viewer screens: a "Send file"
 * button plus one row per active/recent transfer with progress, Accept/Decline
 * for incoming files above the confirmation threshold, and Cancel.
 *
 * [overlay] keeps the translucent floating look used on top of the remote
 * viewport; the Host screen passes `false` so the strip sits inside a TILE card
 * instead of nesting a second OVERLAY surface in it.
 */
class TransfersPanel(
    private val activity: MainActivity,
    overlay: Boolean = true,
    private val showHeader: Boolean = true,
    private val hideWhenEmpty: Boolean = false,
) : LinearLayout(activity) {
    /** Called when rows appear or disappear so the host window can re-fit the video. */
    var onContentChanged: (() -> Unit)? = null

    private val send = Studio.compactButton(
        activity,
        "Send file",
        iconRes = R.drawable.ic_k_send,
    ) { activity.pickFileForTransfer() }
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
        if (overlay) {
            background = Studio.rounded(activity, Studio.OVERLAY, 14f, Studio.EDGE, 1f)
            setPadding(
                Studio.dp(activity, 10), Studio.dp(activity, 6),
                Studio.dp(activity, 10), Studio.dp(activity, 6),
            )
        }
        // In the viewer this panel floats over the remote viewport: consume
        // taps so touching its labels/padding can never become a remote mouse
        // click. Inside the host card the same behaviour is harmless.
        isClickable = true
        if (showHeader) {
            val header = LinearLayout(activity).apply {
                orientation = HORIZONTAL
                gravity = Gravity.CENTER_VERTICAL
            }
            header.addView(summary, LayoutParams(0, WRAP, 1f))
            header.addView(send)
            addView(header)
        }
        addView(rows)
        if (hideWhenEmpty) visibility = View.GONE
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
        // Failed transfers stay visible: they are the only trace that a file did
        // not arrive, and the summary must count what the list actually shows.
        val visible = RustmoteBridge.transfers().filter { !it.finished || it.state == TransferRow.FAILED }
        summary.text = when {
            visible.isEmpty() -> "Files · saved to app storage"
            else -> "Files · ${visible.size} transfer(s)"
        }
        summary.contentDescription = summary.text
        if (visible.isEmpty()) {
            rows.visibility = View.GONE
            if (rows.childCount > 0) {
                rows.removeAllViews()
                shown = emptyList()
            }
            if (hideWhenEmpty && visibility != View.GONE) {
                visibility = View.GONE
                onContentChanged?.invoke()
            }
            return
        }
        val signature = visible.map { it.id to it.state }
        if (signature == shown.map { it.id to it.state } && rows.childCount == visible.size) {
            visible.forEachIndexed { index, transfer ->
                (rows.getChildAt(index) as? TransferRowView)?.bind(transfer)
            }
            return
        }
        rows.removeAllViews()
        visible.forEach { transfer ->
            rows.addView(TransferRowView(activity, transfer))
        }
        shown = visible
        rows.visibility = View.VISIBLE
        visibility = View.VISIBLE
        // Row height changes with the state (a confirmation grows actions),
        // so tell the host window to re-fit the video around the panel.
        onContentChanged?.invoke()
    }

    /** One transfer line: name + state on top, progress and actions below. */
    private class TransferRowView(private val activity: MainActivity, var transfer: TransferRow) :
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
        private val accept = actionIcon(R.drawable.ic_k_check, Studio.GOOD) { decide(true) }
        private val decline = actionIcon(R.drawable.ic_k_close, Studio.MUTE) { decide(false) }
        private val cancel = actionIcon(R.drawable.ic_k_close, Studio.BAD) { cancel() }

        private fun dp(value: Int): Int =
            (value * activity.resources.displayMetrics.density).toInt()

        private fun actionIcon(icon: Int, tint: Int, onClick: () -> Unit): ImageButton =
            ImageButton(activity).apply {
                setImageResource(icon)
                setColorFilter(tint)
                scaleType = ImageView.ScaleType.FIT_CENTER
                setPadding(dp(12), dp(12), dp(12), dp(12))
                minimumWidth = 0
                minimumHeight = 0
                background = Studio.rippled(activity, Studio.CTL, 999f)
                layoutParams = LayoutParams(dp(48), dp(48)).apply {
                    marginStart = dp(2)
                }
                setOnClickListener { onClick() }
            }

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
            val direction = if (next.incoming) "Incoming" else "Outgoing"
            label.text = "$direction · ${next.name}"
            label.contentDescription = "$direction file ${next.name}"
            detail.text = "${next.statusLabel()} · ${next.sizeLabel()}"
            // A decision pending shows only Accept/Decline; Cancel belongs to a
            // running transfer, so the two actions are never confused.
            val confirming = next.needsDecision
            accept.contentDescription = "Accept file ${next.name}"
            decline.contentDescription = "Decline file ${next.name}"
            cancel.contentDescription = "Cancel transfer of ${next.name}"
            accept.visibility = if (confirming) VISIBLE else GONE
            decline.visibility = if (confirming) VISIBLE else GONE
            cancel.visibility = if (confirming || next.finished) GONE else VISIBLE
            if (next.state == TransferRow.FAILED) {
                detail.setTextColor(Studio.BAD)
            } else {
                detail.setTextColor(Studio.MUTE)
            }
        }

        private fun decide(grant: Boolean) {
            RustmoteBridge.decideTransfer(transfer.id, grant)
        }

        private fun cancel() {
            RustmoteBridge.cancelTransfer(transfer.id)
        }
    }
}
