package dev.troupekit.demo

import dev.troupekit.HostEmbedder
import dev.troupekit.HostModel

/**
 * Release build: no scripted model and no hash embedder, so the app always uses a real model.
 * The debug build's object of the same name supplies both for the end-to-end tests.
 * Output: null for both.
 */
object ScriptedParts {
    fun model(): HostModel? = null

    fun embedder(): HostEmbedder? = null
}
