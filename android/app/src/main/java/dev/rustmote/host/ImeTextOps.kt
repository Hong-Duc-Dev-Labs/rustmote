package dev.rustmote.host

/** Pure UTF-16/pixel-free helpers for `RustmoteImeService`. */
object ImeTextOps {
    /**
     * How many UTF-16 code units precede the cursor for the last [codePoints]
     * Unicode code points of [textBeforeCursor]. `deleteSurroundingText` counts
     * UTF-16 units, so astral characters count as two.
     */
    fun utf16UnitsToDelete(textBeforeCursor: String, codePoints: Int): Int {
        if (codePoints <= 0 || textBeforeCursor.isEmpty()) return 0
        var units = 0
        var remaining = codePoints
        var index = textBeforeCursor.length
        while (index > 0 && remaining > 0) {
            val cp = textBeforeCursor.codePointBefore(index)
            val chars = Character.charCount(cp)
            units += chars
            index -= chars
            remaining -= 1
        }
        return units
    }

    /**
     * Fallback unit count when the target app refuses `getTextBeforeCursor`:
     * BMP Vietnamese text is one UTF-16 unit per code point.
     */
    fun fallbackUnits(count: Int): Int = maxOf(0, count)
}
