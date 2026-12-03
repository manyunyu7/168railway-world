package world.nativegame

import org.json.JSONObject

/**
 * A panel edit worked out off the UI thread (ANR on big worlds: `ServicePanel.update`,
 * `StopEditMode.toggle`, `LineStops.stopGap`, `DemolitionPanel.remove`… took the UI thread seconds
 * on Seluruh Indonesia, as did the map's `Engine.geometry` after them).
 *
 * The world screen copies its world (`Engine.forkSeed` on the UI thread, which owns the world;
 * `Engine.forkFinish` on a worker), runs [Job.native] on the copy on that worker, reads the map's
 * geometry of the result there too, then swaps the copy into the live world (`Engine.swapWorlds`:
 * the handle panels hold stays the same) and runs [Job.ui] with the answer on the UI thread, inside
 * the same transaction (one undo entry, the save after it) as a direct edit.
 *
 * Outside the world screen (no [runner]) the edit runs directly through the panel's transaction.
 */
internal object WorldEdit {
    class Job<T>(val native: (Long, Double) -> T, val ui: (Result<T>) -> Unit)

    /** Installed by the world screen while it is open. */
    var runner: ((Job<Any?>) -> Unit)? = null

    /** The map's geometry of the world just edited, read on the worker; only while [Job.ui] runs. */
    var geometry: JSONObject? = null
        internal set

    /** Whether an edit is being worked out (a second one waits for it to land). */
    @Volatile var busy = false
        internal set

    /**
     * Run [native] (engine calls on the world it is given, at game time `now`) off the UI thread when
     * the world screen can, else directly through [transaction] on [handle]; then [ui] on the UI thread.
     */
    @Suppress("UNCHECKED_CAST")
    fun <T> run(transaction: PanelEdit, handle: Long, native: (Long, Double) -> T, ui: (Result<T>) -> Unit) {
        val r = runner
        if (r == null) {
            transaction { now -> ui(runCatching { native(handle, now) }) }
            return
        }
        if (busy) { ui(Result.failure(IllegalStateException(WAIT))); return }
        r(Job(native, ui) as Job<Any?>)
    }

    /** Installed by the world screen: a read-only question worked out on a copy of the world on its worker. */
    var peeker: ((Job<Any?>) -> Unit)? = null

    /**
     * Ask the world [native] (engine calls that change nothing kept, as a demolition's preview) on a
     * copy of it off the UI thread when the world screen can, else directly on [handle]; then [ui].
     */
    @Suppress("UNCHECKED_CAST")
    fun <T> peek(handle: Long, native: (Long) -> T, ui: (Result<T>) -> Unit) {
        val p = peeker
        if (p == null) { ui(runCatching { native(handle) }); return }
        p(Job({ h, _ -> native(h) }, ui) as Job<Any?>)
    }

    const val WAIT = "Perubahan sebelumnya masih dihitung. Coba lagi sebentar."

    /** The map's geometry now: the one read with the edit when there is one, else the world's. */
    fun geometryOf(handle: Long): JSONObject = geometry ?: JSONObject(Engine.geometry(handle))
}
