package dev.skymux.screens

import android.app.Activity
import android.content.Intent
import android.net.VpnService
import android.os.Bundle
import dev.skymux.R
import dev.skymux.state.AppPrefs

/**
 * Explains what the VPN permission is for before Android asks for it. Returns RESULT_OK once both
 * this notice and Android's own prompt are accepted; leaving any other way counts as "Not now".
 */
class ConsentActivity : Page() {
    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        setPage(R.layout.activity_consent, R.string.consent_title)
        onTap(R.id.accept) {
            AppPrefs(this).vpnNoticeAccepted = true
            askAndroid()
        }
        onTap(R.id.decline) { finish() }
        onTap(R.id.privacy) { openWeb(PRIVACY_URL) }
    }

    private fun askAndroid() {
        val prompt = VpnService.prepare(this) ?: return allowed()
        @Suppress("DEPRECATION") // The replacement needs AndroidX.
        startActivityForResult(prompt, REQUEST_VPN)
    }

    @Deprecated("Deprecated in Java")
    override fun onActivityResult(requestCode: Int, resultCode: Int, data: Intent?) {
        if (resultCode == RESULT_OK) {
            allowed()
        } else {
            // Google Play wants the notice shown again after a refusal.
            AppPrefs(this).vpnNoticeAccepted = false
            finish()
        }
    }

    private fun allowed() {
        setResult(RESULT_OK)
        finish()
    }

    companion object {
        private const val REQUEST_VPN = 1

        fun isNeeded(activity: Activity): Boolean =
            !AppPrefs(activity).vpnNoticeAccepted || VpnService.prepare(activity) != null
    }
}
