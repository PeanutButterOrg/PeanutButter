package app.peanutbutter.core

import org.junit.Assert.assertEquals
import org.junit.Test
import org.libtorrent4j.Priority

class WindowPrioritiesTest {
    // A season pack: this episode is pieces 10..109 of 200.
    private fun prios(from: Int, head: Int = 0, tail: Int = 0) =
        windowPriorities(total = 200, first = 10, last = 109, from = from, window = 16, headPieces = head, tailPieces = tail)

    @Test
    fun nextPiecesAreTopAndPriorityFallsWithDistance() {
        val p = prios(from = 10)
        assertEquals(Priority.TOP_PRIORITY, p[10])
        assertEquals(Priority.TOP_PRIORITY, p[11])
        assertEquals(Priority.SIX, p[12])
        assertEquals(Priority.FIVE, p[14])
        assertEquals(Priority.DEFAULT, p[10 + 12])
        assertEquals(Priority.IGNORE, p[10 + 16])
    }

    @Test
    fun otherEpisodesAndPiecesBehindTheReaderAreNotDownloaded() {
        val p = prios(from = 50)
        assertEquals(Priority.IGNORE, p[0])
        assertEquals(Priority.IGNORE, p[150])
        assertEquals(Priority.IGNORE, p[49])
        assertEquals(Priority.TOP_PRIORITY, p[50])
    }

    @Test
    fun startKeepsTheHeadTopAndTheIndexJustBelow() {
        val p = prios(from = 60, head = 1, tail = 1)
        assertEquals(Priority.TOP_PRIORITY, p[10])
        assertEquals(Priority.SIX, p[109])
        // The tail never outranks the pieces the player needs next.
        assertEquals(Priority.TOP_PRIORITY, p[60])
    }

    @Test
    fun theWindowIsSmallUntilEnoughIsReady() {
        val mb = 1024 * 1024
        val film = 2.0 * mb
        assertEquals(16, windowSize(film, 256L * 1024, readyBytes = 0.0, rate = 0))
        assertEquals(24, windowSize(film, 256L * 1024, readyBytes = 19.0 * mb, rate = 3 * mb))
        assertEquals(180, windowSize(film, 1L * mb, readyBytes = 20.0 * mb, rate = 3 * mb))
        // Big pieces: never fewer than 4, so every peer has something to do.
        assertEquals(4, windowSize(film, 8L * mb, readyBytes = 0.0, rate = 0))
    }

    @Test
    fun aPieceIsStuckWhenItTakesFarLongerThanTheRateSays() {
        val mb = 1024 * 1024
        assertEquals(false, isStuck(700, 256L * 1024, 20 * mb))
        assertEquals(true, isStuck(750, 256L * 1024, 20 * mb))
        // A 4 MB piece at 2 MB/s takes 2 s by itself.
        assertEquals(false, isStuck(3_900, 4L * mb, 2 * mb))
        assertEquals(true, isStuck(4_000, 4L * mb, 2 * mb))
        assertEquals(false, isStuck(10_000, 4L * mb, 0))
    }

    @Test
    fun startUpWantsOnlyWhatOpensTheFile() {
        // One play piece, one head piece, one index piece at the end.
        val p = windowPriorities(total = 200, first = 10, last = 109, from = 10, window = 1, headPieces = 1, tailPieces = 1)
        assertEquals(Priority.TOP_PRIORITY, p[10])
        assertEquals(Priority.IGNORE, p[11])
        assertEquals(Priority.SIX, p[109])
        assertEquals(1, p.count { it == Priority.TOP_PRIORITY })
    }

    @Test
    fun countsPiecesInARowFromTheReader() {
        val have = setOf(5, 6, 7, 9)
        assertEquals(3, contiguousFrom(5, 20) { it in have })
        assertEquals(0, contiguousFrom(8, 20) { it in have })
        assertEquals(2, contiguousFrom(5, 6) { it in have })
        assertEquals(0, contiguousFrom(5, 4) { it in have })
    }
}
