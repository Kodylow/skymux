package dev.skymux.screens

import android.content.Intent
import android.os.Bundle
import android.view.View
import android.widget.Button
import android.widget.EditText
import android.widget.TextView
import dev.skymux.R
import dev.skymux.state.AppPrefs
import dev.skymux.state.Background
import dev.skymux.state.ProblemReport

class ReportActivity : Page() {
    private var previewShown = false

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        setPage(R.layout.activity_report, R.string.report_problem)
        if (savedInstanceState == null) ProblemReport.reset()
        onTap(R.id.send) { ProblemReport.send(this, note()) }
        onTap(R.id.share) { share() }
        val prefs = AppPrefs(this)
        toggle(R.id.shake_row, R.id.shake_switch, prefs.shakeToReport) { prefs.shakeToReport = it }
        onTap(R.id.preview_toggle) { showPreview(!previewShown) }
        showPreview(savedInstanceState?.getBoolean(KEY_PREVIEW) ?: false)
    }

    override fun onSaveInstanceState(outState: Bundle) {
        super.onSaveInstanceState(outState)
        outState.putBoolean(KEY_PREVIEW, previewShown)
    }

    override fun onStart() {
        super.onStart()
        ProblemReport.listen(this, ::render)
    }

    override fun onStop() {
        ProblemReport.stopListening(this)
        super.onStop()
    }

    private fun note() = findViewById<EditText>(R.id.note).text.toString()

    private fun render(state: ProblemReport.State) {
        val sent = state as? ProblemReport.State.Sent
        findViewById<View>(R.id.form).show(sent == null)
        findViewById<View>(R.id.share).show(sent == null)
        findViewById<TextView>(R.id.sent).setTextOrHide(
            sent?.let { getString(R.string.report_sent) + "\n" + getString(R.string.report_sent_text, it.reference) },
        )
        findViewById<Button>(R.id.send).apply {
            show(sent == null)
            setText(if (state == ProblemReport.State.Sending) R.string.report_sending else R.string.report_send)
        }
        findViewById<TextView>(R.id.message).apply {
            setBackgroundResource(R.drawable.message_failed)
            compoundDrawableTintList = getColorStateList(R.color.sky_danger)
            setTextOrHide(if (state == ProblemReport.State.Failed) getString(R.string.report_failed) else null)
        }
    }

    private fun showPreview(shown: Boolean) {
        previewShown = shown
        findViewById<Button>(R.id.preview_toggle).setText(if (shown) R.string.report_hide else R.string.report_show)
        val preview = findViewById<TextView>(R.id.preview)
        preview.show(shown)
        if (shown) withReport { preview.text = it }
    }

    private fun share() = withReport { report ->
        val send = Intent(Intent.ACTION_SEND)
            .setType("text/plain")
            .putExtra(Intent.EXTRA_SUBJECT, getString(R.string.report_subject))
            .putExtra(Intent.EXTRA_TEXT, report)
        startActivity(Intent.createChooser(send, getString(R.string.report_subject)))
    }

    private fun withReport(use: (String) -> Unit) {
        val note = note()
        val app = applicationContext
        Background.execute {
            val report = ProblemReport.build(app, note).toString(2)
            runOnUiThread { if (!isDestroyed) use(report) }
        }
    }

    private companion object {
        const val KEY_PREVIEW = "preview"
    }
}
