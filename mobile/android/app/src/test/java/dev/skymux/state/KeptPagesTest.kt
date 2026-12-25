package dev.skymux.state

import dev.skymux.state.KeptPages.Request
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class KeptPagesTest {
    @Test
    fun onlyAPlainPageLoadIsRepeated() {
        val page = "https://a.b/story?id=1"
        assertTrue(KeptPages.canRepeat(page, Request(page, "GET")))
        assertTrue(KeptPages.canRepeat("$page#part", Request(page, "GET")))
        assertFalse("a form", KeptPages.canRepeat(page, Request(page, "POST")))
        assertFalse("sent on from somewhere else", KeptPages.canRepeat(page, Request("https://a.b/buy", "GET")))
        assertFalse(KeptPages.canRepeat("http://a.b/", Request("http://a.b/", "GET")))
        assertFalse(KeptPages.canRepeat(page, null))
    }

    @Test
    fun linksOnASavedPageLeadToTheWeb() {
        fun target(path: String) = KeptPages.target("https://saved.invalid$path")
        assertEquals("https://a.b/c?d=e&f=1", target("/page?url=https%3A%2F%2Fa.b%2Fc%3Fd%3De%26f%3D1"))
        assertEquals("https://a.b/s?lang=en&q=caf%C3%A9+1", target("/find?url=https%3A%2F%2Fa.b%2Fs%3Fold%3D1&lang=en&q=caf%C3%A9+1"))
        assertEquals("https://a.b/full", KeptPages.target("https://a.b/full"))
        for (bad in listOf("/", "/page", "/page?url=javascript%3Aalert(1)", "/page?q=https%3A%2F%2Fa.b", "/save?url=https%3A%2F%2Fa.b", "/page?url=%zz")) {
            assertNull(bad, target(bad))
        }
        assertNull(KeptPages.target("intent://a.b"))
    }

    @Test
    fun aCopyNobodyCheckedHasNoFormsThatSend() {
        val json = """{"html":"<!doctype html><form>","saved_at":5,"is_unchecked":true}"""
        val copy = SavedCopy.parse(json)!!
        assertEquals(SavedCopy("<!doctype html><form>", 5_000, true), copy)
        assertTrue(KeptPages.content(copy).substringBefore("<form>").contains("form-action 'none'"))
        assertTrue(KeptPages.content(copy.copy(isUnchecked = false)).contains("form-action https://saved.invalid/"))
        assertNull(SavedCopy.parse(null))
    }

    @Test
    fun keptPagesUseMobileDataOnlyWithTheirOwnPermission() {
        val kept = LaterPage("https://a.b/", null, isKept = true)
        fun list(page: LaterPage, choices: PackChoices) = PackList(choices, listOf(page), emptyList(), 0, null, 0)
        assertTrue(list(kept, PackChoices()).canLoad(isMetered = false))
        assertFalse(list(kept, PackChoices(isOn = true, mobileData = true)).canLoad(isMetered = true))
        assertTrue(list(kept, PackChoices(keptOnMobileData = true)).canLoad(isMetered = true))
        assertFalse(list(kept.copy(isKept = false), PackChoices(keptOnMobileData = true)).canLoad(isMetered = true))
        assertFalse(list(kept, PackChoices(mobileData = true)).canLoadKept(isMetered = true))
        assertFalse("not a kept page", list(kept.copy(isKept = false), PackChoices()).canLoadKept(isMetered = false))
        assertFalse("given up", list(kept.copy(problem = "Gone"), PackChoices()).canLoad(isMetered = false))
    }
}
