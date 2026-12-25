package dev.skymux.state

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test

class SavedPagesTest {
    @Test
    fun readsTheEnginesList() {
        val pages = SavedPage.parse(
            """[{"url":"https://www.example.com/a?b=1","title":"A story","kind":"picked","saved_at":1700000000,"bytes":270000},
                {"url":"https://example.org/","title":" ","kind":"linked","saved_at":1,"bytes":1}]""",
        )!!
        assertEquals(SavedPage("https://www.example.com/a?b=1", "A story", 1_700_000_000_000, 270_000), pages[0])
        assertEquals("example.com", pages[0].site)
        assertEquals("a page without a title is still recognizable", "https://example.org/", pages[1].title)
        assertEquals(listOf(false, true), pages.map { it.isPacked })
        assertEquals(emptyList<SavedPage>(), SavedPage.parse("[]"))
        assertNull(SavedPage.parse(null))
    }

    @Test
    fun knowsWhichPagesNobodyChecked() {
        val pages = SavedPage.parse(
            """[{"url":"https://a.b/","title":"A","kind":"picked","saved_at":1,"is_unchecked":true,"bytes":1},
                {"url":"https://c.d/","title":"C","kind":"picked","saved_at":1,"is_unchecked":false,"bytes":1}]""",
        )!!
        assertEquals(listOf(true, false), pages.map { it.isUnchecked })
        assertEquals(ReceivedPages(3, 1, 0), ReceivedPages.parse("""{"added":3,"had":1,"left_out":0}"""))
        assertNull("a file without pages", ReceivedPages.parse(null))
    }

    @Test
    fun everyResultIsExplained() {
        assertNull(SaveProblem.of(0))
        for (code in 1..8) assertEquals(code, SaveProblem.of(code)?.code)
        assertEquals(SaveProblem.OTHER, SaveProblem.of(-3))
        assertEquals("a code from a newer engine", SaveProblem.OTHER, SaveProblem.of(99))
    }

    @Test
    fun readsWhatSkyMuxPacks() {
        val list = PackList.parse(
            """{"is_on":false,"links":true,"sites":false,"mobile_data":false,"kept_on_mobile_data":true,"packed_at":1700000000,"problem":null,
                "bytes":5,"packed":2,"arrived":[{"url":"https://c.d/","title":"News"}],
                "later":[{"url":"https://a.b/","problem":"Gone","is_kept":true,"added_at":1,"tries":0,"next_try_at":0}]}""",
        )!!
        assertEquals(PackChoices(links = true, keptOnMobileData = true), list.choices)
        assertEquals(listOf(LaterPage("https://a.b/", "Gone", isKept = true)), list.later)
        assertEquals(listOf(ArrivedPage("https://c.d/", "News")), list.arrived)
        assertEquals(1_700_000_000_000, list.packedAtMs)
        assertNull(list.problem)
        assertEquals("a page that was given up needs no job", false, list.hasWork)
        assertEquals(true, list.copy(later = listOf(LaterPage("https://a.b/", null))).hasWork)
        assertNull(PackList.parse(null))
    }

    @Test
    fun choicesUseTheNamesInTheHeader() {
        val sent = org.json.JSONObject(PackChoices(isOn = true, sites = true).toJson()).getJSONObject("choices")
        assertEquals(setOf("is_on", "links", "sites", "mobile_data", "kept_on_mobile_data"), sent.keys().asSequence().toSet())
        assertEquals(true, sent.getBoolean("sites"))
    }
}
