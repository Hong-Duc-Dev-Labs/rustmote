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
import dev.rustmote.android.R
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

    const val WEIGHT_REGULAR = 400
    const val WEIGHT_MEDIUM = 500
    const val WEIGHT_SEMIBOLD = 600
    const val WEIGHT_BOLD = 700

    private val typefaces = HashMap<Int, Typeface>()

    fun dp(context: Context, value: Int): Int =
        (value * context.resources.displayMetrics.density).roundToInt()

    private fun typeface(context: Context, resId: Int): Typeface =
        typefaces[resId] ?: context.resources.getFont(resId).also { typefaces[resId] = it }

    /** Vercel Geist Sans (OFL 1.1) in the nearest bundled weight. */
    fun sans(context: Context, weight: Int = WEIGHT_REGULAR): Typeface = when {
        weight >= WEIGHT_BOLD -> typeface(context, R.font.geist_sans_bold)
        weight >= WEIGHT_SEMIBOLD -> typeface(context, R.font.geist_sans_semibold)
        weight >= WEIGHT_MEDIUM -> typeface(context, R.font.geist_sans_medium)
        else -> typeface(context, R.font.geist_sans_regular)
    }

    /** Vercel Geist Mono (OFL 1.1) for telemetry, PIN, SAS, FPS, RTT and IDs. */
    fun mono(context: Context, weight: Int = WEIGHT_REGULAR): Typeface = when {
        weight >= WEIGHT_SEMIBOLD -> typeface(context, R.font.geist_mono_semibold)
        else -> typeface(context, R.font.geist_mono_regular)
    }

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
        val decor = window.decorView
        window.statusBarColor = BG
        window.navigationBarColor = BG
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
            window.isStatusBarContrastEnforced = false
            window.isNavigationBarContrastEnforced = false
        }
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            val flags = WindowInsetsController.APPEARANCE_LIGHT_STATUS_BARS or
                WindowInsetsController.APPEARANCE_LIGHT_NAVIGATION_BARS
            val controller = window.insetsController
            if (controller != null) {
                controller.setSystemBarsAppearance(0, flags)
            } else {
                // In onCreate the decor is not attached yet, so the window
                // controller may not exist until the first traversal.
                decor.post { window.insetsController?.setSystemBarsAppearance(0, flags) }
            }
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

    /**
     * Pad a root view on top of its initial padding so content clears the
     * status/navigation bars, display cutout and IME on all four edges.
     */
    fun applySystemBarPadding(root: View) {
        val baseLeft = root.paddingLeft
        val baseTop = root.paddingTop
        val baseRight = root.paddingRight
        val baseBottom = root.paddingBottom
        root.setOnApplyWindowInsetsListener { view, insets ->
            var left: Int
            var top: Int
            var right: Int
            var bottom: Int
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
                val bars = insets.getInsets(
                    WindowInsets.Type.systemBars() or
                        WindowInsets.Type.displayCutout() or
                        WindowInsets.Type.ime(),
                )
                left = bars.left
                top = bars.top
                right = bars.right
                bottom = bars.bottom
            } else {
                @Suppress("DEPRECATION")
                left = insets.systemWindowInsetLeft
                @Suppress("DEPRECATION")
                top = insets.systemWindowInsetTop
                @Suppress("DEPRECATION")
                right = insets.systemWindowInsetRight
                @Suppress("DEPRECATION")
                bottom = insets.systemWindowInsetBottom
                if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.P) {
                    insets.displayCutout?.let { cutout ->
                        left = maxOf(left, cutout.safeInsetLeft)
                        top = maxOf(top, cutout.safeInsetTop)
                        right = maxOf(right, cutout.safeInsetRight)
                        bottom = maxOf(bottom, cutout.safeInsetBottom)
                    }
                }
            }
            view.setPadding(
                baseLeft + left,
                baseTop + top,
                baseRight + right,
                baseBottom + bottom,
            )
            insets
        }
        root.requestApplyInsets()
    }

    fun card(context: Context): LinearLayout = LinearLayout(context).apply {
        orientation = LinearLayout.VERTICAL
        setPadding(dp(context, 16), dp(context, 16), dp(context, 16), dp(context, 16))
        background = rounded(context, CARD, 16f, BORDER, 1f)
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
                    typeface = sans(context, WEIGHT_SEMIBOLD)
                },
            )
        }

    fun label(context: Context, text: String, color: Int = TEXT_DIM, size: Float = 12f): TextView =
        TextView(context).apply {
            this.text = text
            textSize = size
            setTextColor(color)
            typeface = sans(context)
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
        typeface = mono(context, if (bold) WEIGHT_SEMIBOLD else WEIGHT_REGULAR)
    }

    fun title(context: Context, text: String, size: Float = 24f): TextView =
        TextView(context).apply {
            this.text = text
            textSize = size
            setTextColor(TEXT)
            typeface = sans(context, WEIGHT_SEMIBOLD)
            letterSpacing = 0.02f
        }

    fun pill(context: Context, text: CharSequence, fg: Int, softBg: Int, border: Int = fg): TextView =
        TextView(context).apply {
            this.text = text
            textSize = 11f
            setTextColor(fg)
            typeface = mono(context, WEIGHT_SEMIBOLD)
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
            typeface = sans(context, WEIGHT_SEMIBOLD)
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
        typeface = sans(context, WEIGHT_SEMIBOLD)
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
        typeface = sans(context)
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
