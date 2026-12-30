package dev.skymux.screens

import android.content.Context
import android.graphics.Canvas
import android.graphics.Paint
import android.graphics.Path
import android.graphics.RectF
import android.util.AttributeSet
import android.view.View
import dev.skymux.R
import kotlin.math.min

/**
 * Flat, high-contrast directional dial for the Spot & Router Finder.
 * Shows 360-degree scan coverage and an arrow pointing toward the router (or best spot).
 * Uses only palette roles from docs/design-system.md (no gradients or glows).
 */
class CompassDialView @JvmOverloads constructor(
    context: Context,
    attrs: AttributeSet? = null,
) : View(context, attrs) {
    private val density = resources.displayMetrics.density
    private val arcRect = RectF()
    private val arrowPath = Path()

    private val ringPaint = Paint(Paint.ANTI_ALIAS_FLAG).apply {
        style = Paint.Style.STROKE
        strokeWidth = 6f * density
        strokeCap = Paint.Cap.ROUND
        color = context.getColor(R.color.sky_line)
    }

    private val coveragePaint = Paint(Paint.ANTI_ALIAS_FLAG).apply {
        style = Paint.Style.STROKE
        strokeWidth = 6f * density
        strokeCap = Paint.Cap.ROUND
        color = context.getColor(R.color.sky_control_line)
    }

    private val arrowPaint = Paint(Paint.ANTI_ALIAS_FLAG).apply {
        style = Paint.Style.FILL
        color = context.getColor(R.color.sky_live)
    }

    private val dotPaint = Paint(Paint.ANTI_ALIAS_FLAG).apply {
        style = Paint.Style.FILL
        color = context.getColor(R.color.sky_ink_muted)
    }

    private var coverage: Float = 0f
    private var arrowDeg: Float? = null
    private var locked: Boolean = false

    fun update(coverageFraction: Float, relativeArrowDeg: Float?, isLocked: Boolean) {
        coverage = coverageFraction.coerceIn(0f, 1f)
        arrowDeg = relativeArrowDeg
        locked = isLocked
        coveragePaint.color = context.getColor(if (locked) R.color.sky_live else R.color.sky_control_line)
        arrowPaint.color = context.getColor(if (locked) R.color.sky_live else R.color.sky_ink)
        invalidate()
    }

    override fun onMeasure(widthMeasureSpec: Int, heightMeasureSpec: Int) {
        val desired = (144f * density).toInt()
        val w = resolveSize(desired, widthMeasureSpec)
        val h = resolveSize(desired, heightMeasureSpec)
        val size = min(w, h)
        setMeasuredDimension(size, size)
    }

    override fun onDraw(canvas: Canvas) {
        super.onDraw(canvas)
        val cx = width / 2f
        val cy = height / 2f
        val pad = 8f * density
        val radius = min(cx, cy) - pad
        if (radius <= 0f) return

        // Base ring
        canvas.drawCircle(cx, cy, radius, ringPaint)

        // Scan coverage arc starting from top (-90 deg)
        if (coverage > 0.01f) {
            arcRect.set(cx - radius, cy - radius, cx + radius, cy + radius)
            canvas.drawArc(arcRect, -90f, coverage * 360f, false, coveragePaint)
        }

        val deg = arrowDeg
        if (deg != null) {
            canvas.save()
            canvas.rotate(deg, cx, cy)
            val tipY = cy - radius * 0.64f
            val baseY = cy + radius * 0.42f
            val notchY = cy + radius * 0.16f
            val halfW = radius * 0.34f

            arrowPath.reset()
            arrowPath.moveTo(cx, tipY)
            arrowPath.lineTo(cx + halfW, baseY)
            arrowPath.lineTo(cx, notchY)
            arrowPath.lineTo(cx - halfW, baseY)
            arrowPath.close()
            canvas.drawPath(arrowPath, arrowPaint)
            canvas.restore()
        } else {
            // Subtle center dot while gathering directional samples
            canvas.drawCircle(cx, cy, 8f * density, dotPaint)
        }
    }
}
