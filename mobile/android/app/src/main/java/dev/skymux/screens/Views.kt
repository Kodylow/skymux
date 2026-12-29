package dev.skymux.screens

import android.app.AlertDialog
import android.content.Context
import android.graphics.drawable.Drawable
import android.os.Build
import android.util.AttributeSet
import android.view.Gravity
import android.view.View
import android.view.ViewGroup
import android.widget.Button
import android.widget.ImageButton
import android.widget.ImageView
import android.widget.LinearLayout
import android.widget.TextView
import dev.skymux.R

/** A column that stops growing at a comfortable reading width on tablets and in landscape. */
class ColumnView @JvmOverloads constructor(context: Context, attrs: AttributeSet? = null) :
    LinearLayout(context, attrs) {

    override fun onMeasure(widthMeasureSpec: Int, heightMeasureSpec: Int) {
        val limit = context.dp(MAX_WIDTH_DP) + paddingStart + paddingEnd
        val width = MeasureSpec.getSize(widthMeasureSpec).coerceAtMost(limit)
        super.onMeasure(MeasureSpec.makeMeasureSpec(width, MeasureSpec.getMode(widthMeasureSpec)), heightMeasureSpec)
    }

    private companion object {
        const val MAX_WIDTH_DP = 480
    }
}

/**
 * One line of a card: icon, title, optional second line, a button that explains more, and whatever
 * control the layout puts inside it. It has no fixed height, so it grows with the text size.
 */
class RowView @JvmOverloads constructor(context: Context, attrs: AttributeSet? = null) :
    LinearLayout(context, attrs) {

    private val titleView: TextView
    private val summaryView: TextView
    private val arrow: ImageView
    private val infoButton: ImageButton

    var summary: CharSequence?
        get() = summaryView.text
        set(value) = summaryView.setTextOrHide(value)

    var opensScreen: Boolean
        get() = arrow.visibility == View.VISIBLE
        set(value) = arrow.show(value)

    /** Whether the arrow says that more is open below, or null for a row that doesn't fold. */
    var isUnfolded: Boolean? = null
        set(value) {
            field = value
            if (value == null) return
            arrow.setImageResource(R.drawable.ic_expand)
            arrow.rotation = if (value) 180f else 0f
            arrow.show(true)
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
                stateDescription = context.getString(if (value) R.string.unfolded else R.string.folded)
            }
        }

    /** The full explanation, for the few who want it. The row itself says what people decide on. */
    var info: CharSequence? = null
        set(value) {
            field = value
            infoButton.show(!value.isNullOrEmpty())
        }

    init {
        orientation = HORIZONTAL
        gravity = Gravity.CENTER_VERTICAL
        minimumHeight = context.dp(56)
        val side = context.dp(16)
        setPaddingRelative(side, context.dp(8), side, context.dp(8))
        setBackgroundResource(context.themeResource(android.R.attr.selectableItemBackground))

        val a = context.obtainStyledAttributes(attrs, R.styleable.RowView)
        try {
            a.getDrawable(R.styleable.RowView_android_icon)?.let(::addIcon)
            val texts = LinearLayout(context).apply { orientation = VERTICAL }
            titleView = TextView(context, null, 0, R.style.Text_Body).apply {
                text = a.getText(R.styleable.RowView_android_title)
                textAlignment = TEXT_ALIGNMENT_VIEW_START
            }
            summaryView = TextView(context, null, 0, R.style.Text_Small).apply {
                textAlignment = TEXT_ALIGNMENT_VIEW_START
            }
            texts.addView(titleView)
            texts.addView(summaryView)
            addView(texts, LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f).apply { marginEnd = context.dp(8) })
            infoButton = ImageButton(context).apply {
                setImageResource(R.drawable.ic_info)
                setColorFilter(context.getColor(R.color.sky_ink_muted))
                setBackgroundResource(context.themeResource(android.R.attr.selectableItemBackgroundBorderless))
                setOnClickListener { showInfo() }
            }
            addView(infoButton, LayoutParams(context.dp(48), context.dp(48)))
            arrow = ImageView(context).apply {
                setImageResource(R.drawable.ic_chevron)
                setColorFilter(context.getColor(R.color.sky_ink_muted))
                importantForAccessibility = View.IMPORTANT_FOR_ACCESSIBILITY_NO
            }
            addView(arrow)
            summary = a.getText(R.styleable.RowView_android_summary)
            opensScreen = a.getBoolean(R.styleable.RowView_opensScreen, false)
            if (a.getBoolean(R.styleable.RowView_expands, false)) isUnfolded = false
            info = a.getText(R.styleable.RowView_info)
            infoButton.contentDescription = context.getString(R.string.about_row, titleView.text)
        } finally {
            a.recycle()
        }
    }

    fun setTitle(text: Int) = titleView.setText(text)

    fun setTitle(text: CharSequence) {
        titleView.text = text
    }

    private fun showInfo() {
        AlertDialog.Builder(context)
            .setTitle(titleView.text)
            .setMessage(info)
            .setPositiveButton(R.string.close, null)
            .show()
    }

    private fun addIcon(icon: Drawable) {
        val view = ImageView(context).apply {
            setImageDrawable(icon)
            setColorFilter(context.getColor(R.color.sky_ink))
            importantForAccessibility = View.IMPORTANT_FOR_ACCESSIBILITY_NO
        }
        addView(view, LayoutParams(context.dp(24), context.dp(24)).apply { marginEnd = context.dp(16) })
    }
}

