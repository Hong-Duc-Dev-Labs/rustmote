package dev.rustmote.bridge

data class PeerAccess(val endpoint: String, val bits: Int, val name: String) {
    companion object {
        // Screen group (0-3): what a remote peer may do with this device.
        const val VIEW = 0x01
        const val CONTROL = 0x02
        const val DISPLAY = 0x04
        const val CLIPBOARD = 0x08
        const val DEFAULT_PAIRED = VIEW or CONTROL or DISPLAY or CLIPBOARD

        // Session group (4-6): audio, files and unattended transfers.
        const val AUDIO = 0x10
        const val FILE_TRANSFER = 0x20
        const val UNATTENDED = 0x40

        /** Every grant the Android UI exposes; bits above 6 are rejected on decode. */
        const val PERMISSION_COUNT = 7
        const val ALL_PERMISSIONS_MASK = 0x7F

        /**
         * Endpoint IDs are ~40 characters; a dialog row has room for `head…tail`
         * only. Short IDs are returned untouched so nothing is hidden needlessly.
         */
        fun shortEndpoint(endpoint: String, head: Int = 8, tail: Int = 6): String {
            val trimmed = endpoint.trim()
            if (trimmed.length <= head + tail + 1) return trimmed
            return trimmed.take(head) + "\u2026" + trimmed.takeLast(tail)
        }

        fun grantedPermissions(bits: Int): Int = Integer.bitCount(bits and ALL_PERMISSIONS_MASK)

        /** "3 of 7 permissions" — the dialog/list summary line. */
        fun permissionSummary(bits: Int): String =
            "${grantedPermissions(bits)} of $PERMISSION_COUNT permissions"

        fun decode(rows: String): List<PeerAccess> = rows.lineSequence().mapNotNull { row ->
            val fields = row.split('\t', limit = 3)
            if (fields.size != 3 || fields[0].isBlank()) return@mapNotNull null
            val bits = fields[1].toIntOrNull()?.takeIf { it in 0..ALL_PERMISSIONS_MASK } ?: return@mapNotNull null
            PeerAccess(fields[0], bits, fields[2])
        }.toList()
    }

    fun withPermission(bit: Int, grant: Boolean): PeerAccess =
        copy(bits = if (grant) bits or bit else bits and bit.inv())
}
