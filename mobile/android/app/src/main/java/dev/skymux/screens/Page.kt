package dev.skymux.screens

import android.app.Activity
import android.app.AlertDialog
import android.content.ActivityNotFoundException
import android.content.ClipData
import android.content.ClipboardManager
import android.content.Intent
import android.net.Uri
import android.os.Build
import android.provider.Settings
import android.view.View
import android.view.WindowInsets
import android.widget.Switch
import android.widget.TextView
import android.widget.Toast
import dev.skymux.R
import dev.skymux.background.Components
import dev.skymux.background.FlightAssist
import dev.skymux.engine.SkyMuxBridge
import dev.skymux.engine.VpnState
import dev.skymux.state.AppPrefs
import dev.skymux.state.CredentialStore
import dev.skymux.state.DirectSites
import dev.skymux.state.SkyMuxServer

/** What every SkyMux screen shares: drawing behind the system bars, and a title with a back button. */
abstract class Page : Activity() {

    /** Shows [layout] under a back button and [title]. */
    protected fun setPage(layout: Int, title: Int) {
        setContentView(R.layout.page)
        layoutInflater.inflate(layout, findViewById(R.id.page), true)
        findViewById<View>(R.id.back).setOnClickListener { goBack() }
        setPageTitle(title)
        fitSystemBars()
    }

    protected fun setPageTitle(title: Int) {
        val view = findViewById<TextView>(R.id.page_title)
        val text = getString(title)
        if (view.text.toString() != text) view.text = text
        setTitle(text)
    }

    protected open fun goBack() = finish()

    /** Keeps content clear of the status bar, navigation bar, camera cutout and keyboard. */
    protected fun fitSystemBars() {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            window.setDecorFitsSystemWindows(false)
        } else {
            @Suppress("DEPRECATION")
            window.decorView.systemUiVisibility = window.decorView.systemUiVisibility or
                View.SYSTEM_UI_FLAG_LAYOUT_STABLE or
                View.SYSTEM_UI_FLAG_LAYOUT_FULLSCREEN or
                View.SYSTEM_UI_FLAG_LAYOUT_HIDE_NAVIGATION
        }
        findViewById<View>(android.R.id.content).setOnApplyWindowInsetsListener { view, insets ->
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
                val bars = insets.getInsets(
                    WindowInsets.Type.systemBars() or WindowInsets.Type.displayCutout() or WindowInsets.Type.ime(),
                )
                view.setPadding(bars.left, bars.top, bars.right, bars.bottom)
            } else {
                @Suppress("DEPRECATION")
                view.setPadding(
                    insets.systemWindowInsetLeft,
                    insets.systemWindowInsetTop,
                    insets.systemWindowInsetRight,
                    insets.systemWindowInsetBottom,
                )
            }
            insets
        }
    }

    protected fun onTap(id: Int, action: () -> Unit) = findViewById<View>(id).setOnClickListener { action() }

    /** Makes the whole row work the switch, not only the switch itself. */
    protected fun toggle(rowId: Int, switchId: Int, isOn: Boolean, onChange: (Boolean) -> Unit) {
        val switch = findViewById<Switch>(switchId)
        // Without this, showing a new state would count as a change by the person.
        switch.setOnCheckedChangeListener(null)
        switch.isChecked = isOn
        switch.setOnCheckedChangeListener { _, checked -> onChange(checked) }
        val row = findViewById<View>(rowId)
        row.setOnClickListener { switch.toggle() }
        // One stop for screen readers: the switch, which carries the row's name and state.
        row.isFocusable = false
        row.importantForAccessibility = View.IMPORTANT_FOR_ACCESSIBILITY_NO
    }

    /** Remembers the choice, and follows it at once if SkyMux is on. */
    protected fun chooseSharing(share: Boolean) {
        AppPrefs(this).shareLearning = share
        if (!share) SkyMuxBridge.waitingResults(this).delete()
        if (VpnState.current != VpnState.State.DISCONNECTED) SkyMuxBridge.shareLearning(share)
    }

    protected fun open(screen: Class<out Activity>) = startActivity(Intent(this, screen))

    protected fun openWeb(url: String) {
        try {
            startActivity(Intent(Intent.ACTION_VIEW, Uri.parse(url)))
        } catch (_: ActivityNotFoundException) {
            Toast.makeText(this, getString(R.string.no_browser, url.substringBefore('#')), Toast.LENGTH_LONG).show()
        }
    }

    /** Opens a page that is on this phone, which needs neither internet nor SkyMux. */
    protected fun showSaved(url: String) =
        startActivity(Components.intent(this, Components.SAVED_PAGE).putExtra(Components.EXTRA_URL, url))

    protected fun confirm(title: Int, text: Int, action: Int, onConfirm: () -> Unit) {
        val dialog = AlertDialog.Builder(this)
            .setTitle(title)
            .setMessage(text)
            .setNegativeButton(R.string.cancel, null)
            .setPositiveButton(action) { _, _ -> onConfirm() }
            .show()
        dialog.getButton(AlertDialog.BUTTON_POSITIVE).setTextColor(getColor(R.color.sky_danger))
    }

    /** Tells the person what a site sees without Boost, and leaves it to them. */
    protected fun askToSkipBoost(site: String, onChosen: () -> Unit) {
        AlertDialog.Builder(this)
            .setTitle(getString(R.string.direct_ask, site))
            .setMessage(getString(R.string.direct_ask_text, site))
            .setNegativeButton(R.string.cancel, null)
            .setPositiveButton(R.string.direct_accept) { _, _ ->
                DirectSites(this).add(site)
                onChosen()
            }
            .show()
    }

    protected fun allowNotifications() {
        // Android stops showing its own prompt after a refusal, so fall back to its settings page.
        if (FlightAssist.askForNotifications(this)) return
        startActivity(
            Intent(Settings.ACTION_APP_NOTIFICATION_SETTINGS).putExtra(Settings.EXTRA_APP_PACKAGE, packageName),
        )
    }

    protected fun turnOnBoostLabel(): Int =
        if (CredentialStore(this).hasRelay()) R.string.turn_on_boost else R.string.get_boost

    protected fun turnOnBoost() {
        val store = CredentialStore(this)
        if (!store.hasRelay()) return startActivity(Components.intent(this, Components.BOOST))
        store.setMode(CredentialStore.MODE_RELAY)
        startActivity(Components.turnOn(this))
    }

    protected fun copy(text: CharSequence) {
        getSystemService(ClipboardManager::class.java).setPrimaryClip(ClipData.newPlainText("SkyMux", text))
    }

    protected fun clipboardText(): String =
        getSystemService(ClipboardManager::class.java).primaryClip
            ?.takeIf { it.itemCount > 0 }
            ?.getItemAt(0)?.coerceToText(this)?.toString()?.trim().orEmpty()

    protected companion object {
        const val PRIVACY_URL = "https://${SkyMuxServer.HOST}/privacy"
    }
}
