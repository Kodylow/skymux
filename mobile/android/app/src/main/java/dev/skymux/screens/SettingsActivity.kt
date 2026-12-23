package dev.skymux.screens

import android.Manifest
import android.content.Intent
import android.content.pm.PackageManager
import android.os.Build
import android.os.Bundle
import android.provider.Settings
import android.text.SpannableStringBuilder
import android.text.Spanned
import android.text.style.ForegroundColorSpan
import android.text.style.RelativeSizeSpan
import android.view.View
import android.widget.RadioButton
import android.widget.RadioGroup
import android.widget.Switch
import android.widget.TextView
import dev.skymux.BuildConfig
import dev.skymux.R
import dev.skymux.background.FlightAssist
import dev.skymux.flight.FlightMemory
import dev.skymux.flight.FlightMode
import dev.skymux.state.AppPrefs
import dev.skymux.state.CredentialStore
import dev.skymux.state.savedServerName

class SettingsActivity : Page() {
    private val flightChoices = mapOf(
        R.id.flights_off to FlightMode.OFF,
        R.id.flights_ask to FlightMode.ASK,
        R.id.flights_auto to FlightMode.AUTO,
    )

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        setPage(R.layout.activity_settings, R.string.settings)
        onTap(R.id.boost_row) { open(BoostActivity::class.java) }
        onTap(R.id.report_row) { open(ReportActivity::class.java) }
        onTap(R.id.privacy) { openWeb(PRIVACY_URL) }
        onTap(R.id.notifications_allow) { allowNotifications() }

        label(R.id.flights_off, R.string.flights_off, R.string.flights_off_text)
        label(R.id.flights_ask, R.string.flights_ask, R.string.flights_ask_text)
        label(R.id.flights_auto, R.string.flights_auto, R.string.flights_auto_text)
        val flights = findViewById<RadioGroup>(R.id.flights)
        flights.check(flightChoices.entries.first { it.value == FlightMemory.mode(this) }.key)
        flights.setOnCheckedChangeListener { _, id ->
            FlightAssist.setMode(this, flightChoices.getValue(id))
            showNotificationNotice()
        }

        val prefs = AppPrefs(this)
        val store = CredentialStore(this)
        toggle(R.id.shake_row, R.id.shake_switch, prefs.shakeToReport) { prefs.shakeToReport = it }
        toggle(R.id.edge_row, R.id.edge_switch, store.isEdgeEnabled(), store::setEdgeEnabled)
        findViewById<TextView>(R.id.version).text =
            getString(R.string.version, BuildConfig.VERSION_NAME)
    }

    override fun onStart() {
        super.onStart()
        showBoost()
        showNotificationNotice()
    }

    private fun showBoost() {
        val row = findViewById<RowView>(R.id.boost_row)
        val store = CredentialStore(this)
        row.setTitle(if (store.hasRelay()) R.string.boost else R.string.get_boost)
        row.summary = when {
            store.hasPendingAnonCode() -> getString(R.string.boost_waiting)
            store.hasRelay() -> listOfNotNull(savedServerName(this), AppPrefs(this).passTimeLeft(this)).joinToString(" · ")
            else -> getString(R.string.boost_for_slow)
        }
    }

    /** "Ask me" can't work without notifications, so say so where it is chosen. */
    private fun showNotificationNotice() {
        val blocked = Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU &&
            checkSelfPermission(Manifest.permission.POST_NOTIFICATIONS) != PackageManager.PERMISSION_GRANTED
        findViewById<View>(R.id.notifications_blocked).show(blocked && FlightMemory.mode(this) == FlightMode.ASK)
    }

    private fun allowNotifications() {
        // Android stops showing its own prompt after a refusal, so fall back to its settings page.
        if (FlightAssist.askForNotifications(this)) return
        startActivity(
            Intent(Settings.ACTION_APP_NOTIFICATION_SETTINGS).putExtra(Settings.EXTRA_APP_PACKAGE, packageName),
        )
    }

    override fun onRequestPermissionsResult(requestCode: Int, permissions: Array<String>, grantResults: IntArray) =
        showNotificationNotice()

    /** Makes the whole row work the switch, not only the switch itself. */
    private fun toggle(rowId: Int, switchId: Int, isOn: Boolean, onChange: (Boolean) -> Unit) {
        val switch = findViewById<Switch>(switchId)
        switch.isChecked = isOn
        switch.setOnCheckedChangeListener { _, checked -> onChange(checked) }
        val row = findViewById<View>(rowId)
        row.setOnClickListener { switch.toggle() }
        // One stop for screen readers: the switch, which carries the row's name and state.
        row.isFocusable = false
        row.importantForAccessibility = View.IMPORTANT_FOR_ACCESSIBILITY_NO
    }

    private fun label(id: Int, title: Int, text: Int) {
        val label = SpannableStringBuilder(getString(title)).append('\n')
        val start = label.length
        label.append(getString(text))
        label.setSpan(RelativeSizeSpan(SMALL_TO_BODY), start, label.length, Spanned.SPAN_EXCLUSIVE_EXCLUSIVE)
        label.setSpan(
            ForegroundColorSpan(getColor(R.color.sky_ink_muted)), start, label.length, Spanned.SPAN_EXCLUSIVE_EXCLUSIVE,
        )
        findViewById<RadioButton>(id).text = label
    }

    private companion object {
        const val SMALL_TO_BODY = 14f / 16f
    }
}
