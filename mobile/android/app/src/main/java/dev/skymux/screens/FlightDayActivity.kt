package dev.skymux.screens

import android.app.AlertDialog
import android.app.NotificationManager
import android.content.Intent
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.text.Editable
import android.text.TextWatcher
import android.text.format.DateFormat
import android.text.format.DateUtils
import android.view.View
import android.widget.Button
import android.widget.EditText
import android.widget.TextView
import dev.skymux.R
import dev.skymux.background.FlightAssist
import dev.skymux.background.FlightTest
import dev.skymux.background.PackJobs
import dev.skymux.flight.AirlineWifi
import dev.skymux.flight.FlightMemory
import dev.skymux.flight.FlightMode
import dev.skymux.flight.FlightSearch
import dev.skymux.state.AppPrefs
import dev.skymux.state.CredentialStore
import dev.skymux.state.FlightDay
import dev.skymux.state.FlightFacts
import dev.skymux.state.FlightTask
import dev.skymux.state.SavedPages
import java.time.YearMonth
import java.time.format.DateTimeFormatter
import java.util.Locale
import java.util.concurrent.TimeUnit

/** Everything to do before a flight: what Wi-Fi to expect, pages to read offline, and a test of SkyMux. */
class FlightDayActivity : Page() {
    private val main = Handler(Looper.getMainLooper())
    private val poll = Runnable { SavedPages.load(this) }
    private val day by lazy { FlightDay(this) }
    private val prefs by lazy { AppPrefs(this) }

