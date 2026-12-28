package dev.rustmote.ui

import android.content.Context
import android.graphics.Canvas
import android.graphics.Color
import android.graphics.Paint
import android.graphics.Path
import android.util.AttributeSet
import android.view.View

/** Transparent overlay drawing the remote hardware cursor at normalized (u, v). */
class CursorOverlayView @JvmOverloads constructor(
    context: Context,
    attrs: AttributeSet? = null,
) : View(context, attrs) {
    private var u = 0.5f
    private var v = 0.5f
    private var visibleCursor = false

    private val fill = Paint(Paint.ANTI_ALIAS_FLAG).apply {
        color = Color.WHITE
        style = Paint.Style.FILL
    }
    private val outline = Paint(Paint.ANTI_ALIAS_FLAG).apply {
        color = Color.BLACK
        style = Paint.Style.STROKE
        strokeWidth = 3f
        strokeJoin = Paint.Join.ROUND
    }
    private val arrow = Path().apply {
        moveTo(0f, 0f)
        lineTo(0f, 24f)
        lineTo(6.5f, 18.5f)
        lineTo(11f, 27f)
        lineTo(15f, 25f)
        lineTo(10.5f, 16.5f)
        lineTo(18f, 16.5f)
        close()
    }

    init {
        isClickable = false
        isFocusable = false
        setWillNotDraw(false)
    }

    fun update(xNorm: Float, yNorm: Float) {
        u = if (xNorm.isFinite()) xNorm.coerceIn(0f, 1f) else 0f
        v = if (yNorm.isFinite()) yNorm.coerceIn(0f, 1f) else 0f
        visibleCursor = true
        invalidate()
    }

    fun hideCursor() {
        visibleCursor = false
        invalidate()
    }

    override fun onDraw(canvas: Canvas) {
        super.onDraw(canvas)
        if (!visibleCursor || width == 0 || height == 0) return
        canvas.save()
        canvas.translate(u * (width - 1), v * (height - 1))
        val scale = (resources.displayMetrics.density * 0.75f).coerceAtLeast(0.75f)
        canvas.scale(scale, scale)
        canvas.drawPath(arrow, fill)
        canvas.drawPath(arrow, outline)
        canvas.restore()
    }
}
