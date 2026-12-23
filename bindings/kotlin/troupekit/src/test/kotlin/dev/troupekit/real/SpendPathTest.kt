package dev.troupekit.real

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test

/** The paid rows' ledger path and run key rules, which need no model key. */
class SpendPathTest {
    @Test
    fun aRelativeLedgerPathIsRefused() {
        for (path in listOf("spend.db", "./spend.db", "../x/spend.db")) {
            assertEquals("E2E_SPEND_DB must be an absolute path, got $path", spendPathError(path))
        }
    }

    @Test
    fun aPaddedLedgerPathIsRefused() {
        val absolute = java.io.File("spend.db").absolutePath
        for (path in listOf("$absolute ", "$absolute\n", " $absolute")) {
            assertEquals("E2E_SPEND_DB must not start or end with whitespace, got '$path'", spendPathError(path))
        }
    }

    @Test
    fun aPaddedRunKeyIsRefused() {
        for (key in listOf("1-1 ", "1-1\n", " 1-1")) {
            assertEquals("E2E_RUN_KEY must not start or end with whitespace, got '$key'", runKeyError(key))
        }
        assertNull(runKeyError("1-1"))
    }

    @Test
    fun anAbsoluteLedgerPathIsAccepted() {
        assertNull(spendPathError(java.io.File("spend.db").absolutePath))
    }
}