/** A label with its value at the end of the line, or under it once the text is large. */
class ValueView @JvmOverloads constructor(context: Context, attrs: AttributeSet? = null) :
    LinearLayout(context, attrs) {

    private val label = TextView(context, null, 0, R.style.Text_Body).apply {
        textAlignment = TEXT_ALIGNMENT_VIEW_START
    }
    private val value = TextView(context, null, 0, R.style.Text_Body_Muted).apply {
        fontFeatureSettings = "tnum"
    }

    init {
        val stacked = resources.configuration.fontScale >= STACK_FROM_FONT_SCALE
        orientation = if (stacked) VERTICAL else HORIZONTAL
        minimumHeight = context.dp(56)
        gravity = Gravity.CENTER_VERTICAL
        // Rows added to a card from code bring their own padding; layouts set theirs.
        if (attrs == null) {
            setPaddingRelative(context.dp(16), context.dp(12), context.dp(16), context.dp(12))
        }
        val wrap = ViewGroup.LayoutParams.WRAP_CONTENT
        if (stacked) {
            addView(label)
            addView(value)
        } else {
            addView(label, LayoutParams(0, wrap, 1f).apply { marginEnd = context.dp(16) })
            value.gravity = Gravity.END
            addView(value, LayoutParams(wrap, wrap).apply { weight = 0f })
        }
        // Read the pair as one item: "Delay, 610 ms".
        isScreenReaderFocusable = true
    }

    fun set(labelText: CharSequence, valueText: CharSequence) {
        if (label.text.toString() != labelText.toString()) label.text = labelText
        if (value.text.toString() != valueText.toString()) value.text = valueText
    }

    private companion object {
        const val STACK_FROM_FONT_SCALE = 1.3f
    }
}

internal fun Context.dp(value: Int): Int = (value * resources.displayMetrics.density + 0.5f).toInt()

/** The one filled button of a screen, or a quiet one beside it. */
internal fun Button.setMain(isMain: Boolean) {
    setBackgroundResource(if (isMain) R.drawable.button_main else R.drawable.button_quiet)
    setTextColor(context.getColor(if (isMain) R.color.sky_on_action else R.color.sky_ink))
}

internal fun Context.themeResource(attr: Int): Int =
    android.util.TypedValue().also { theme.resolveAttribute(attr, it, true) }.resourceId

internal fun View.show(visible: Boolean) {
    visibility = if (visible) View.VISIBLE else View.GONE
}

/** Leaves unchanged text alone, so screen readers don't announce it again. */
internal fun TextView.setTextOrHide(value: CharSequence?) {
    show(!value.isNullOrEmpty())
    if (value != null && text.toString() != value.toString()) text = value
}
