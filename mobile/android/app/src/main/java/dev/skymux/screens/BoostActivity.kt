package dev.skymux.screens

import android.app.Activity
import android.content.Context
import android.content.Intent
import android.net.Uri
import android.os.Build
import android.os.Bundle
import android.view.View
import android.view.ViewGroup
import android.view.inputmethod.EditorInfo
import android.widget.Button
import android.widget.EditText
import android.widget.TextView
import android.window.OnBackInvokedDispatcher
import dev.skymux.BuildConfig
import dev.skymux.R
import dev.skymux.background.Components
import dev.skymux.background.FlightAssist
import dev.skymux.engine.VpnState
import dev.skymux.state.AppLogBuffer
import dev.skymux.state.AppPrefs
import dev.skymux.state.Background
import dev.skymux.state.BoostSetup
import dev.skymux.state.CredentialStore
import dev.skymux.state.PassCode
import dev.skymux.state.SetupLink
import dev.skymux.state.SkyMuxServer
import dev.skymux.state.isSkyMuxServer
import dev.skymux.state.previousServerName
import dev.skymux.state.savedServerName
import java.security.GeneralSecurityException

/** Gets Boost working: buy a pass, enter one, or connect your own server. */
class BoostActivity : Page() {
    private enum class Section(val view: Int, val title: Int) {
        CHOOSE(R.id.section_choose, R.string.get_boost),
        PASS(R.id.section_pass, R.string.enter_pass_code),
        SERVER(R.id.section_server, R.string.connect_server),
        WAITING(R.id.section_waiting, R.string.waiting_title),
        READY(R.id.section_ready, R.string.boost_ready),
    }

    private val store by lazy { CredentialStore(this) }
    private lateinit var section: Section
    private var fromLink = false

