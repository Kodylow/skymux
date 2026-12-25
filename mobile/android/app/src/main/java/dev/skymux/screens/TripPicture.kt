package dev.skymux.screens

import android.content.Context
import android.graphics.Canvas
import android.graphics.Outline
import android.graphics.Paint
import android.graphics.Path
import android.graphics.PathMeasure
import android.graphics.RectF
import android.graphics.Typeface
import android.graphics.drawable.Drawable
import android.text.Layout
import android.text.StaticLayout
import android.text.TextPaint
import android.text.TextUtils
import android.util.AttributeSet
import android.view.View
import android.view.ViewOutlineProvider
import dev.skymux.R
import dev.skymux.state.Trip
import dev.skymux.state.TripWords
import kotlin.math.atan2

/**
 * The recap as one picture, drawn the same on the screen and in the file that is shared. The bars
 * are the data that arrived in each five minutes, under the path of the flight. It is always dark,
 * because it is seen outside the app, and its text has the size of the picture, not of the phone's.
 */
internal class TripPicture(private val context: Context, private val words: TripWords, private val withFlight: Boolean) {
    private val trip = words.trip
    private val mark: Drawable? = context.getDrawable(R.drawable.ic_stat_skymux)?.mutate()

    val spoken: String get() = words.spoken(withFlight)

    /** Fills [WIDTH] by [HEIGHT]. */
    fun draw(canvas: Canvas) {
        canvas.drawColor(BACKGROUND)
        drawTop(canvas)
        drawHeadline(canvas)
        drawChart(canvas)
        drawFacts(canvas)
        words.source?.let { line(it, 30f, MUTED).drawAt(canvas, EDGE, HEIGHT - EDGE - 34f) }
    }

    private fun drawTop(canvas: Canvas) {
        drawMark(canvas, EDGE + 22f, EDGE + 24f, 58f, 0f)
        line("SkyMux", 40f, INK, bold = true).drawAt(canvas, EDGE + 64f, EDGE)
        val title = when {
            withFlight && words.flightName != null -> words.flightName.orEmpty()
            trip.flight != null -> context.getString(R.string.trip_picture_title)
            else -> context.getString(R.string.trip_picture_title_other)
        }
        val left = EDGE + 300f
        line(title, 36f, MUTED, width = RIGHT - left, align = Layout.Alignment.ALIGN_OPPOSITE).drawAt(canvas, left, EDGE + 3f)
    }

    private fun drawHeadline(canvas: Canvas) {
        line(words.headline, 168f, INK, bold = true).drawAt(canvas, EDGE, 176f)
        line(words.headlineText, 48f, MUTED).drawAt(canvas, EDGE, 374f)
    }

    private fun drawChart(canvas: Canvas) {
        val paint = Paint(Paint.ANTI_ALIAS_FLAG)
        val length = maxOf(trip.endedAt - trip.startedAt, 1L)
        val slices = ((length + Trip.SLICE_MS - 1) / Trip.SLICE_MS).toInt().coerceIn(1, maxOf(trip.received.size, 1))
        // Long trips put several slices into one bar, so bars stay wide enough to see.
        val perBar = (slices + MOST_BARS - 1) / MOST_BARS
        val bars = trip.received.take(slices).chunked(perBar) { it.sum() }
        val most = bars.maxOrNull()?.coerceAtLeast(1) ?: 1
        val step = (RIGHT - EDGE) / maxOf(bars.size, FEWEST_BARS)
        val gap = minOf(step * 0.25f, 8f)

        paint.color = ACCENT
        bars.forEachIndexed { i, bytes ->
            if (bytes == 0L) return@forEachIndexed
            val height = maxOf(bytes.toFloat() / most * TALLEST_BAR, 4f)
            val left = EDGE + i * step
            val bar = RectF(left, BASE - height, left + step - gap, BASE)
            val round = minOf(8f, bar.width() / 2, height)
            val shape = Path().apply {
                addRoundRect(bar, floatArrayOf(round, round, round, round, 0f, 0f, 0f, 0f), Path.Direction.CW)
            }
            canvas.drawPath(shape, paint)
        }

        paint.color = LINE
        canvas.drawRect(EDGE, BASE, RIGHT, BASE + 3f, paint)

        val path = PathMeasure(flightPath(), false)
        paint.style = Paint.Style.STROKE
        paint.strokeWidth = 5f
        paint.strokeCap = Paint.Cap.ROUND
        paint.color = CONTROL_LINE
        canvas.drawPath(flightPath(), paint)
        paint.style = Paint.Style.FILL

        // The bars end where the last slice does, which can be a little after the trip.
        val end = EDGE + step * bars.size
        val timeWidth = if (bars.isEmpty()) RIGHT - EDGE else (end - EDGE) * length / (bars.size * perBar * Trip.SLICE_MS).toFloat()
        trip.roughPatches.forEach { at ->
            val (x, y) = path.pointAt(EDGE + timeWidth * (at.toFloat() / length).coerceIn(0f, 1f))
            paint.color = BACKGROUND
            canvas.drawCircle(x, y, 19f, paint)
            paint.color = CAUTION
            canvas.drawCircle(x, y, 13f, paint)
        }
        val position = FloatArray(2)
        val direction = FloatArray(2)
        path.getPosTan(path.length, position, direction)
        val angle = Math.toDegrees(atan2(direction[1], direction[0]).toDouble()).toFloat()
        drawMark(canvas, position[0], position[1], 72f, angle + 90f)

        drawKey(canvas, paint)
    }