    /** When "Pack" was tapped, until a round of packing has ended since. */
    private var packingSince = 0L

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        setPage(R.layout.activity_flight_day, R.string.flight_day)
        packingSince = savedInstanceState?.getLong(KEY_PACKING) ?: 0L
        if (savedInstanceState == null) FlightTest.forgetResult()
        findViewById<EditText>(R.id.flight).apply {
            setText(day.flight)
            addTextChangedListener(object : TextWatcher {
                override fun afterTextChanged(typed: Editable) {
                    day.flight = typed.toString()
                    showWifi()
                }

                override fun beforeTextChanged(s: CharSequence?, start: Int, count: Int, after: Int) = Unit
                override fun onTextChanged(s: CharSequence?, start: Int, before: Int, count: Int) = Unit
            })
        }
        showWifi()
    }

    override fun onSaveInstanceState(outState: Bundle) {
        super.onSaveInstanceState(outState)
        outState.putLong(KEY_PACKING, packingSince)
    }

    override fun onStart() {
        super.onStart()
        SavedPages.listen(this) { render() }
        FlightTest.listen(this) {
            render()
            // Asked here because SkyMux has just shown that it works, and it asks in the cabin next.
            if (it is FlightTest.State.Works) FlightAssist.askForNotifications(this)
        }
        SavedPages.load(this)
    }

    override fun onStop() {
        SavedPages.stopListening(this)
        FlightTest.stopListening(this)
        main.removeCallbacks(poll)
        super.onStop()
    }

    // --- What Wi-Fi to expect ---

    private fun showWifi() {
        val search = FlightSearch.of(day.flight)
        findViewById<View>(R.id.flight_help).show(search == null)
        findViewById<View>(R.id.wifi).show(search != null)
        if (search == null) return
        val airline = search.airline
        val title = airline?.let { getString(R.string.flight_wifi_title, it.name, getString(it.kind.title)) }
        findViewById<TextView>(R.id.wifi_title).setTextOrHide(title ?: getString(R.string.wifi_unknown))
        findViewById<TextView>(R.id.wifi_price).setTextOrHide(
            if (airline == null) getString(R.string.wifi_unknown_text)
            else airline.price?.let { getString(it.text, airline.program) },
        )
        findViewById<TextView>(R.id.wifi_note).setTextOrHide(airline?.let { getString(it.note) })
        findViewById<TextView>(R.id.wifi_advice).setTextOrHide(airline?.let { getString(it.kind.advice) })
        findViewById<TextView>(R.id.wifi_small).setTextOrHide(
            listOfNotNull(
                airline?.let(::checked),
                if (search.hasNumber) getString(R.string.wifi_partner) else null,
            ).joinToString(" "),
        )
        findViewById<Button>(R.id.wifi_source).apply {
            setTextOrHide(airline?.let { getString(R.string.wifi_source, it.sourceSite) })
            setOnClickListener { airline?.let { openWeb(it.source) } }
        }
    }

    private fun checked(airline: AirlineWifi): String {
        val locale = Locale.getDefault()
        val month = DateTimeFormatter.ofPattern(DateFormat.getBestDateTimePattern(locale, "MMMMyyyy"), locale)
        val text = if (airline.isOld(YearMonth.now())) R.string.wifi_checked_old else R.string.wifi_checked
        return getString(text, month.format(airline.checked))
    }

    // --- What is left to do ---

    private fun render() {
        val now = System.currentTimeMillis()
        val facts = FlightFacts(
            testedAtMs = day.testedAtMs,
            hasBoost = CredentialStore(this).hasRelay(),
            passEndsAtMs = TimeUnit.SECONDS.toMillis(prefs.passEndsAt),
            pages = SavedPages.pages.orEmpty(),
            pack = SavedPages.packList,
            canAskInCabin = FlightMemory.mode(this) != FlightMode.ASK || mayNotify(),
        )
        val left = facts.left(now)
        // Until the pages have been read, "Nothing saved yet" would be a guess.
        val isKnown = SavedPages.pages != null
        findViewById<TextView>(R.id.verdict).setTextOrHide(
            when {
                !isKnown -> null
                left.isEmpty() -> getString(R.string.flight_ready)
                else -> resources.getQuantityString(R.plurals.flight_left, left.size, left.size)
            },
        )
        findViewById<View>(R.id.tasks).show(isKnown)
        showTest(FlightTask.TEST in left)
        showPages(facts, FlightTask.PAGES in left, now)
        showPass(facts, FlightTask.PASS in left)
        showCabin(FlightTask.CABIN in left)
    }

    private fun showTest(isLeft: Boolean) {
        val state = FlightTest.state
        val summary = when {
            state == FlightTest.State.Testing -> getString(R.string.flight_checking)
            state is FlightTest.State.Failed ->
                state.why?.let { getString(R.string.flight_check_failed, getString(it.title)) }
                    ?: getString(R.string.flight_check_no_answer)
            isLeft -> getString(R.string.flight_check_never)
            else -> getString(
                if (day.testedWithBoost) R.string.flight_check_boost else R.string.flight_check_direct,
                ago(day.testedAtMs),
            )
        }
        val action = when {
            isLeft || state is FlightTest.State.Failed -> R.string.flight_check_action
            else -> null
        }
        val isTesting = state == FlightTest.State.Testing
        showRow(R.id.test_row, R.id.test_action, R.id.test_done, summary, action, isTesting, ::test)
    }

    private fun showPages(facts: FlightFacts, isLeft: Boolean, now: Long) {
        val updatedAt = facts.pagesUpdatedAtMs
        val packedAt = facts.pack?.packedAtMs ?: 0L
        if (packingSince > 0 && packedAt >= packingSince) packingSince = 0L
        val isWaiting = packingSince > 0 && now - packingSince < LONGEST_WAIT_MS
        main.removeCallbacks(poll)
        if (isWaiting) main.postDelayed(poll, POLL_MS)
        val count = facts.pages.size
        val canPack = facts.hasBoost && updatedAt != null && isLeft
        showRow(
            R.id.pages_row, R.id.pages_action, R.id.pages_done,
            when {
                isWaiting -> getString(R.string.flight_pages_waiting)
                facts.pack?.problem != null && isLeft -> getString(R.string.pack_stopped, facts.pack.problem)
                updatedAt != null ->
                    resources.getQuantityString(R.plurals.flight_pages_count, count, count, ago(updatedAt))
                facts.hasBoost -> getString(R.string.flight_pages_none)
                else -> getString(R.string.flight_pages_need_boost)
            },
            when {
                canPack -> R.string.flight_pages_pack
                updatedAt != null -> null
                facts.hasBoost -> R.string.flight_pages_add
                else -> R.string.get_boost
            },
            isBusy = isWaiting,
        ) {
            when {
                canPack -> pack()
                facts.hasBoost || updatedAt != null -> open(SavedPagesActivity::class.java)
                else -> open(BoostActivity::class.java)
            }
        }
    }

    private fun showPass(facts: FlightFacts, hasEnded: Boolean) {
        val timeLeft = prefs.passTimeLeft(this).takeIf { facts.hasBoost }
        findViewById<View>(R.id.pass_row).show(timeLeft != null)
        if (timeLeft == null) return
        showRow(
            R.id.pass_row, R.id.pass_action, R.id.pass_done,
            if (hasEnded) timeLeft else getString(R.string.flight_pass_left, timeLeft),
            if (hasEnded) R.string.flight_pass_renew else null,
        ) { startActivity(BoostActivity.choose(this)) }
    }

    private fun showCabin(isBlocked: Boolean) = showRow(
        R.id.cabin_row, R.id.cabin_action, R.id.cabin_done,
        getString(
            when {
                isBlocked -> R.string.notifications_blocked
                FlightMemory.mode(this) == FlightMode.ASK -> R.string.flights_ask_text
                FlightMemory.mode(this) == FlightMode.AUTO -> R.string.flights_auto_text
                else -> R.string.flight_cabin_off
            },
        ),
        if (isBlocked) R.string.flight_cabin_allow else null,
    ) { if (isBlocked) allowNotifications() else open(SettingsActivity::class.java) }

    /** [action] is null for something that is done. */
    private fun showRow(
        rowId: Int,
        actionId: Int,
        doneId: Int,
        summary: String,
        action: Int?,
        isBusy: Boolean = false,
        onTap: () -> Unit,
    ) {
        val row = findViewById<RowView>(rowId)
        if (row.summary?.toString() != summary) row.summary = summary
        findViewById<TextView>(actionId).setTextOrHide(if (action == null || isBusy) null else getString(action))
        findViewById<View>(doneId).show(action == null && !isBusy)
        row.setOnClickListener { onTap() }
        row.isClickable = !isBusy
    }

    // --- Doing it ---

    private fun test() {
        if (ConsentActivity.isNeeded(this)) {
            @Suppress("DEPRECATION") // The replacement needs AndroidX.
            startActivityForResult(Intent(this, ConsentActivity::class.java), REQUEST_CONSENT)
        } else {
            FlightTest.start(this)
        }
    }

    @Deprecated("Deprecated in Java")
    override fun onActivityResult(requestCode: Int, resultCode: Int, data: Intent?) {
        if (requestCode == REQUEST_CONSENT && resultCode == RESULT_OK) FlightTest.start(this)
    }

    private fun pack() {
        val choices = SavedPages.packList?.choices ?: return
        if (choices.isOn) return packNow()
        // The server reads the pages it packs, so this is never turned on without asking.
        AlertDialog.Builder(this)
            .setTitle(R.string.flight_pack_ask)
            .setMessage(R.string.pack_text)
            .setNegativeButton(R.string.cancel, null)
            .setPositiveButton(R.string.flight_pack_accept) { _, _ ->
                SavedPages.choose(this, choices.copy(isOn = true)) { packNow() }
            }
            .show()
    }

    private fun packNow() {
        packingSince = System.currentTimeMillis()
        SavedPages.packSoon(this) { PackJobs.arrange(this, it, soon = true) }
        render()
    }

    private fun mayNotify() = getSystemService(NotificationManager::class.java).areNotificationsEnabled()

    override fun onRequestPermissionsResult(requestCode: Int, permissions: Array<String>, grantResults: IntArray) =
        render()

    private fun ago(timeMs: Long): CharSequence {
        val now = System.currentTimeMillis()
        if (now - timeMs < DateUtils.MINUTE_IN_MILLIS) return getString(R.string.flight_just_now)
        return DateUtils.getRelativeTimeSpanString(timeMs, now, DateUtils.MINUTE_IN_MILLIS)
    }

    private companion object {
        const val KEY_PACKING = "packing_since"
        const val REQUEST_CONSENT = 1
        const val POLL_MS = 3_000L

        /** After this, the row offers to pack again. */
        val LONGEST_WAIT_MS = TimeUnit.MINUTES.toMillis(10)
    }
}
