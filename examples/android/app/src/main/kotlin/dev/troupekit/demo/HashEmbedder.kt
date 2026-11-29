package dev.troupekit.demo

import dev.troupekit.HostEmbedder
import kotlin.math.sqrt

/**
 * The demo's on-device embedder, as `AppleEmbedder` is on iOS: Android ships no text embedder.
 * Hashes lowercase words into a `SIZE`-long unit vector, deterministic and offline; a text with
 * no words maps to the first basis vector. Input: texts. Output: one vector per text.
 */
class HashEmbedder : HostEmbedder {
    override fun dims(): UInt = SIZE.toUInt()

    override fun embed(texts: List<String>): List<List<Float>> = texts.map(::vector)

    companion object {
        const val SIZE = 64

        fun vector(text: String): List<Float> {
            val vector = FloatArray(SIZE)
            for (word in text.lowercase().split(Regex("[^\\p{L}\\p{N}]+"))) {
                if (word.isEmpty()) continue
                var hash = 2_166_136_261u
                for (byte in word.encodeToByteArray()) {
                    hash = (hash xor byte.toUByte().toUInt()) * 16_777_619u
                }
                vector[(hash % SIZE.toUInt()).toInt()] += 1f
            }
            val norm = sqrt(vector.sumOf { (it * it).toDouble() }).toFloat()
            if (norm == 0f) {
                vector[0] = 1f
                return vector.toList()
            }
            return vector.map { it / norm }.also { check(it.size == SIZE) }
        }
    }
}
