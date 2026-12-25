package dev.skymux.screens

import android.content.ClipData
import android.content.Intent
import android.graphics.Bitmap
import android.graphics.Canvas
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.view.View
import android.widget.TextView
import android.widget.Toast
import androidx.core.content.FileProvider
import dev.skymux.R
import dev.skymux.state.Background
import dev.skymux.state.TripStore
import dev.skymux.state.TripWords
import java.io.File
import java.io.IOException

/** How the last flight went, as a picture to share. */
class TripActivity : Page() {
    private val main = Handler(Looper.getMainLooper())
    private var withFlight = false
    private var visible = false

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        setPage(R.layout.activity_trip, R.string.trip_flight)
        // Where someone flew is theirs to add, so it is off each time.
        withFlight = savedInstanceState?.getBoolean(KEY_WITH_FLIGHT) ?: false
    }

    override fun onSaveInstanceState(state: Bundle) {
        super.onSaveInstanceState(state)
        state.putBoolean(KEY_WITH_FLIGHT, withFlight)
    }

    override fun onStart() {
        super.onStart()
        visible = true
        val words = TripStore(this).last()?.let { TripWords(this, it) }
        findViewById<View>(R.id.trip).show(words != null)
        findViewById<View>(R.id.trip_none).show(words == null)
        if (words != null) show(words)
    }

    override fun onStop() {
        visible = false
        super.onStop()
    }

    private fun show(words: TripWords) {
        setPageTitle(if (words.trip.flight != null) R.string.trip_flight else R.string.trip_other)
        draw(words)
        val row = findViewById<RowView>(R.id.flight_row)
        row.show(words.flightName != null)
        row.summary = words.flightName
        toggle(R.id.flight_row, R.id.flight_switch, withFlight) {
            withFlight = it
            draw(words)
        }
        onTap(R.id.share) { share(words) }
        findViewById<TextView>(R.id.how_title).setText(
            if (words.saved != null) R.string.trip_how_title else R.string.trip_no_estimate_title,
        )
        findViewById<TextView>(R.id.how).text = words.explanation
    }

    private fun draw(words: TripWords) =
        findViewById<TripPictureView>(R.id.picture).show(TripPicture(this, words, withFlight))

    private fun share(words: TripWords) {
        val picture = TripPicture(this, words, withFlight)
        val file = File(cacheDir, "trip/skymux.png")
        Background.execute {
            val isSaved = save(picture, file)
            main.post {
                if (!visible) return@post
                if (isSaved) send(file, words) else Toast.makeText(this, R.string.trip_share_failed, Toast.LENGTH_LONG).show()
            }
        }
    }

    private fun save(picture: TripPicture, file: File): Boolean {
        val bitmap = Bitmap.createBitmap(TripPicture.WIDTH, TripPicture.HEIGHT, Bitmap.Config.ARGB_8888)
        return try {
            picture.draw(Canvas(bitmap))
            file.parentFile?.mkdirs()
            file.outputStream().use { bitmap.compress(Bitmap.CompressFormat.PNG, 100, it) }
        } catch (_: IOException) {
            false
        } finally {
            bitmap.recycle()
        }
    }

    private fun send(file: File, words: TripWords) {
        val uri = FileProvider.getUriForFile(this, "$packageName.sent", file)
        val send = Intent(Intent.ACTION_SEND)
            .setType("image/png")
            .putExtra(Intent.EXTRA_STREAM, uri)
            .addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
        // The chooser shows a preview of what is in the clip, and passes the permission on for it.
        send.clipData = ClipData.newUri(contentResolver, words.headline, uri)
        startActivity(Intent.createChooser(send, getString(R.string.trip_share)))
    }

    private companion object {
        const val KEY_WITH_FLIGHT = "with_flight"
    }
}
