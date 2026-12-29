package dev.rustmote.ui

import android.app.Activity
import android.content.Context
import android.graphics.Color
import android.graphics.Typeface
import android.graphics.drawable.GradientDrawable
import android.os.Build
import android.view.Gravity
import android.view.View
import android.view.ViewGroup
import android.view.WindowInsets
import android.view.WindowInsetsController
import android.widget.Button
import android.widget.EditText
import android.widget.LinearLayout
import android.widget.TextView
import kotlin.math.roundToInt

/**
 * Cyber / Pro Gaming design system shared by every Rustmote Android screen:
 * obsidian canvas, slate-carbon cards with neon-tinted hairlines, electric
 * cyan primary accent, cyber violet secondary and live emerald status.
 */
object Cyber {
    const val BG = 0xFF090B10.toInt()
    const val PANEL = 0xFF0D111A.toInt()
    const val CARD = 0xFF131926.toInt()
    const val CARD_HI = 0xFF1A2233.toInt()
    const val FIELD = 0xFF0B1019.toInt()
    const val BORDER = 0xFF1F2A40.toInt()
    const val ACCENT = 0xFF00E5FF.toInt()
    const val ACCENT_SOFT = 0xFF0C2E38.toInt()
    const val VIOLET = 0xFF8B5CF6.toInt()
    const val VIOLET_SOFT = 0xFF241A3D.toInt()
    const val EMERALD = 0xFF10B981.toInt()
    const val EMERALD_SOFT = 0xFF0C2E27.toInt()
    const val AMBER = 0xFFF59E0B.toInt()
    const val AMBER_SOFT = 0xFF3A2A0C.toInt()
    const val CORAL = 0xFFFB7185.toInt()
    const val CORAL_SOFT = 0xFF3A1A22.toInt()
    const val TEXT = 0xFFE6EDF7.toInt()
    const val TEXT_DIM = 0xFF9FB0CC.toInt()
    const val MUTED = 0xFF6B7C99.toInt()

    fun dp(context: Context, value: Int): Int =
        (value * context.resources.displayMetrics.density).roundToInt()

    fun mono(style: Int = Typeface.NORMAL): Typeface = Typeface.create(Typeface.MONOSPACE, style)

    fun sansMedium(): Typeface = Typeface.create("sans-serif-medium", Typeface.NORMAL)

    fun rounded(
        context: Context,
        fill: Int,
        radiusDp: Float,
        strokeColor: Int = Color.TRANSPARENT,
        strokeDp: Float = 0f,
    ): GradientDrawable = GradientDrawable().apply {
        shape = GradientDrawable.RECTANGLE
        cornerRadius = dp(context, radiusDp.roundToInt()).toFloat()
        setColor(fill)
        if (strokeDp > 0f) {
            setStroke(dp(context, strokeDp.roundToInt()).coerceAtLeast(1), strokeColor)
        }
    }

