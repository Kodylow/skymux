package dev.skymux.screens

import android.Manifest
import android.app.AlertDialog
import android.content.Intent
import android.content.pm.PackageManager
import android.os.Build
import android.os.Bundle
import android.provider.Settings
import android.text.InputType
import android.text.SpannableStringBuilder
import android.text.Spanned
import android.text.style.ForegroundColorSpan
import android.text.format.DateUtils
import android.text.format.Formatter
import android.text.style.RelativeSizeSpan
import android.view.View
import android.widget.EditText
import android.widget.RadioButton
import android.widget.RadioGroup
import android.widget.TextView
import android.widget.Toast
import dev.skymux.BuildConfig
import dev.skymux.R
import dev.skymux.background.FlightAssist
import dev.skymux.engine.SkyMuxBridge
import dev.skymux.engine.VpnState
import dev.skymux.flight.FlightMemory
import dev.skymux.flight.FlightMode
import dev.skymux.state.AppPrefs
import dev.skymux.state.CredentialStore
import dev.skymux.state.DirectSites
import dev.skymux.state.MobileDataPlan
import dev.skymux.state.RealNetwork
import dev.skymux.state.savedServerName
import java.time.ZoneId

class SettingsActivity : Page() {
    private lateinit var mobileData: MobileDataPlan
    private val flightChoices = mapOf(
        R.id.flights_off to FlightMode.OFF,
        R.id.flights_ask to FlightMode.ASK,
        R.id.flights_auto to FlightMode.AUTO,
    )

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        setPage(R.layout.activity_settings, R.string.settings)
        onTap(R.id.boost_row) { open(BoostActivity::class.java) }
        onTap(R.id.direct_row) { showDirectSites() }
        onTap(R.id.report_row) { open(ReportActivity::class.java) }
        onTap(R.id.phone_test_row) { open(PhoneTestActivity::class.java) }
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

        mobileData = MobileDataPlan(this)
        onTap(R.id.mobile_limit_row) { chooseMobileLimit() }

        val prefs = AppPrefs(this)
        val store = CredentialStore(this)
        toggle(R.id.shake_row, R.id.shake_switch, prefs.shakeToReport) { prefs.shakeToReport = it }
        toggle(R.id.share_row, R.id.share_switch, prefs.shareLearning == true, ::chooseSharing)
        toggle(R.id.names_row, R.id.names_switch, prefs.fastNames, ::chooseFastNames)
        toggle(R.id.edge_row, R.id.edge_switch, store.isEdgeEnabled(), store::setEdgeEnabled)
        findViewById<TextView>(R.id.version).text =
            getString(R.string.version, BuildConfig.VERSION_NAME)
    }

    override fun onStart() {
        super.onStart()
        showBoost()
        showDirectRow()
        showMobileData()
        showNotificationNotice()
        showNames()
    }

    private fun showNames() {
        val isPrivate = RealNetwork.hasPrivateDns(RealNetwork.link(this))
        findViewById<RowView>(R.id.names_row).summary =
            getString(if (isPrivate) R.string.fast_names_private else R.string.fast_names_text)
    }

    /** Remembers the choice, and follows it at once if SkyMux is on. */
    private fun chooseFastNames(on: Boolean) {
        AppPrefs(this).fastNames = on
        if (VpnState.current == VpnState.State.DISCONNECTED) return
        SkyMuxBridge.useFastNames(RealNetwork.wantsFastNames(this, RealNetwork.link(this)))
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

    private fun showDirectRow() {
        val row = findViewById<RowView>(R.id.direct_row)
        row.show(CredentialStore(this).hasRelay())
        row.summary = DirectSites(this).all.joinToString(", ").ifEmpty { getString(R.string.direct_sites_text) }
    }

    private fun showDirectSites() {
        val sites = DirectSites(this).all
        if (sites.isEmpty()) return addDirectSite()
        AlertDialog.Builder(this)
            .setTitle(R.string.direct_sites)
            .setItems(sites.toTypedArray()) { _, chosen -> removeDirectSite(sites[chosen]) }
            .setNegativeButton(R.string.cancel, null)
            .setPositiveButton(R.string.direct_add) { _, _ -> addDirectSite() }
            .show()
    }

    private fun addDirectSite() {
        val name = EditText(this).apply {
            setHint(R.string.direct_hint)
            inputType = InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_VARIATION_URI
        }
        AlertDialog.Builder(this)
            .setTitle(R.string.direct_add)
            .setView(name)
            .setNegativeButton(R.string.cancel, null)
            .setPositiveButton(R.string.direct_add) { _, _ ->
                val site = DirectSites.siteOf(name.text.toString())
                if (site == null) {
                    Toast.makeText(this, R.string.direct_not_a_site, Toast.LENGTH_LONG).show()
                } else {
                    askToSkipBoost(site) { showDirectRow() }
                }
            }
            .show()
    }

    private fun removeDirectSite(site: String) {
        AlertDialog.Builder(this)
            .setTitle(getString(R.string.direct_remove, site))
            .setNegativeButton(R.string.cancel, null)
            .setPositiveButton(R.string.direct_remove_accept) { _, _ ->
                DirectSites(this).remove(site)
                showDirectRow()
            }
            .show()
    }

    /** Only a server can put two networks together, so without one there is nothing to choose. */
    private fun showMobileData() {
        val hasServer = CredentialStore(this).hasRelay()
        findViewById<View>(R.id.mobile_title).show(hasServer)
        findViewById<View>(R.id.mobile_card).show(hasServer)
        toggle(R.id.mobile_row, R.id.mobile_switch, mobileData.isOn) { on ->
            if (on) {
                askForMobileData()
            } else {
                mobileData.isOn = false
                showMobileData()
            }
        }
        findViewById<RowView>(R.id.mobile_row).summary = when {
            !mobileData.isOn -> getString(R.string.mobile_text)
            mobileData.isUsedUp -> getString(R.string.mobile_used_up, renewalDate())
            else -> getString(R.string.mobile_used, size(mobileData.usedBytes), size(mobileData.limitBytes))
        }
        val limit = findViewById<RowView>(R.id.mobile_limit_row)
        limit.show(mobileData.isOn)
        limit.summary = size(mobileData.limitBytes)
    }

    private fun askForMobileData() {
        AlertDialog.Builder(this)
            .setTitle(R.string.mobile_ask)
            .setMessage(getString(R.string.mobile_ask_text, size(mobileData.limitBytes)))
            .setNegativeButton(R.string.cancel, null)
            .setPositiveButton(R.string.mobile_accept) { _, _ -> mobileData.isOn = true }
            // The switch goes back unless the person agreed.
            .setOnDismissListener { showMobileData() }
            .show()
    }

    private fun chooseMobileLimit() {
        val limits = MobileDataPlan.LIMITS
        val labels = limits.map(::size).toTypedArray()
        AlertDialog.Builder(this)
            .setTitle(R.string.mobile_limit)
            .setSingleChoiceItems(labels, limits.indexOf(mobileData.limitBytes)) { dialog, chosen ->
                mobileData.limitBytes = limits[chosen]
                dialog.dismiss()
                showMobileData()
            }
            .setNegativeButton(R.string.cancel, null)
            .show()
    }

    private fun renewalDate(): String {
        val start = mobileData.renewsOn.atStartOfDay(ZoneId.systemDefault()).toInstant().toEpochMilli()
        return DateUtils.formatDateTime(this, start, DateUtils.FORMAT_SHOW_DATE or DateUtils.FORMAT_NO_YEAR)
    }

    private fun size(bytes: Long): String = Formatter.formatShortFileSize(this, bytes)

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
