package dev.skymux.state

import dev.skymux.R
import org.junit.Assert.assertEquals
import org.junit.Test

class RefusedCodeTest {
    @Test
    fun `each reason the server gives has its own message`() {
        val used = """{"ok":false,"error":"This pairing code was already used; get a new one","reason":"used"}"""
        assertEquals(R.string.error_code_used, refusedCodeText(used))
        assertEquals(R.string.error_code_unknown, refusedCodeText("""{"reason":"unknown"}"""))
        assertEquals(R.string.error_code_expired, refusedCodeText("""{"reason":"expired"}"""))
        assertEquals(R.string.error_code_cancelled, refusedCodeText("""{"reason":"cancelled"}"""))
    }

    @Test
    fun `an answer that is not from SkyMux gets the general message`() {
        assertEquals(R.string.error_code_rejected, refusedCodeText("<html>Sign in</html>"))
        assertEquals(R.string.error_code_rejected, refusedCodeText(""))
    }
}
