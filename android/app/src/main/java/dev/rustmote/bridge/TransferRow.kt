package dev.rustmote.bridge

/**
 * One file transfer row from Rust (`Shared::transfers_snapshot`).
 * Wire: `id\tsession\tincoming\tstate\tbytes\ttotal\tname`.
 */
data class TransferRow(
    val id: Long,
    val incoming: Boolean,
    val state: Int,
    val bytes: Long,
    val total: Long,
    val name: String,
) {
    companion object {
        const val HASHING = 0
        const val CONFIRM = 1
        const val WAITING = 2
        const val TRANSFERRING = 3
        const val SAVING = 4
        const val COMPLETE = 5
        const val FAILED = 6
        const val CANCELLED = 7

        fun decode(rows: String): List<TransferRow> = rows.lineSequence().mapNotNull { row ->
            if (row.isBlank()) return@mapNotNull null
            val fields = row.split('\t', limit = 7)
            if (fields.size != 7) return@mapNotNull null
            val id = fields[0].toLongOrNull() ?: return@mapNotNull null
            val state = fields[2 + 1].toIntOrNull()?.takeIf { it in HASHING..CANCELLED }
                ?: return@mapNotNull null
            val bytes = fields[4].toLongOrNull() ?: 0L
            val total = fields[5].toLongOrNull() ?: 0L
            TransferRow(id, fields[2] == "1", state, bytes, total, fields[6])
        }.toList()

        fun humanBytes(value: Long): String {
            var scaled = value.toDouble()
            val units = arrayOf("B", "KB", "MB", "GB")
            var unit = 0
            while (scaled >= 1024.0 && unit + 1 < units.size) {
                scaled /= 1024.0
                unit += 1
            }
            return if (unit == 0) "$value B" else String.format("%.1f %s", scaled, units[unit])
        }
    }

    val needsDecision: Boolean get() = state == CONFIRM
    val finished: Boolean get() = state == COMPLETE || state == FAILED || state == CANCELLED

    val progress: Float
        get() = when {
            total <= 0L -> if (state == COMPLETE) 1f else 0f
            else -> (bytes.toDouble() / total.toDouble()).toFloat().coerceIn(0f, 1f)
        }

    fun statusLabel(): String = when (state) {
        HASHING -> "Hashing…"
        CONFIRM -> "Approve?"
        WAITING -> "Waiting for peer"
        TRANSFERRING -> "${(progress * 100).toInt()}%"
        SAVING -> "Saving…"
        COMPLETE -> "Complete"
        FAILED -> "Failed"
        else -> "Cancelled"
    }

    fun sizeLabel(): String = "${humanBytes(bytes)} / ${humanBytes(total)}"
}
