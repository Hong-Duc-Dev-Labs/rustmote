package dev.rustmote.ui

import android.app.Activity
import android.content.ClipData
import android.content.ClipboardManager
import android.content.Context
import android.content.ContextWrapper
import android.content.res.ColorStateList
import android.graphics.Color
import android.graphics.Typeface
import android.graphics.drawable.GradientDrawable
import android.graphics.drawable.RippleDrawable
import android.os.Build
import android.view.Gravity
import android.view.View
import android.view.ViewGroup
import android.view.WindowInsets
import android.view.WindowInsetsController
import android.widget.Button
import android.widget.EditText
import android.widget.FrameLayout
import android.widget.ImageButton
import android.widget.ImageView
import android.widget.LinearLayout
import android.widget.TextView
import dev.rustmote.android.R
import kotlin.math.roundToInt

/**
 * Mạc Họa Kỳ Studio neutral design system shared by every Rustmote Android
 * screen: pure achromatic obsidian/graphite surface ladder, 1px translucent
 * white hairlines, one restrained commit green for live/primary states and
 * inverted warm-alabaster pills for active tabs and toggles.
 */
object Studio {
    // Surface ladder
    const val STAGE = 0xFF16171B.toInt()
    const val FRAME = 0xFF0D0D0E.toInt()
    const val TILE = 0xFF1C1C1E.toInt()
    const val CTL = 0xFF2B2B2E.toInt()

    // Hairlines & neutral washes
    const val EDGE = 0x14FFFFFF
    const val EDGE_HI = 0x24FFFFFF
    const val OVERLAY = 0xEB0D0D0E.toInt()

    // Typography ink
    const val INK = 0xFFF5F5F6.toInt()
    const val MUTE = 0xFF9B9BA1.toInt()

    // Accents
    const val COMMIT = 0xFF32C879.toInt()
    const val ON_COMMIT = 0xFF091A10.toInt()
    const val SEL = 0xFFF3F3EE.toInt()
    const val ON_SEL = 0xFF111111.toInt()

    // Semantic status
    const val GOOD = 0xFF3FBF73.toInt()
    const val GOOD_SOFT = 0xFF132A1E.toInt()
    const val WARN = 0xFFF0A52E.toInt()
    const val WARN_SOFT = 0xFF2E2412.toInt()
    const val BAD = 0xFFFF7378.toInt()
    const val BAD_SOFT = 0xFF32181B.toInt()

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

    /** Solid control with the MHK tactile ripple; no elevation or neon glow. */
    fun rippled(
        context: Context,
        fill: Int,
        radiusDp: Float,
        strokeColor: Int = Color.TRANSPARENT,
        strokeDp: Float = 0f,
    ): RippleDrawable {
        val base = rounded(context, fill, radiusDp, strokeColor, strokeDp)
        return RippleDrawable(ColorStateList.valueOf(0x24FFFFFF), base, null)
    }

