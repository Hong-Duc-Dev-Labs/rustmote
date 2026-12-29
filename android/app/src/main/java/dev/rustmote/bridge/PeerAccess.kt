package dev.rustmote.bridge

data class PeerAccess(val endpoint: String, val bits: Int, val name: String) {
    companion object {
        const val DEFAULT_PAIRED = 0x0F
        const val AUDIO = 0x10
        const val FILE_TRANSFER = 0x20
        const val UNATTENDED = 0x40

        fun decode(rows: String): List<PeerAccess> = rows.lineSequence().mapNotNull { row ->
            val fields = row.split('\t', limit = 3)
            if (fields.size != 3 || fields[0].isBlank()) return@mapNotNull null
            val bits = fields[1].toIntOrNull()?.takeIf { it in 0..127 } ?: return@mapNotNull null
            PeerAccess(fields[0], bits, fields[2])
        }.toList()
    }

    fun withPermission(bit: Int, grant: Boolean): PeerAccess =
        copy(bits = if (grant) bits or bit else bits and bit.inv())
}
