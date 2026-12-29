package dev.skymux.state

import android.view.MotionEvent.ACTION_DOWN
import android.view.MotionEvent.ACTION_MOVE
import android.view.MotionEvent.ACTION_UP
import org.junit.Assert.assertEquals
import org.junit.Test

class BounceFilterTest {
    private val filter = BounceFilter()

    private fun touch(from: Long, until: Long) =
        listOf(filter.ignores(ACTION_DOWN, from), filter.ignores(ACTION_MOVE, from), filter.ignores(ACTION_UP, until))

    @Test
    fun `leaves out a whole touch that follows too soon`() {
        val taken = List(3) { false }
        val leftOut = List(3) { true }
        assertEquals(taken, touch(from = 1_000, until = 1_080))
        assertEquals(leftOut, touch(from = 1_110, until = 1_140))
        assertEquals("a finger that keeps bouncing", leftOut, touch(from = 1_170, until = 1_190))
        assertEquals("a quick second tap", taken, touch(from = 1_300, until = 1_340))
    }
}
