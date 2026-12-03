// SPDX-License-Identifier: AGPL-3.0-only
package world.nativegame

import org.json.JSONArray
import org.json.JSONObject

/**
 * The map's geometry of a world (`Engine.geometryBin`, Rust `geometry_bin.rs`).
 *
 * `Engine.geometry` sent it as one JSON text, ~19 MB on Seluruh Indonesia, nearly all of it the
 * routes' and tracks' coordinates, which org.json turned into millions of boxed numbers at open and
 * after every edit (time, and OOM on smaller phones). The packed form keeps the rows as JSON and
 * sends the long lists apart; [decode] reads those straight into arrays and puts them on the rows
 * under their old keys: `routes[].points` and `tracks[].points` a [FloatArray] (x, y pairs),
 * `routes[].at` and `tracks[].heights` an [IntArray]. Read them with [points] and [ints], which also
 * take the old JSON arrays. The arrays are shared by every layer the geometry is loaded into: read only.
 */
internal object WorldGeometry {
    /** The geometry of the world at [handle] (any thread that may call the engine on it). */
    fun read(handle: Long): JSONObject =
        decode(Engine.geometryBin(handle) ?: throw IllegalStateException("Geometri peta tidak terbaca."))

    /** A row's `points` (x, y pairs): the packed array, or the old JSON one converted. */
    fun points(row: JSONObject): FloatArray = when (val v = row.opt("points")) {
        is FloatArray -> v
        is JSONArray -> FloatArray(v.length()) { v.getDouble(it).toFloat() }
        else -> throw org.json.JSONException("points")
    }

    /** A row's `at` or `heights`: the packed array, the old JSON one converted, or null where absent. */
    fun ints(row: JSONObject, key: String): IntArray? = when (val v = row.opt(key)) {
        is IntArray -> v
        is JSONArray -> IntArray(v.length()) { v.getInt(it) }
        else -> null
    }

    /** `geometry_bin.rs` version 1: "TWGB" 1, the rows' JSON, then the routes' and tracks' lists. */
    fun decode(bytes: ByteArray): JSONObject = try {
        unpack(bytes)
    } catch (e: IndexOutOfBoundsException) {
        throw IllegalStateException("Geometri peta terpotong.", e)
    }

    private fun unpack(bytes: ByteArray): JSONObject {
        val r = Reader(bytes)
        if (bytes.size < 5 || bytes[0] != 'T'.code.toByte() || bytes[1] != 'W'.code.toByte() ||
            bytes[2] != 'G'.code.toByte() || bytes[3] != 'B'.code.toByte() || bytes[4] != VERSION)
            throw IllegalStateException("Geometri peta berformat tidak dikenal.")
        r.at = 5
        val headLength = r.u()
        val head = JSONObject(String(bytes, r.at, headLength, Charsets.UTF_8))
        r.at += headLength
        val routes = head.getJSONArray("routes")
        check(r.u() == routes.length()) { "Geometri peta: jumlah line tidak cocok." }
        for (i in 0 until routes.length()) {
            val row = routes.getJSONObject(i)
            row.put("points", r.points(r.u()))
            row.put("at", r.ints(r.u()))
        }
        val tracks = head.getJSONArray("tracks")
        check(r.u() == tracks.length()) { "Geometri peta: jumlah rel tidak cocok." }
        for (i in 0 until tracks.length()) {
            val row = tracks.getJSONObject(i)
            row.put("points", r.points(r.u()))
            val heights = r.u()
            if (heights > 0) row.put("heights", r.ints(heights - 1))
        }
        check(r.at == bytes.size) { "Geometri peta: sisa data tak terbaca." }
        return head
    }

    private const val VERSION: Byte = 1

    /** LEB128 varints; lists as zigzag deltas (points: x from x, y from y), wrapping in 32 bits. */
    private class Reader(val b: ByteArray) {
        var at = 0

        fun u(): Int {
            var v = 0
            var shift = 0
            while (true) {
                val x = b[at++].toInt()
                v = v or ((x and 0x7f) shl shift)
                if (x >= 0) return v
                shift += 7
                if (shift > 28) throw IllegalStateException("Geometri peta rusak.")
            }
        }

        private fun d(): Int { val z = u(); return (z ushr 1) xor -(z and 1) }

        fun points(n: Int): FloatArray {
            val out = FloatArray(n)
            var x = 0; var y = 0
            var i = 0
            while (i + 1 < n) {
                x += d(); y += d()
                out[i] = x.toFloat(); out[i + 1] = y.toFloat()
                i += 2
            }
            if (i < n) { x += d(); out[i] = x.toFloat() }
            return out
        }

        fun ints(n: Int): IntArray {
            val out = IntArray(n)
            var v = 0
            for (i in 0 until n) { v += d(); out[i] = v }
            return out
        }
    }
}
