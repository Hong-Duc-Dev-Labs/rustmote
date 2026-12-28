package dev.rustmote.bridge

/** USB HID page-0x07 keyboard usage codes used by the `RawKey` wire event. */
object HidUsage {
    const val A = 0x04
    const val H = 0x0B
    const val N = 0x11
    const val Q = 0x14
    const val R = 0x15
    const val ENTER = 0x28
    const val ESCAPE = 0x29
    const val BACKSPACE = 0x2A
    const val TAB = 0x2B
    const val SPACE = 0x2C
    const val RIGHT = 0x4F
    const val LEFT = 0x50
    const val DOWN = 0x51
    const val UP = 0x52

    /** HID usage for an ASCII letter, digit or space (used by soft-keyboard shortcuts). */
    fun forChar(c: Char): Int? {
        val upper = c.uppercaseChar()
        return when (upper) {
            in 'A'..'Z' -> A + (upper - 'A')
            in '1'..'9' -> 0x1E + (upper - '1')
            '0' -> 0x27
            ' ' -> SPACE
            else -> null
        }
    }
}