    /** What the marks are, and how long the time line is. */
    private fun drawKey(canvas: Canvas, paint: Paint) {
        val top = BASE + 20f
        var left = EDGE
        fun entry(text: Int, color: Int, isRound: Boolean) {
            paint.color = color
            val middle = top + 20f
            if (isRound) {
                canvas.drawCircle(left + 12f, middle, 12f, paint)
            } else {
                canvas.drawRoundRect(RectF(left, middle - 12f, left + 24f, middle + 12f), 5f, 5f, paint)
            }
            val label = line(context.getString(text), 30f, MUTED)
            label.drawAt(canvas, left + 38f, top)
            left += 38f + label.getLineWidth(0) + 44f
        }
        if (trip.receivedBytes > 0) entry(R.string.trip_key_received, ACCENT, isRound = false)
        if (trip.roughPatches.isNotEmpty()) entry(R.string.trip_key_rough, CAUTION, isRound = true)
        line(words.length, 30f, MUTED, width = RIGHT - left, align = Layout.Alignment.ALIGN_OPPOSITE).drawAt(canvas, left, top)
    }

    private fun drawFacts(canvas: Canvas) {
        var top = FACTS_TOP
        words.facts.forEach { (value, label) ->
            line(value, 44f, INK, bold = true, width = LABEL_LEFT - EDGE - 20f).drawAt(canvas, EDGE, top)
            line(label, 36f, MUTED, width = RIGHT - LABEL_LEFT).drawAt(canvas, LABEL_LEFT, top + 6f)
            top += 62f
        }
    }

    /** Up, along and down, like a flight. */
    private fun flightPath() = Path().apply {
        moveTo(EDGE, PATH_LOW)
        cubicTo(EDGE + 200f, PATH_HIGH, RIGHT - 260f, PATH_HIGH, RIGHT - 30f, PATH_LOW)
    }

    private fun PathMeasure.pointAt(x: Float): Pair<Float, Float> {
        val point = FloatArray(2)
        var low = 0f
        var high = length
        repeat(20) {
            val middle = (low + high) / 2
            getPosTan(middle, point, null)
            if (point[0] < x) low = middle else high = middle
        }
        return point[0] to point[1]
    }

    private fun drawMark(canvas: Canvas, x: Float, y: Float, size: Float, angle: Float) {
        val mark = mark ?: return
        val half = (size / 2).toInt()
        canvas.save()
        canvas.translate(x, y)
        canvas.rotate(angle)
        mark.setTint(ACCENT)
        mark.setBounds(-half, -half, half, half)
        mark.draw(canvas)
        canvas.restore()
    }

    /** One line that shrinks to fit, because translations and long flights have no fixed length. */
    private fun line(
        text: String,
        size: Float,
        color: Int,
        bold: Boolean = false,
        width: Float = RIGHT - EDGE,
        align: Layout.Alignment = Layout.Alignment.ALIGN_NORMAL,
    ): StaticLayout {
        val paint = TextPaint(Paint.ANTI_ALIAS_FLAG).apply {
            this.color = color
            textSize = size
            if (bold) typeface = Typeface.create("sans-serif", Typeface.BOLD)
        }
        val fits = width / maxOf(paint.measureText(text), 1f)
        if (fits < 1f) paint.textSize = maxOf(size * fits * 0.99f, size * SMALLEST_SHRINK)
        return StaticLayout.Builder.obtain(text, 0, text.length, paint, width.toInt())
            .setAlignment(align)
            .setMaxLines(1)
            .setEllipsize(TextUtils.TruncateAt.END)
            .setIncludePad(false)
            .build()
    }

    private fun StaticLayout.drawAt(canvas: Canvas, x: Float, y: Float) {
        canvas.save()
        canvas.translate(x, y)
        draw(canvas)
        canvas.restore()
    }

    companion object {
        const val WIDTH = 1080
        const val HEIGHT = 1350

        private const val EDGE = 72f
        private const val RIGHT = WIDTH - EDGE
        private const val PATH_LOW = 620f
        private const val PATH_HIGH = 430f
        private const val BASE = 880f
        private const val TALLEST_BAR = 200f
        private const val FACTS_TOP = 962f
        private const val LABEL_LEFT = 380f
        private const val MOST_BARS = 60
        private const val FEWEST_BARS = 12
        private const val SMALLEST_SHRINK = 0.5f

        // The dark colours of the design system.
        private const val BACKGROUND = 0xFF090D16.toInt()
        private const val INK = 0xFFF8FAFC.toInt()
        private const val MUTED = 0xFFA3B1C6.toInt()
        private const val LINE = 0xFF24324B.toInt()
        private const val CONTROL_LINE = 0xFF7285A0.toInt()
        private const val ACCENT = 0xFF2DD4BF.toInt()
        private const val CAUTION = 0xFFFBBF24.toInt()
    }
}

/** Shows the picture as wide as there is room. */
class TripPictureView @JvmOverloads constructor(context: Context, attrs: AttributeSet? = null) : View(context, attrs) {
    private var picture: TripPicture? = null

    init {
        clipToOutline = true
        outlineProvider = object : ViewOutlineProvider() {
            override fun getOutline(view: View, outline: Outline) =
                outline.setRoundRect(0, 0, view.width, view.height, view.context.dp(20).toFloat())
        }
    }

    internal fun show(picture: TripPicture) {
        this.picture = picture
        contentDescription = picture.spoken
        invalidate()
    }

    override fun onMeasure(widthMeasureSpec: Int, heightMeasureSpec: Int) {
        val width = MeasureSpec.getSize(widthMeasureSpec)
        setMeasuredDimension(width, width * TripPicture.HEIGHT / TripPicture.WIDTH)
    }

    override fun onDraw(canvas: Canvas) {
        val scale = width.toFloat() / TripPicture.WIDTH
        canvas.scale(scale, scale)
        picture?.draw(canvas)
    }
}