    /** Edge-to-edge obsidian system bars matching the studio frame. */
    fun applyWindow(activity: Activity) {
        val window = activity.window
        val decor = window.decorView
        window.statusBarColor = FRAME
        window.navigationBarColor = FRAME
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
     *
     * From Android 11 the window must stop fitting system windows itself, or
     * the platform already insets the content for the IME and this listener
     * adds the same height again (the black gap under the soft keyboard).
     * This listener stays the single source of padding.
     */
    fun applySystemBarPadding(root: View) {
        val baseLeft = root.paddingLeft
        val baseTop = root.paddingTop
        val baseRight = root.paddingRight
        val baseBottom = root.paddingBottom
        // API 35+ enforces edge-to-edge and ignores this flag; limiting the
        // call to 30..34 avoids the deprecation path without changing 35+.
        if (Build.VERSION.SDK_INT in Build.VERSION_CODES.R..Build.VERSION_CODES.UPSIDE_DOWN_CAKE) {
            @Suppress("DEPRECATION")
            hostingActivity(root.context)?.window?.setDecorFitsSystemWindows(false)
        }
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

    /** Unwraps a themed/wrapped View context to the hosting Activity, if any. */
    private fun hostingActivity(context: Context): Activity? {
        var current: Context? = context
        while (current is ContextWrapper) {
            if (current is Activity) return current
            current = current.baseContext
        }
        return null
    }

    fun card(context: Context): LinearLayout = LinearLayout(context).apply {
        orientation = LinearLayout.VERTICAL
        setPadding(dp(context, 14), dp(context, 14), dp(context, 14), dp(context, 14))
        background = rounded(context, TILE, 18f, EDGE, 1f)
    }

    fun icon(
        context: Context,
        iconRes: Int,
        sizeDp: Int = 20,
        tint: Int = INK,
    ): ImageView = ImageView(context).apply {
        setImageResource(iconRes)
        setColorFilter(tint)
        scaleType = ImageView.ScaleType.FIT_CENTER
        importantForAccessibility = View.IMPORTANT_FOR_ACCESSIBILITY_NO
        layoutParams = LinearLayout.LayoutParams(dp(context, sizeDp), dp(context, sizeDp))
    }

    /** Kubai line icon centered in a rounded tonal tile. */
    fun iconBadge(
        context: Context,
        iconRes: Int,
        tint: Int = INK,
        fill: Int = CTL,
        sizeDp: Int = 36,
    ): FrameLayout = FrameLayout(context).apply {
        background = rounded(context, fill, sizeDp * 0.32f)
        layoutParams = LinearLayout.LayoutParams(dp(context, sizeDp), dp(context, sizeDp))
        val iconDp = (sizeDp * 0.52f).roundToInt()
        addView(
            icon(context, iconRes, iconDp, tint),
            FrameLayout.LayoutParams(dp(context, iconDp), dp(context, iconDp), Gravity.CENTER),
        )
    }

    fun iconButton(
        context: Context,
        iconRes: Int,
        description: String,
        tint: Int = INK,
        fill: Int = CTL,
        sizeDp: Int = 48,
        onClick: () -> Unit,
    ): ImageButton = ImageButton(context).apply {
        setImageResource(iconRes)
        setColorFilter(tint)
        scaleType = ImageView.ScaleType.FIT_CENTER
        contentDescription = description
        setPadding(dp(context, 12), dp(context, 12), dp(context, 12), dp(context, 12))
        minimumWidth = 0
        minimumHeight = 0
        background = rippled(context, fill, 999f)
        layoutParams = LinearLayout.LayoutParams(dp(context, sizeDp), dp(context, sizeDp))
        setOnClickListener { onClick() }
    }

    /** Set start/end compound icons with one shared tint. `0` clears a slot. */
    fun applyIcons(
        context: Context,
        view: TextView,
        startRes: Int,
        endRes: Int = 0,
        tint: Int = INK,
    ) {
        if (startRes == 0 && endRes == 0) {
            view.setCompoundDrawablesRelativeWithIntrinsicBounds(0, 0, 0, 0)
            return
        }
        view.setCompoundDrawablesRelativeWithIntrinsicBounds(startRes, 0, endRes, 0)
        view.compoundDrawableTintList = ColorStateList.valueOf(tint)
        view.compoundDrawablePadding = dp(context, 8)
    }

    fun applyLeadingIcon(context: Context, view: TextView, iconRes: Int?, tint: Int) =
        applyIcons(context, view, iconRes ?: 0, 0, tint)

    /** Icon above the label: used by mode tabs and the viewer's icon dock. */
    fun applyTopIcon(context: Context, view: TextView, iconRes: Int?, tint: Int) {
        if (iconRes == null) {
            view.setCompoundDrawablesRelativeWithIntrinsicBounds(0, 0, 0, 0)
            return
        }
        view.setCompoundDrawablesRelativeWithIntrinsicBounds(0, iconRes, 0, 0)
        view.compoundDrawableTintList = ColorStateList.valueOf(tint)
        view.compoundDrawablePadding = dp(context, 3)
    }

    fun copyText(context: Context, label: String, value: String): Boolean {
        if (value.isEmpty()) return false
        return runCatching {
            context.getSystemService(ClipboardManager::class.java)
                ?.setPrimaryClip(ClipData.newPlainText(label, value))
        }.isSuccess
    }

    fun sectionHeader(context: Context, label: String, iconRes: Int? = null): LinearLayout =
        LinearLayout(context).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
            setPadding(0, dp(context, 6), 0, dp(context, 8))
            if (iconRes != null) {
                addView(
                    icon(context, iconRes, 16, MUTE),
                    LinearLayout.LayoutParams(dp(context, 16), dp(context, 16)).apply {
                        marginEnd = dp(context, 8)
                    },
                )
            }
            addView(
                TextView(context).apply {
                    text = label
                    textSize = 13f
                    setTextColor(INK)
                    typeface = sans(context, WEIGHT_SEMIBOLD)
                },
            )
        }

    fun label(context: Context, text: String, color: Int = MUTE, size: Float = 12f): TextView =
        TextView(context).apply {
            this.text = text
            textSize = size
            setTextColor(color)
            typeface = sans(context)
        }

    fun monoLabel(
        context: Context,
        text: CharSequence,
        color: Int = INK,
        size: Float = 12f,
        bold: Boolean = false,
    ): TextView = TextView(context).apply {
        this.text = text
        textSize = size
        setTextColor(color)
        typeface = mono(context, if (bold) WEIGHT_SEMIBOLD else WEIGHT_REGULAR)
        fontFeatureSettings = "tnum"
    }

    fun title(context: Context, text: String, size: Float = 22f): TextView =
        TextView(context).apply {
            this.text = text
            textSize = size
            setTextColor(INK)
            typeface = sans(context, WEIGHT_SEMIBOLD)
            letterSpacing = -0.02f
        }

    fun pill(
        context: Context,
        text: CharSequence,
        fg: Int,
        softBg: Int,
        border: Int = EDGE_HI,
    ): TextView = TextView(context).apply {
        this.text = text
        textSize = 11f
        setTextColor(fg)
        typeface = mono(context, WEIGHT_SEMIBOLD)
        letterSpacing = 0.04f
        fontFeatureSettings = "tnum"
        gravity = Gravity.CENTER
        setPadding(dp(context, 10), dp(context, 4), dp(context, 10), dp(context, 4))
        background = rounded(context, softBg, 999f, border, 1f)
    }

    fun statusDot(context: Context, color: Int, sizeDp: Int = 8): View =
        View(context).apply {
            background = rounded(context, color, (sizeDp / 2f))
            layoutParams = LinearLayout.LayoutParams(dp(context, sizeDp), dp(context, sizeDp))
        }

    fun primaryButton(
        context: Context,
        label: String,
        iconRes: Int? = null,
        onClick: () -> Unit,
    ): Button = button(context, label, iconRes, COMMIT, ON_COMMIT, 999f, onClick)

    fun secondaryButton(
        context: Context,
        label: String,
        iconRes: Int? = null,
        onClick: () -> Unit,
    ): Button = button(context, label, iconRes, CTL, INK, 999f, onClick)

    fun dangerButton(
        context: Context,
        label: String,
        iconRes: Int? = null,
        onClick: () -> Unit,
    ): Button = button(context, label, iconRes, CTL, BAD, 999f, onClick)

    fun compactButton(
        context: Context,
        label: CharSequence,
        active: Boolean = false,
        iconRes: Int? = null,
        onClick: () -> Unit,
    ): Button = Button(context).apply {
        text = label
        textSize = 12f
        isAllCaps = false
        minWidth = dp(context, 48)
        minimumWidth = dp(context, 48)
        // 48dp: the accessibility minimum for a one-handed tap while driving
        // a remote desktop; the visual pill still hugs its label.
        minimumHeight = dp(context, 48)
        stateListAnimator = null
        setPadding(dp(context, 14), dp(context, 8), dp(context, 14), dp(context, 8))
        applyLeadingIcon(context, this, iconRes, if (active) ON_SEL else INK)
        setTextColor(if (active) ON_SEL else INK)
        typeface = sans(context, WEIGHT_SEMIBOLD)
        background = rippled(
            context,
            if (active) SEL else CTL,
            999f,
        )
        setOnClickListener { onClick() }
    }

    /** Segmented mode tab: icon above a single-line label, 56dp tall. */
    fun toggleButton(
        context: Context,
        label: String,
        iconRes: Int,
        active: Boolean = false,
        activeFill: Int = SEL,
        onClick: () -> Unit,
    ): Button = Button(context).apply {
        text = label
        textSize = 12f
        isAllCaps = false
        maxLines = 1
        stateListAnimator = null
        gravity = Gravity.CENTER
        minWidth = 0
        minimumWidth = 0
        minimumHeight = dp(context, 56)
        setPadding(dp(context, 6), dp(context, 4), dp(context, 6), dp(context, 4))
        styleToggleButton(context, this, iconRes, active, activeFill)
        setOnClickListener { onClick() }
    }

    fun styleToggleButton(
        context: Context,
        button: Button,
        iconRes: Int,
        active: Boolean,
        activeFill: Int = SEL,
        inactiveTint: Int = MUTE,
    ) {
        applyTopIcon(context, button, iconRes, if (active) ON_SEL else inactiveTint)
        button.isSelected = active
        button.setTextColor(if (active) ON_SEL else inactiveTint)
        button.typeface = sans(context, if (active) WEIGHT_SEMIBOLD else WEIGHT_MEDIUM)
        button.background = rippled(context, if (active) activeFill else Color.TRANSPARENT, 999f)
    }

    /** Full-width secondary row with a tonal icon, title, optional subtitle and chevron. */
    fun navRow(
        context: Context,
        iconRes: Int,
        title: String,
        subtitle: String? = null,
        onClick: () -> Unit,
    ): LinearLayout = LinearLayout(context).apply {
        orientation = LinearLayout.HORIZONTAL
        gravity = Gravity.CENTER_VERTICAL
        minimumHeight = dp(context, 56)
        setPadding(dp(context, 12), dp(context, 8), dp(context, 10), dp(context, 8))
        isClickable = true
        isFocusable = true
        background = rippled(context, TILE, 16f, EDGE, 1f)
        addView(
            iconBadge(context, iconRes, INK, CTL, 34),
            LinearLayout.LayoutParams(dp(context, 34), dp(context, 34)).apply {
                marginEnd = dp(context, 12)
            },
        )
        val textColumn = LinearLayout(context).apply {
            orientation = LinearLayout.VERTICAL
            addView(
                TextView(context).apply {
                    text = title
                    textSize = 13.5f
                    setTextColor(INK)
                    typeface = sans(context, WEIGHT_SEMIBOLD)
                },
            )
            if (subtitle != null) {
                addView(
                    TextView(context).apply {
                        text = subtitle
                        textSize = 11.5f
                        setTextColor(MUTE)
                        typeface = sans(context)
                    },
                )
            }
        }
        addView(
            textColumn,
            LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f),
        )
        addView(
            icon(context, R.drawable.ic_k_chevron_right, 18, MUTE),
            LinearLayout.LayoutParams(dp(context, 18), dp(context, 18)),
        )
        setOnClickListener { onClick() }
    }

