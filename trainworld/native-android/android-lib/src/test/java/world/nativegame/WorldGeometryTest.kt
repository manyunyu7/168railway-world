// SPDX-License-Identifier: AGPL-3.0-only
package world.nativegame

import org.json.JSONArray
import org.json.JSONObject
import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

/**
 * The packed geometry reads back as the JSON `Engine.geometry` sends (fixture from Rust
 * `geometry_bin::tests::write_kotlin_fixture`: KRL Bogor plus a ramp, so tracks carry heights).
 */
class WorldGeometryTest {
    private fun resource(name: String) = javaClass.classLoader!!.getResourceAsStream("geometry/$name")!!.readBytes()

    @Test
    fun packedGeometryMatchesTheJson() {
        val packed = WorldGeometry.decode(resource("jak_bogor.bin"))
        val json = JSONObject(String(resource("jak_bogor.json"), Charsets.UTF_8))
        assertTrue(packed.getJSONArray("routes").length() > 0)
        same(json, packed, "")
    }

    @Test
    fun accessorsTakeBothForms() {
        val row = JSONObject().put("points", JSONArray(listOf(1, -2, 3, 4))).put("at", JSONArray(listOf(7, 8)))
        assertArrayEquals(floatArrayOf(1f, -2f, 3f, 4f), WorldGeometry.points(row), 0f)
        assertArrayEquals(intArrayOf(7, 8), WorldGeometry.ints(row, "at"))
        assertNull(WorldGeometry.ints(row, "heights"))
    }

    @Test(expected = IllegalStateException::class)
    fun aTruncatedGeometryIsRefused() {
        val bytes = resource("jak_bogor.bin")
        WorldGeometry.decode(bytes.copyOf(bytes.size - 1))
    }

    /** Deep equality, the packed lists compared as the layers read them (`points` floats, `at`/`heights` ints). */
    private fun same(expected: Any?, actual: Any?, path: String) {
        when (expected) {
            is JSONObject -> {
                actual as JSONObject
                val keys = expected.keys().asSequence().toSortedSet()
                assertEquals(path, keys, actual.keys().asSequence().toSortedSet())
                for (k in keys) {
                    val a = actual.opt(k)
                    when {
                        k == "points" && a is FloatArray -> {
                            val e = expected.getJSONArray(k)
                            assertArrayEquals("$path.$k", FloatArray(e.length()) { e.getDouble(it).toFloat() }, a, 0f)
                        }
                        (k == "at" || k == "heights") && a is IntArray -> {
                            val e = expected.getJSONArray(k)
                            assertArrayEquals("$path.$k", IntArray(e.length()) { e.getInt(it) }, a)
                        }
                        else -> same(expected.opt(k), a, "$path.$k")
                    }
                }
            }
            is JSONArray -> {
                actual as JSONArray
                assertEquals(path, expected.length(), actual.length())
                for (i in 0 until expected.length()) same(expected.opt(i), actual.opt(i), "$path[$i]")
            }
            else -> assertEquals(path, expected, actual)
        }
    }
}
