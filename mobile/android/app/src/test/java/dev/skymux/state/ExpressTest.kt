package dev.skymux.state

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test

class ExpressTest {
    @Test
    fun findsTheLinkInSharedText() {
        assertEquals("https://example.com/a?b=1", Express.linkIn("A headline\nhttps://example.com/a?b=1"))
        assertEquals("https://example.com/a", Express.linkIn("Read this (https://example.com/a)."))
        assertNull(Express.linkIn("no link, only example.com"))
        assertNull(Express.linkIn("ftp://example.com javascript:alert(1)"))
        assertNull(Express.linkIn(null))
    }

    @Test
    fun theWholeLinkSurvivesAsOneValue() {
        assertEquals("http://127.0.0.1:8080/", Express.address(null))
        assertEquals(
            "http://127.0.0.1:8080/page?url=https%3A%2F%2Fexample.com%2Fa%3Fb%3D1%26c%3Dx%2By%23z",
            Express.address("https://example.com/a?b=1&c=x+y#z"),
        )
    }

    @Test
    fun onlyAServerThatSaysSoAllowsExpress() {
        assertEquals(true, Express.parseHealth("""{"ok":true,"express_pages":true}"""))
        assertEquals("an older server", false, Express.parseHealth("""{"ok":true}"""))
        assertNull("a sign-in page", Express.parseHealth("<html>Welcome aboard</html>"))
    }
}