    /** Compact icon + caption chip used for capability summaries. */
    fun featureChip(context: Context, iconRes: Int, label: String): LinearLayout =
        LinearLayout(context).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
            setPadding(dp(context, 8), dp(context, 5), dp(context, 10), dp(context, 5))
            background = rounded(context, CTL, 999f)
            addView(
                icon(context, iconRes, 14, MUTE),
                LinearLayout.LayoutParams(dp(context, 14), dp(context, 14)).apply {
                    marginEnd = dp(context, 5)
                },
            )
            addView(
                TextView(context).apply {
                    text = label
                    textSize = 11f
                    setTextColor(MUTE)
                    typeface = sans(context, WEIGHT_MEDIUM)
                },
            )
        }

    private fun button(
        context: Context,
        label: String,
        iconRes: Int?,
        fill: Int,
        fg: Int,
        radiusDp: Float,
        onClick: () -> Unit,
    ): Button = Button(context).apply {
        text = label
        textSize = 14f
        isAllCaps = false
        maxLines = 2
        ellipsize = android.text.TextUtils.TruncateAt.END
        stateListAnimator = null
        gravity = if (iconRes != null) Gravity.CENTER_VERTICAL or Gravity.START else Gravity.CENTER
        minimumHeight = dp(context, 48)
        setPadding(
            dp(context, if (iconRes != null) 14 else 18),
            dp(context, 10),
            dp(context, 18),
            dp(context, 10),
        )
        applyLeadingIcon(context, this, iconRes, fg)
        setTextColor(fg)
        typeface = sans(context, WEIGHT_SEMIBOLD)
        background = rippled(context, fill, radiusDp)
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
        iconRes: Int? = null,
    ): EditText = EditText(context).apply {
        hint = hintText
        this.inputType = if (multiLine) {
            inputType or android.text.InputType.TYPE_TEXT_FLAG_MULTI_LINE
        } else {
            inputType
        }
        setTextColor(INK)
        setHintTextColor(MUTE)
        this.textSize = textSize
        typeface = sans(context)
        fontFeatureSettings = "tnum"
        setText(text)
        if (multiLine) minLines = 2
        setPadding(dp(context, 12), dp(context, 12), dp(context, 14), dp(context, 12))
        applyLeadingIcon(context, this, iconRes, MUTE)
        background = rounded(context, CTL, 10f, EDGE, 1f)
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
