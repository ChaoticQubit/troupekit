package dev.troupekit.demo

import dev.troupekit.HostModel

/**
 * Release build: no scripted model, so the app always uses a real model.
 * The debug build's object of the same name supplies it for the end-to-end tests.
 * Input: the delta pause, unused here. Output: null.
 */
object ScriptedParts {
    @Suppress("UNUSED_PARAMETER")
    fun model(gapMs: Long): HostModel? = null
}
