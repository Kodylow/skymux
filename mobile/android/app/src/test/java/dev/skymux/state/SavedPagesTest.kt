package dev.skymux.state

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test

class SavedPagesTest {
    @Test
    fun readsTheEnginesList() {
        val pages = SavedPage.parse(
            """[{"url":"https://www.example.com/a?b=1","title":"A story","saved_at":1700000000,"bytes":270000},
                {"url":"https://example.org/","title":" ","saved_at":1,"bytes":1}]""",
        )!!
        assertEquals(SavedPage("https://www.example.com/a?b=1", "A story", 1_700_000_000_000, 270_000), pages[0])
        assertEquals("example.com", pages[0].site)
        assertEquals("a page without a title is still recognizable", "https://example.org/", pages[1].title)
        assertEquals(emptyList<SavedPage>(), SavedPage.parse("[]"))
        assertNull(SavedPage.parse(null))
    }

    @Test
    fun everyResultIsExplained() {
        assertNull(SaveProblem.of(0))
        for (code in 1..8) assertEquals(code, SaveProblem.of(code)?.code)
        assertEquals(SaveProblem.OTHER, SaveProblem.of(-3))
        assertEquals("a code from a newer engine", SaveProblem.OTHER, SaveProblem.of(99))
    }
}