    /** Edge-to-edge obsidian system bars matching the app canvas. */
    fun applyWindow(activity: Activity) {
        val window = activity.window
        // Touching decorView installs it; insetsController is null before that
        // and would throw when called early in Activity.onCreate.
        val decor = window.decorView
        window.statusBarColor = BG
        window.navigationBarColor = BG
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
            window.isStatusBarContrastEnforced = false
            window.isNavigationBarContrastEnforced = false
        }
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            decor.windowInsetsController?.setSystemBarsAppearance(
                0,
                WindowInsetsController.APPEARANCE_LIGHT_STATUS_BARS or
                    WindowInsetsController.APPEARANCE_LIGHT_NAVIGATION_BARS,
            )
        } else {
            @Suppress("DEPRECATION")
            decor.systemUiVisibility = decor.systemUiVisibility and
                View.SYSTEM_UI_FLAG_LIGHT_STATUS_BAR.inv() and
                (if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
                    View.SYSTEM_UI_FLAG_LIGHT_NAVIGATION_BAR.inv()
                } else {
                    0.inv()
                })
        }
    }

    /** Pad a root view so content clears the status/navigation bars and IME. */
    fun applySystemBarPadding(root: View) {
        root.setOnApplyWindowInsetsListener { view, insets ->
            val top: Int
            val bottom: Int
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
                val bars = insets.getInsets(
                    WindowInsets.Type.systemBars() or WindowInsets.Type.ime(),
                )
                top = bars.top
                bottom = bars.bottom
            } else {
                @Suppress("DEPRECATION")
                top = insets.systemWindowInsetTop
                @Suppress("DEPRECATION")
                bottom = insets.systemWindowInsetBottom
            }
            view.setPadding(0, top, 0, bottom)
            insets
        }
        root.requestApplyInsets()
    }

    fun card(context: Context): LinearLayout = LinearLayout(context).apply {
        orientation = LinearLayout.VERTICAL
        setPadding(dp(context, 16), dp(context, 16), dp(context, 16), dp(context, 16))
        background = rounded(context, CARD, 16f, BORDER, 1f)
    }

    fun panel(context: Context): LinearLayout = LinearLayout(context).apply {
        orientation = LinearLayout.VERTICAL
        setPadding(dp(context, 12), dp(context, 12), dp(context, 12), dp(context, 12))
        background = rounded(context, FIELD, 12f, BORDER, 1f)
    }

    fun sectionHeader(context: Context, label: String, accent: Int = ACCENT): LinearLayout =
        LinearLayout(context).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
            setPadding(0, dp(context, 6), 0, dp(context, 8))
            addView(
                View(context).apply {
                    layoutParams = LinearLayout.LayoutParams(dp(context, 3), dp(context, 14)).apply {
                        marginEnd = dp(context, 8)
                    }
                    background = rounded(context, accent, 2f)
                },
            )
            addView(
                TextView(context).apply {
                    text = label.uppercase()
                    textSize = 12f
                    letterSpacing = 0.08f
                    setTextColor(TEXT)
                    typeface = mono(Typeface.BOLD)
                },
            )
        }

    fun label(context: Context, text: String, color: Int = TEXT_DIM, size: Float = 12f): TextView =
        TextView(context).apply {
            this.text = text
            textSize = size
            setTextColor(color)
        }

    fun monoLabel(
        context: Context,
        text: CharSequence,
        color: Int = TEXT,
        size: Float = 12f,
        bold: Boolean = false,
    ): TextView = TextView(context).apply {
        this.text = text
        textSize = size
        setTextColor(color)
        typeface = mono(if (bold) Typeface.BOLD else Typeface.NORMAL)
    }

    fun title(context: Context, text: String, size: Float = 24f): TextView =
        TextView(context).apply {
            this.text = text
            textSize = size
            setTextColor(TEXT)
            typeface = sansMedium()
            letterSpacing = 0.02f
        }

    fun pill(context: Context, text: CharSequence, fg: Int, softBg: Int, border: Int = fg): TextView =
        TextView(context).apply {
            this.text = text
            textSize = 11f
            setTextColor(fg)
            typeface = mono(Typeface.BOLD)
            letterSpacing = 0.04f
            gravity = Gravity.CENTER
            setPadding(dp(context, 10), dp(context, 4), dp(context, 10), dp(context, 4))
            background = rounded(context, softBg, 999f, border, 1f)
        }

    fun statusDot(context: Context, color: Int, sizeDp: Int = 8): View =
        View(context).apply {
            background = rounded(context, color, (sizeDp / 2f))
            layoutParams = LinearLayout.LayoutParams(dp(context, sizeDp), dp(context, sizeDp))
        }

    fun primaryButton(context: Context, label: String, onClick: () -> Unit): Button =
        button(context, label, ACCENT, BG, ACCENT, onClick)

    fun secondaryButton(context: Context, label: String, onClick: () -> Unit): Button =
        button(context, label, CARD_HI, TEXT, BORDER, onClick)

    fun violetButton(context: Context, label: String, onClick: () -> Unit): Button =
        button(context, label, VIOLET_SOFT, VIOLET, VIOLET, onClick)

    fun dangerButton(context: Context, label: String, onClick: () -> Unit): Button =
        button(context, label, FIELD, CORAL, BORDER, onClick)

    fun compactButton(context: Context, label: CharSequence, active: Boolean = false, onClick: () -> Unit): Button =
        Button(context).apply {
            text = label
            textSize = 12f
            isAllCaps = false
            minWidth = 0
            minimumWidth = 0
            minimumHeight = dp(context, 36)
            stateListAnimator = null
            setPadding(dp(context, 12), dp(context, 4), dp(context, 12), dp(context, 4))
            setTextColor(if (active) ACCENT else TEXT)
            background = rounded(
                context,
                if (active) ACCENT_SOFT else CARD_HI,
                10f,
                if (active) ACCENT else BORDER,
                1f,
            )
            setOnClickListener { onClick() }
        }

    private fun button(
        context: Context,
        label: String,
        fill: Int,
        fg: Int,
        stroke: Int,
        onClick: () -> Unit,
    ): Button = Button(context).apply {
        text = label
        textSize = 14f
        isAllCaps = false
        stateListAnimator = null
        gravity = Gravity.CENTER
        minimumHeight = dp(context, 46)
        setPadding(dp(context, 16), dp(context, 10), dp(context, 16), dp(context, 10))
        setTextColor(fg)
        typeface = sansMedium()
        background = rounded(context, fill, 12f, stroke, 1f)
        layoutParams = LinearLayout.LayoutParams(
            ViewGroup.LayoutParams.MATCH_PARENT,
            ViewGroup.LayoutParams.WRAP_CONTENT,
        ).apply {
            topMargin = dp(context, 5)
            bottomMargin = dp(context, 5)
        }
        setOnClickListener { onClick() }
    }

    fun styledInput(
        context: Context,
        hintText: String,
        inputType: Int = android.text.InputType.TYPE_CLASS_TEXT,
        text: String = "",
        textSize: Float = 14f,
        multiLine: Boolean = false,
    ): EditText = EditText(context).apply {
        hint = hintText
        this.inputType = if (multiLine) {
            inputType or android.text.InputType.TYPE_TEXT_FLAG_MULTI_LINE
        } else {
            inputType
        }
        setTextColor(TEXT)
        setHintTextColor(MUTED)
        this.textSize = textSize
        setText(text)
        if (multiLine) minLines = 2
        setPadding(dp(context, 14), dp(context, 12), dp(context, 14), dp(context, 12))
        background = rounded(context, FIELD, 12f, BORDER, 1f)
        layoutParams = LinearLayout.LayoutParams(
            ViewGroup.LayoutParams.MATCH_PARENT,
            ViewGroup.LayoutParams.WRAP_CONTENT,
        ).apply {
            topMargin = dp(context, 5)
            bottomMargin = dp(context, 5)
        }
    }

    fun wideParams(context: Context, topDp: Int = 5, bottomDp: Int = 5): LinearLayout.LayoutParams =
        LinearLayout.LayoutParams(
            ViewGroup.LayoutParams.MATCH_PARENT,
            ViewGroup.LayoutParams.WRAP_CONTENT,
        ).apply {
            topMargin = dp(context, topDp)
            bottomMargin = dp(context, bottomDp)
        }
}
