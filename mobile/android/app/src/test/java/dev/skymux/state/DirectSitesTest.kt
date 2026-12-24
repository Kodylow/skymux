package dev.skymux.state

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test

class DirectSitesTest {
    @Test
    fun `a name or an address stands for its site`() {
        val example = listOf(
            "example.com", " Example.com ", "www.example.com", "https://www.example.com/jobs?q=a b#top", "example.com:443",
        )
        for (text in example) assertEquals(text, "example.com", DirectSites.siteOf(text))
        assertEquals("xn--mnchen-3ya.de", DirectSites.siteOf("münchen.de"))
    }

    @Test
    fun `anything else is refused, because the engine would refuse it too`() {
        for (text in listOf("", "com", "www.com", "two words", "a..b", "192.0.2.7", "https://")) {
            assertNull(text, DirectSites.siteOf(text))
        }
    }

    @Test
    fun `a site covers its subdomains only`() {
        val sites = listOf("example.com")
        assertEquals("example.com", DirectSites.covering(sites, "a.example.com"))
        assertNull(DirectSites.covering(sites, "notexample.com"))
    }
}