    /** Coming back from the browser checks by itself, but only once per visit. */
    private var checkOnReturn = false

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        setPage(R.layout.activity_boost, R.string.get_boost)
        setUpButtons()
        handleSystemBack()
        if (savedInstanceState == null) {
            BoostSetup.reset()
            section = openingSection()
            if (intent.getBooleanExtra(EXTRA_BROKEN, false)) BoostSetup.fail(R.string.saved_server_broken)
        } else {
            section = Section.valueOf(savedInstanceState.getString(KEY_SECTION, Section.CHOOSE.name))
            fromLink = savedInstanceState.getBoolean(KEY_FROM_LINK)
        }
        show(section)
    }

    override fun onSaveInstanceState(outState: Bundle) {
        super.onSaveInstanceState(outState)
        outState.putString(KEY_SECTION, section.name)
        outState.putBoolean(KEY_FROM_LINK, fromLink)
    }

    override fun onStart() {
        super.onStart()
        BoostSetup.listen(this, ::render)
        if (section == Section.WAITING && checkOnReturn) {
            checkOnReturn = false
            BoostSetup.checkPurchase(this, quiet = true)
        }
    }

    override fun onStop() {
        BoostSetup.stopListening(this)
        super.onStop()
    }

    /** Fills the form from a link, or picks the section that matches what is already set up. */
    private fun openingSection(): Section {
        val passCode = intent.getStringExtra(EXTRA_PASS)
        val address = intent.getStringExtra(EXTRA_ADDRESS)
        return when {
            passCode != null -> {
                fromLink = true
                findViewById<EditText>(R.id.pass_code).setText(passCode)
                Section.PASS
            }
            address != null -> {
                fromLink = true
                findViewById<EditText>(R.id.server_address).setText(address)
                findViewById<EditText>(R.id.server_code).setText(intent.getStringExtra(EXTRA_CODE))
                Section.SERVER
            }
            store.hasPendingAnonCode() -> Section.WAITING
            store.hasRelay() && !intent.getBooleanExtra(EXTRA_CHOOSE, false) -> Section.READY
            else -> Section.CHOOSE
        }
    }

    private fun setUpButtons() {
        onTap(R.id.buy) { buy() }
        onTap(R.id.buy_monthly) { buy() }
        onTap(R.id.own_server) { show(Section.SERVER) }
        onTap(R.id.have_code) { show(Section.PASS) }
        if (BuildConfig.PLAY_STORE) hideBuying()

        val passField = findViewById<EditText>(R.id.pass_code)
        onTap(R.id.paste_pass) { passField.setText(clipboardText()) }
        onTap(R.id.use_pass) { usePass() }
        passField.onDone { usePass() }

        val codeField = findViewById<EditText>(R.id.server_code)
        onTap(R.id.paste_server) { codeField.setText(clipboardText()) }
        onTap(R.id.use_server) { useServer() }
        codeField.onDone { useServer() }

        onTap(R.id.check_payment) { BoostSetup.checkPurchase(this, quiet = false) }
        onTap(R.id.open_payment) { openPayment() }
        onTap(R.id.copy_pending) { copy(findViewById<TextView>(R.id.pending_code).text) }
        onTap(R.id.forget_purchase) { confirmForget() }

        PREVIOUS_BUTTONS.forEach { onTap(it) { BoostSetup.usePrevious(this) } }
        onTap(R.id.copy_ready) { copy(findViewById<TextView>(R.id.ready_code).text) }
        onTap(R.id.use_different) { show(Section.CHOOSE) }
        onTap(R.id.remove_boost) { confirmRemove() }
    }

    /** Google Play doesn't allow its apps to sell through, or point to, another checkout. */
    private fun hideBuying() {
        listOf(R.id.buy, R.id.buy_monthly, R.id.pass_terms, R.id.open_payment).forEach { findViewById<View>(it).show(false) }
        findViewById<Button>(R.id.have_code).apply {
            setText(R.string.use_pass_code)
            setBackgroundResource(R.drawable.button_main)
            setTextColor(getColor(R.color.sky_on_accent))
            (layoutParams as ViewGroup.MarginLayoutParams).topMargin = dp(24)
        }
        // The main button goes first.
        val choices = findViewById<ViewGroup>(R.id.section_choose)
        val haveCode = findViewById<View>(R.id.have_code)
        choices.removeView(haveCode)
        choices.addView(haveCode, choices.indexOfChild(findViewById(R.id.own_server)))
    }

    private fun show(next: Section) {
        if (this::section.isInitialized && next != section) BoostSetup.reset()
        section = next
        setPageTitle(next.title)
        Section.entries.forEach { findViewById<View>(it.view).show(it == next) }
        when (next) {
            Section.WAITING -> showSecret(R.id.pending_code) { store.getPendingAnonCode() }
            Section.READY -> showReady()
            Section.SERVER -> findViewById<TextView>(R.id.replaces).setTextOrHide(
                savedServerName(this)?.let {
                    getString(if (store.canComeBack()) R.string.keeps_server else R.string.replaces_server, it)
                },
            )
            Section.CHOOSE, Section.PASS -> Unit
        }
        val switchBack = previousServerName(this)?.let { getString(R.string.use_previous, it) }
        PREVIOUS_BUTTONS.forEach { findViewById<Button>(it).setTextOrHide(switchBack) }
        render(BoostSetup.state)
    }

    private fun showReady() {
        val address = store.relayAddress().orEmpty()
        findViewById<ValueView>(R.id.ready_server).set(
            savedServerName(this).orEmpty(),
            AppPrefs(this).passTimeLeft(this).orEmpty(),
        )
        val pass = findViewById<View>(R.id.ready_pass)
        pass.show(false)
        if (isSkyMuxServer(address)) {
            showSecret(R.id.ready_code) {
                store.loadConfig()?.authToken?.let(PassCode::parse)?.also { runOnUiThread { pass.show(true) } }
            }
        }
    }

    /** Decrypting asks the phone's Keystore, which can be slow. */
    private fun showSecret(id: Int, load: () -> String?) = Background.execute {
        val text = try {
            load()
        } catch (e: java.security.GeneralSecurityException) {
            AppLogBuffer.log("BOOST", "Saved code can't be read: ${e.javaClass.simpleName}")
            null
        }
        runOnUiThread { findViewById<TextView>(id).text = text.orEmpty() }
    }

    private fun render(state: BoostSetup.State) {
        if (state == BoostSetup.State.Done) {
            BoostSetup.reset()
            startActivity(Components.turnOn(this))
            finish()
            return
        }
        val working = state == BoostSetup.State.Working
        button(R.id.use_pass, R.string.turn_on_boost, working)
        button(R.id.use_server, R.string.connect_server, working)
        button(R.id.check_payment, R.string.check_now, working)

        val message = findViewById<TextView>(R.id.message)
        val failed = state is BoostSetup.State.Failed
        message.setBackgroundResource(if (failed) R.drawable.message_failed else R.drawable.message)
        message.compoundDrawableTintList = getColorStateList(if (failed) R.color.sky_danger else R.color.sky_caution)
        message.setTextOrHide(
            when {
                state is BoostSetup.State.Failed -> getString(state.message, state.detail)
                fromLink && section == Section.SERVER -> getString(R.string.link_warning)
                fromLink && section == Section.PASS -> getString(R.string.link_pass_warning)
                else -> null
            },
        )
    }

    private fun button(id: Int, idleText: Int, working: Boolean) {
        val button = findViewById<Button>(id)
        button.setText(if (working) R.string.checking else idleText)
    }

    private fun usePass() = BoostSetup.usePass(this, findViewById<EditText>(R.id.pass_code).text.toString())

    private fun useServer() = BoostSetup.useServer(
        this,
        findViewById<EditText>(R.id.server_address).text.toString(),
        findViewById<EditText>(R.id.server_code).text.toString(),
    )

    private fun buy() = Background.execute {
        // Made before the browser opens, so the pass can switch on when the person comes back.
        store.getOrCreatePendingAnonCode()
        runOnUiThread {
            show(Section.WAITING)
            openPayment()
        }
    }

    private fun openPayment() = Background.execute {
        val code = store.getPendingAnonCode() ?: return@execute
        // The part after # stays on the phone and never reaches a server log.
        runOnUiThread {
            checkOnReturn = true
            openWeb("https://${SkyMuxServer.HOST}/pricing#code=${Uri.encode(code)}")
        }
    }

    private fun confirmForget() = confirm(R.string.forget_purchase_title, R.string.forget_purchase_text, R.string.forget) {
        store.clearPendingAnonCode()
        show(Section.CHOOSE)
    }

    private fun confirmRemove() = confirm(R.string.remove_boost_title, R.string.remove_boost_text, R.string.remove) {
        val wasBoosting = VpnState.isOn && store.getMode() == CredentialStore.MODE_RELAY
        store.clearRelay()
        AppPrefs(this).passEndsAt = 0
        // Carry on without Boost instead of leaving the engine on a server that was just removed.
        if (wasBoosting) FlightAssist.start(this)
        finish()
    }

    /** Back steps out of a form first, then leaves. */
    override fun goBack() {
        val startedHere = section == openingSectionWithoutLink()
        if (section == Section.CHOOSE || startedHere || fromLink) finish() else show(Section.CHOOSE)
    }

    private fun openingSectionWithoutLink(): Section = when {
        store.hasPendingAnonCode() -> Section.WAITING
        store.hasRelay() -> Section.READY
        else -> Section.CHOOSE
    }

    /** From Android 13 the system calls this callback; older versions call [onBackPressed]. */
    private fun handleSystemBack() {
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.TIRAMISU) return
        onBackInvokedDispatcher.registerOnBackInvokedCallback(OnBackInvokedDispatcher.PRIORITY_DEFAULT) { goBack() }
    }

    @Deprecated("Deprecated in Java")
    override fun onBackPressed() = goBack()

    private fun EditText.onDone(action: () -> Unit) = setOnEditorActionListener { _, id, _ ->
        (id == EditorInfo.IME_ACTION_DONE).also { if (it) action() }
    }

    companion object {
        /** The same button, in the two sections where someone picks a server. */
        private val PREVIOUS_BUTTONS = listOf(R.id.choose_previous, R.id.ready_previous)
        private const val KEY_SECTION = "section"
        private const val KEY_FROM_LINK = "from_link"
        private const val EXTRA_PASS = "pass"
        private const val EXTRA_ADDRESS = "address"
        private const val EXTRA_CODE = "code"
        private const val EXTRA_CHOOSE = "choose"
        private const val EXTRA_BROKEN = "broken"

        internal fun fromLink(context: Context, link: SetupLink): Intent = Intent(context, BoostActivity::class.java).apply {
            when (link) {
                is SetupLink.Pass -> putExtra(EXTRA_PASS, link.code)
                is SetupLink.Server -> putExtra(EXTRA_ADDRESS, link.address).putExtra(EXTRA_CODE, link.code)
            }
        }

        /** Opens the choices, even when an ended pass is still saved. */
        fun choose(activity: Activity, broken: Boolean = false): Intent =
            Intent(activity, BoostActivity::class.java).putExtra(EXTRA_CHOOSE, true).putExtra(EXTRA_BROKEN, broken)
    }
}
