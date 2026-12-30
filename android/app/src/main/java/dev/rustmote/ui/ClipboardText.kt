package dev.rustmote.ui

import android.content.ClipData
import android.content.ClipboardManager
import android.content.Context

/** Safe text-only clipboard helpers shared by Viewer and Host screens. */
object ClipboardText {
    fun read(context: Context): String = runCatching {
        val manager = context.getSystemService(ClipboardManager::class.java) ?: return ""
        val clip = manager.primaryClip ?: return ""
        if (clip.itemCount == 0) return ""
        clip.getItemAt(0).coerceToText(context)?.toString().orEmpty()
    }.getOrDefault("")

    fun write(context: Context, text: String): Boolean = runCatching {
        val manager = context.getSystemService(ClipboardManager::class.java) ?: return false
        manager.setPrimaryClip(ClipData.newPlainText("Rustmote", text))
        true
    }.getOrDefault(false)
}
