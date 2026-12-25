package dev.skymux.state

import dev.skymux.screens.show
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class ReadAheadTest {
    private val home = "https://news.example/"

    /** Stands in for the browser, on a page with the links in [links]. */
    private class FakeBrowser : ReadAhead.Browser {
        lateinit var readAhead: ReadAhead
        var links: List<String>? = emptyList()
        var words = emptyList<String>()
        val asked = mutableListOf<List<String>>()
        val ended = mutableListOf<String>()
        val loaded = mutableListOf<String>()
        var searches = 0
        var stopped = 0
        var opened = 0
        var bytes = 0L

        override fun findLinks() {
            searches++
            readAhead.links(links?.let { ReadAhead.Found(it, words) })
        }

        override fun loadWords(urls: List<String>) {
            asked += urls
        }

        override fun stopWords(urls: List<String>) {
            ended += urls
        }

        override fun load(url: String) {
            loaded += url
        }

        override fun stopLoading() {
            stopped++
        }

        override fun count(loaded: Int, opened: Int, bytes: Long) {
            this.opened += opened
            this.bytes += bytes
        }
    }

    private val browser = FakeBrowser()
    private val readAhead = ReadAhead(browser).also { browser.readAhead = it }
    private var now = 0L
    private var received = 0L

    private var isSlow = false

    private fun tick(bytes: Long = 0, times: Int = 1) = repeat(times) {
        now += ReadAhead.TICK_MS
        received += bytes
        readAhead.tick(now, received, isSlow)
    }

    private fun arrive(url: String, vararg links: String) {
        browser.links = links.toList()
        readAhead.arrived(url)
        tick(times = 2)
    }

    @Test
    fun loadsOnePageOnceTheConnectionIsQuiet() {
        browser.links = listOf("${home}a", "${home}b")
        readAhead.arrived(home)
        tick(bytes = 50_000, times = 5)
        assertEquals("the page on show is still using the connection", 0, browser.searches)
        tick()
        assertEquals(listOf("${home}a"), browser.loaded)
        tick(bytes = 20_000, times = 3)
        tick(times = 100)
        readAhead.scrolled()
        tick(times = 5)
        assertEquals("one page for each page read", 1, browser.loaded.size)
        assertEquals(60_000, browser.bytes)
        assertEquals("a finished page stays ready", 0, browser.stopped)
    }

    @Test
    fun aReadyPageOpensOnce() {
        arrive(home, "${home}a")
        assertFalse(readAhead.open("${home}b"))
        assertTrue(readAhead.open("${home}a"))
        assertFalse(readAhead.open("${home}a"))
        assertEquals(1, browser.opened)
        arrive("${home}a", home, "${home}a#comments", "${home}c")
        assertEquals("pages already read are skipped", "${home}c", browser.loaded.last())
    }

    @Test
    fun waitsWhileThePageLoadsAndLooksAgainAfterScrolling() {
        browser.links = null
        readAhead.arrived(home)
        tick(times = 4)
        assertEquals(3, browser.searches)
        browser.links = emptyList()
        tick(times = 4)
        assertEquals("a page without links is searched once", 4, browser.searches)
        browser.links = listOf("${home}a")
        readAhead.scrolled()
        tick()
        assertEquals(listOf("${home}a"), browser.loaded)
    }

    @Test
    fun neverStartsWhileSkyMuxIsOff() {
        browser.links = listOf("${home}a")
        readAhead.arrived(home)
        repeat(5) { readAhead.tick(now, null) }
        assertEquals(0, browser.searches)
    }

    @Test
    fun givesUpOnPagesThatAreHugeOrSilent() {
        arrive(home, "${home}a")
        tick(bytes = 3_000_000, times = 3)
        assertEquals(1, browser.stopped)
        assertFalse(readAhead.open("${home}a"))
        arrive("${home}x", "${home}b")
        tick(times = 8)
        assertEquals("nothing arrived for 10 seconds", 2, browser.stopped)
    }

    @Test
    fun stopsGuessingOnASiteAfterFourMisses() {
        repeat(4) { arrive("$home$it", "${home}next$it") }
        arrive("${home}z", "${home}y")
        assertEquals(4, browser.loaded.size)
        arrive("https://other.example/", "https://other.example/a")
        assertEquals("other sites still work", 5, browser.loaded.size)
    }

    @Test
    fun aRightGuessIsNeverAMiss() {
        repeat(5) { arrive("$home$it", "$home${it + 1}") }
        assertEquals(5, browser.loaded.size)
    }

    private fun offer(count: Int, prefix: String = "w") {
        isSlow = true
        browser.words = List(count) { "$home$prefix$it" }
    }

    private fun wordsCome(isRefused: Boolean = false) = browser.asked.last().forEach { readAhead.wordsCame(it, isRefused) }

    @Test
    fun loadsTheWordsOfSeveralPagesAndThenTheBestGuess() {
        offer(15)
        browser.words += listOf("https://evil.example/", home, "${home}w1#part")
        arrive(home, "${home}w0")
        assertEquals("twelve at once", List(12) { "${home}w$it" }, browser.asked.single())
        tick(bytes = 50_000, times = 2)
        assertEquals("the guess waits", 0, browser.loaded.size)
        wordsCome()
        tick(times = 2)
        assertEquals(3, browser.asked[1].size)
        wordsCome()
        tick(times = 3)
        assertEquals(listOf("${home}w0"), browser.loaded)
        assertEquals(100_000, browser.bytes)
        offer(20, "more")
        tick(bytes = 50_000)
        tick(times = 3) // The guess is done.
        readAhead.scrolled()
        tick()
        assertEquals("a WebView keeps 20", 5, browser.asked[2].size)
        assertEquals("nothing was ended", 0, browser.ended.size)
    }

    @Test
    fun wordsOnlyWhereTheyShowFirst() {
        offer(3)
        isSlow = false
        arrive(home, "${home}a")
        assertEquals(0, browser.asked.size)
        assertEquals(1, browser.loaded.size)
    }

    @Test
    fun wordsEndWithThePageOrWithTheWifi() {
        offer(3)
        arrive(home)
        readAhead.wordsCame("${home}w0", false)
        readAhead.arrived("${home}w1")
        assertEquals("not the one that was tapped", listOf("${home}w2"), browser.ended)
        assertEquals(1, browser.opened)
        browser.words = listOf("${home}x")
        tick(times = 2)
        readAhead.tick(now, null, true)
        assertEquals("${home}x", browser.ended.last())
    }

    @Test
    fun wordsHaveALimit() {
        offer(3)
        arrive(home)
        tick(bytes = 1_600_000, times = 2)
        assertEquals(3, browser.ended.size)
        offer(3, "more")
        readAhead.scrolled()
        tick(times = 3)
        assertEquals("the limit is for the whole page", 1, browser.asked.size)
        arrive("${home}next")
        assertEquals(2, browser.asked.size)
    }

    @Test
    fun wordsDoNotWaitForPagesThatNeverGoQuiet() {
        offer(3)
        browser.links = listOf("${home}a")
        readAhead.arrived(home)
        tick(bytes = 50_000, times = 4)
        assertEquals(0, browser.asked.size)
        tick(bytes = 50_000)
        assertEquals(1, browser.asked.size)
        wordsCome()
        tick(bytes = 50_000, times = 10)
        assertEquals("a whole page does wait", 0, browser.loaded.size)
    }

    @Test
    fun aSilentSiteDoesNotHoldUpTheGuess() {
        offer(3)
        arrive(home, "${home}a")
        tick(times = 9)
        assertEquals(1, browser.loaded.size)
        assertEquals("they may still come", 0, browser.ended.size)
    }

    @Test
    fun stopsWordsWhereTheSiteRefusesOrNobodyOpensThem() {
        offer(2)
        arrive(home)
        wordsCome(isRefused = true)
        readAhead.arrived("${home}w0")
        browser.words = listOf("${home}z")
        tick(times = 3)
        assertEquals("refused twice", 1, browser.asked.size)
        for (i in 0..4) {
            browser.words = listOf("https://b.example/w$i")
            readAhead.arrived("https://b.example/$i")
            tick(times = 2)
        }
        assertEquals("four pages in a row without a right one", 5, browser.asked.size)
    }

    @Test
    fun leavesSitesAloneThatSwapPagesThemselves() {
        arrive(home, "${home}a")
        readAhead.addressChanged("$home?tab=2#top")
        assertEquals(0, browser.stopped)
        readAhead.addressChanged("${home}b")
        assertEquals(1, browser.stopped)
        arrive("${home}c", "${home}d")
        assertEquals(1, browser.loaded.size)
    }

    @Test
    fun checksWhatThePageAnswers() {
        assertTrue(ReadAhead.isSafe("https://news.example/a?b=1", home))
        for (url in listOf(
            "http://news.example/a", "https://news.example:8443/a", "https://evil.example/",
            "https://news.example@evil.example/", "https://me@news.example/", "javascript:alert(1)", "", "https://a b/",
        )) assertFalse(url, ReadAhead.isSafe(url, home))
        val found = ReadAhead.parse("""{"next":["https://a.example/"],"words":["https://b.example/"]}""")!!
        assertEquals(listOf("https://a.example/"), found.next)
        assertEquals(listOf("https://b.example/"), found.words)
        assertNull(ReadAhead.parse("null"))
        for (odd in listOf("{}", "[]", "1", """{"next":1}""")) assertEquals(odd, 0, ReadAhead.parse(odd)!!.run { next.size + words.size })
    }

    @Test
    fun understandsWhatPeopleType() {
        assertNull(WebAddress.parse("  "))
        assertEquals("https://example.com", WebAddress.parse(" example.com "))
        assertEquals("https://example.com/a?b=c d".replace(" ", "+"), WebAddress.parse("http://example.com/a?b=c+d"))
        assertEquals("https://example.com:8443/", WebAddress.parse("HTTPS://example.com:8443/"))
        assertEquals("https://192.168.1.1/login", WebAddress.parse("192.168.1.1/login"))
        for (text in listOf("weather in tokyo", "3.14", "javascript:alert(1)", "file:///etc/hosts", "what is example.com?")) {
            assertTrue(text, WebAddress.parse(text)!!.startsWith("https://duckduckgo.com/?q="))
        }
        assertEquals("https://duckduckgo.com/?q=caf%C3%A9+%26+bar", WebAddress.parse("café & bar"))
    }
}
