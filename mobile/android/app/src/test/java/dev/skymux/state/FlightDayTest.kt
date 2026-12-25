package dev.skymux.state

import java.util.concurrent.TimeUnit
import org.junit.Assert.assertEquals
import org.junit.Test

class FlightDayTest {
    private val now = TimeUnit.DAYS.toMillis(1_000)
    private val ready = FlightFacts(
        testedAtMs = hoursAgo(1),
        hasBoost = true,
        passEndsAtMs = 0,
        saved = listOf(page(savedAtMs = hoursAgo(2))),
        pack = null,
        canAskInCabin = true,
    )

    private fun hoursAgo(hours: Long) = now - TimeUnit.HOURS.toMillis(hours)

    private fun page(savedAtMs: Long) = SavedPage("https://example.com/", "Example", savedAtMs, bytes = 1)

    private fun packed(atMs: Long, isOn: Boolean = true, problem: String? = null) =
        PackList(PackChoices(isOn = isOn), emptyList(), emptyList(), atMs, problem, bytes = 1)

    @Test
    fun nothingIsLeftWhenEverythingIsDone() = assertEquals(emptySet<FlightTask>(), ready.left(now))

    @Test
    fun aNewPhoneHasToBeTestedAndPacked() {
        val new = ready.copy(testedAtMs = 0, saved = emptyList())
        assertEquals(setOf(FlightTask.TEST, FlightTask.PAGES), new.left(now))
    }

    @Test
    fun anOldTestDoesNotCount() = assertEquals(setOf(FlightTask.TEST), ready.copy(testedAtMs = hoursAgo(49)).left(now))

    @Test
    fun aTestFromTheFutureDoesNotCount() =
        assertEquals(setOf(FlightTask.TEST), ready.copy(testedAtMs = hoursAgo(-1)).left(now))

    @Test
    fun oldPagesNeedAnUpdateUnlessPackingLookedAtThem() {
        val old = ready.copy(saved = listOf(page(hoursAgo(1)), page(hoursAgo(30))))
        assertEquals(setOf(FlightTask.PAGES), old.left(now))
        assertEquals(emptySet<FlightTask>(), old.copy(pack = packed(hoursAgo(1))).left(now))
        assertEquals(setOf(FlightTask.PAGES), old.copy(pack = packed(hoursAgo(1), isOn = false)).left(now))
        assertEquals(setOf(FlightTask.PAGES), old.copy(pack = packed(hoursAgo(1), problem = "No space")).left(now))
    }

    @Test
    fun pagesKeptAfterTheyFailedToOpenAreNotPacked() {
        val kept = page(hoursAgo(30)).copy(isKept = true)
        assertEquals(emptySet<FlightTask>(), ready.copy(saved = ready.saved + kept).left(now))
        assertEquals(setOf(FlightTask.PAGES), ready.copy(saved = listOf(kept.copy(savedAtMs = now))).left(now))
    }

    @Test
    fun withoutBoostThereAreNoPagesToPackAndNoPassToRenew() {
        val direct = ready.copy(hasBoost = false, saved = emptyList(), passEndsAtMs = 1)
        assertEquals(emptySet<FlightTask>(), direct.left(now))
    }

    @Test
    fun anEndedPassHasToBeRenewed() {
        assertEquals(setOf(FlightTask.PASS), ready.copy(passEndsAtMs = hoursAgo(1)).left(now))
        assertEquals(emptySet<FlightTask>(), ready.copy(passEndsAtMs = hoursAgo(-1)).left(now))
    }

    @Test
    fun blockedNotificationsAreLeftToAllow() =
        assertEquals(setOf(FlightTask.CABIN), ready.copy(canAskInCabin = false).left(now))
}
