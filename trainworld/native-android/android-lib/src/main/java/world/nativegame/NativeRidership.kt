package world.nativegame

import android.app.Activity
import org.json.JSONArray
import org.json.JSONObject
import android.content.Context
import java.net.URL
import java.io.File
import java.text.NumberFormat
import java.util.Locale
import java.util.concurrent.Executors

/** Read-only analysis of a world snapshot. Serialize expensive city assignments across screens. */
object NativeRidership {
    private val executor = Executors.newSingleThreadExecutor()
    @JvmStatic external fun networkLayers(save: ByteArray, manifest: String): String
    @JvmStatic external fun tripCells(save: ByteArray, manifest: String, city: String): FloatArray
    /** What a running `tripCells` is doing: 0 nothing, 1 reading the network, 2 waiting for the
     *  simulation's passenger forecast already being worked out, 3 working the trips out itself. */
    @JvmStatic external fun tripCellsStage(): Int
    @JvmStatic external fun trainLoads(save: ByteArray, manifest: String, time: Double): IntArray?
    @JvmStatic private external fun plan(save: ByteArray, boundaries: String): String
    @JvmStatic private external fun estimate(save: ByteArray, manifest: String, period: Int): String

    internal fun boundary(reference: File, id: String): File {
        val name = "$id.boundary.geojson"
        val dest = File(reference,name)
        if (dest.isFile) return dest
        check(reference.isDirectory || reference.mkdirs() || reference.isDirectory)
        val tmp = File.createTempFile("boundary-", ".part",reference)
        try {
            val source = URL(CityPackStore.ORIGIN + name).openConnection().apply { connectTimeout=15000; readTimeout=30000 }
            source.getInputStream().use { input -> tmp.outputStream().use { output -> input.copyTo(output) } }
            JSONObject(tmp.readText()).getJSONArray("features")
            check(tmp.renameTo(dest) || dest.isFile) { "Batas wilayah gagal disimpan" }
        } finally { tmp.delete() }
        return dest
    }

    internal fun inputs(context: Context, save: ByteArray, cityHeader: File, cells: File, regional: Boolean, includeViewed: Boolean = false): JSONObject {
        val local = JSONArray().put(JSONArray().put(cityHeader.path).put(cells.path))
        val markets = JSONArray()
        val files = JSONObject().put("local",local).put("markets",markets)
        if (!regional) return files
        val store = StudioCatalog.get(context)
        val reference = File(context.filesDir,"world-data/${CityPackStore.RELEASE}/reference")
        check(reference.isDirectory || reference.mkdirs())
        fun ids(obj: JSONObject, key: String): List<String> {
            val list = obj.getJSONArray(key)
            return List(list.length()) { list.getString(it) }
        }
        fun coverage(): JSONObject = JSONObject(plan(save,reference.path)).also { check(!it.has("error")) { it.optString("error") } }
        var zones = coverage()
        val missing = ids(zones,"missing")
        for (id in missing) store.city(id)
        fetchAll(missing.map { id -> { boundary(reference,id) } })
        if (missing.isNotEmpty()) zones = coverage()
        files.put("boundaries",reference.path)
        val header = JSONObject(cityHeader.readText())
        val home = header.getString("city")
        val solved = ids(zones,"local").distinct()
        val marketIds = (ids(zones,"markets") + home).distinct()
        // As the web (T-325): a zone in view that no station reaches stays out of the solve, so the
        // trip lenses read the simulation's; each is solved bare on its own (walking and driving).
        val bareIds = if (includeViewed) ids(zones,"viewed").distinct().filter { it != home && it !in solved } else emptyList()
        val got = fetchDemand(context, store, header, home, solved, marketIds, bareIds)
        for (id in solved) {
            if (id != home) local.put(JSONArray().put(got.getValue(id to "header.json").path).put(got.getValue(id to "cells.bin").path))
        }
        for (id in marketIds) markets.put(got.getValue(id to "market.json").path)
        if (bareIds.isNotEmpty()) {
            val bare = JSONArray()
            for (id in bareIds) bare.put(JSONArray().put(got.getValue(id to "header.json").path).put(got.getValue(id to "cells.bin").path))
            files.put("bare",bare)
        }
        return files.put("index",got.getValue(REGIONAL to "0").path).put("drives",got.getValue(REGIONAL to "1").path)
    }

    /** At most this many downloads at once: a first open of Seluruh Indonesia fetched its ~100 MB of
     *  zone packs (67 cities, 98 markets) and the 17.6 MB regional data one file after another. */
    private const val DOWNLOADS = 5
    private const val REGIONAL = ""
    private val downloads = Executors.newFixedThreadPool(DOWNLOADS) { r -> Thread(r,"world-demand-download").apply { isDaemon = true } }
    private var outlines: ViewportZones? = null

    /** Every task on [downloads] in the order given (the first DOWNLOADS start at once), their
     *  results in that order. The first failure is thrown once the rest are cancelled; so is an
     *  interrupt of the caller (a closed screen). */
    private fun <T> fetchAll(tasks: List<() -> T>): List<T> {
        val futures = tasks.map { task -> downloads.submit(java.util.concurrent.Callable { task() }) }
        try {
            return futures.map { f ->
                try { f.get() } catch (e: java.util.concurrent.ExecutionException) { throw e.cause ?: e }
            }
        } catch (e: Throwable) {
            futures.forEach { it.cancel(true) }
            throw e
        }
    }

    /**
     * The demand files of a forecast, by (zone, file) and (REGIONAL, index): the home zone's and
     * the regional index and drives first (the longest file starts at once), then the zones the
     * stations reach nearest home first, their markets, and the bare zones in view last. Each file is
     * fetched whole into place (CityPackStore.demandAsset, RegionalData.fetch), so a cut first open
     * keeps every file it finished and the next starts from the rest.
     */
    private fun fetchDemand(
        context: Context, store: CityPackStore, header: JSONObject, home: String,
        solved: List<String>, marketIds: List<String>, bareIds: List<String>,
    ): Map<Pair<String,String>, File> {
        val origin = header.optJSONObject("origin")
        val lon = origin?.optDouble("lon") ?: Double.NaN
        val lat = origin?.optDouble("lat") ?: Double.NaN
        val zones = runCatching { synchronized(this) { outlines ?: ViewportZones(context.applicationContext).also { outlines = it } } }.getOrNull()
        fun distance(id: String): Double {
            if (id == home) return -1.0
            val c = zones?.center(id) ?: return Double.MAX_VALUE
            if (lon.isNaN() || lat.isNaN()) return 0.0
            val dx = (c[0]-lon)*Math.cos(Math.toRadians(lat))
            return dx*dx + (c[1]-lat)*(c[1]-lat)
        }
        val wanted = mutableListOf<Pair<String,String>>()
        fun want(id: String, name: String) { if (id to name !in wanted) wanted.add(id to name) }
        for (id in (solved + marketIds).distinct().sortedBy(::distance)) {
            if (id in solved && id != home) { want(id,"header.json"); want(id,"cells.bin") }
            if (id in marketIds) want(id,"market.json")
            // marketIds always holds home: the regional files start beside its market
            if (id == home) repeat(RegionalData.count) { want(REGIONAL,"$it") }
        }
        for (id in bareIds.sortedBy(::distance)) { want(id,"header.json"); want(id,"cells.bin") }
        val files = fetchAll(wanted.map { (id, name) ->
            { if (id == REGIONAL) RegionalData.fetch(context.filesDir, name.toInt()) else store.demandAsset(id, name) }
        })
        return wanted.zip(files).toMap()
    }

    private val periods = listOf("06.00–10.00", "10.00–16.00", "16.00–20.00", "20.00–24.00", "00.00–06.00")

    fun show(activity: Activity, currentSave: ByteArray, cityHeader: File, cells: File, period: Int, includeRegion: Boolean = false) {
        require(period in periods.indices)
        val zone = File(cityHeader.parentFile,"market.json")
        lateinit var body: android.widget.LinearLayout
        val panel = StudioUi.sheet(activity,"Perjalanan kota · "+periods[period]) { column, dialog ->
            body = android.widget.LinearLayout(activity).apply { orientation = android.widget.LinearLayout.VERTICAL }
            body.addView(android.widget.ProgressBar(activity).apply {
                indeterminateTintList = android.content.res.ColorStateList.valueOf(StudioUi.BLUE)
            },android.widget.LinearLayout.LayoutParams(-1,StudioUi.dp(activity,40)))
            body.addView(StudioUi.text(activity,"Menghitung perjalanan dari penduduk, lokasi kerja, dan jadwal line…",14f,true,StudioUi.MUTED).apply {
                gravity = android.view.Gravity.CENTER_HORIZONTAL
            })
            column.addView(body,android.widget.LinearLayout.LayoutParams(-1,-2).apply { topMargin=StudioUi.dp(activity,10) })
            if (!includeRegion && zone.isFile) column.addView(StudioUi.row(activity,StudioUi.Icon.ROUTE,StudioUi.TINT_PURPLE,"Antarwilayah","Hitung juga perjalanan dari luar kota") {
                StudioDialogBuilder(activity).setTitle("Hitung perjalanan antarwilayah?")
                    .setView(StudioDecision(activity,"Data pasar dan rute jalan","Disimpan di perangkat untuk permainan berikutnya.").apply {
                        fact("Data global","17,6 MB ditambah paket wilayah yang dijangkau")
                        fact("Periode",periods[period])
                    }).setNegativeButton("Batal",null).setPositiveButton("Hitung") { _,_ ->
                        dialog.dismiss()
                        show(activity,currentSave,cityHeader,cells,period,true)
                    }.show()
            }, android.widget.LinearLayout.LayoutParams(-1,-2).apply { topMargin=StudioUi.dp(activity,10) })
            column.addView(StudioUi.button(activity,"Tutup") { dialog.dismiss() }, android.widget.LinearLayout.LayoutParams(-1,-2).apply { topMargin=StudioUi.dp(activity,10) })
        }
        val task = executor.submit {
            val result = runCatching {
                val manifest = inputs(activity,currentSave,cityHeader,cells,includeRegion)
                JSONObject(estimate(currentSave,manifest.toString(),period))
            }
            activity.runOnUiThread {
                if (activity.isDestroyed || activity.isFinishing || !panel.isShowing) return@runOnUiThread
                body.removeAllViews()
                val data = result.getOrNull()
                if (data == null || data.has("error")) {
                    val error = data?.optString("error") ?: result.exceptionOrNull()?.localizedMessage.orEmpty()
                    body.addView(StudioUi.row(activity,StudioUi.Icon.HELP,StudioUi.TINT_YELLOW,"Perhitungan belum tersedia",error.ifBlank { null }))
                    return@runOnUiThread
                }
                val numbers = NumberFormat.getIntegerInstance(Locale.forLanguageTag("id-ID"))
                fun n(key: String) = numbers.format(data.getDouble(key))
                val total = data.getDouble("trips")
                val chart = StudioDecision(activity,numbers.format(total)+" perjalanan",
                    if (includeRegion) "Kota dan antarwilayah" else "Perjalanan dalam kota")
                fun mode(key: String,label: String,color: Int) {
                    chart.bar(label,n(key),if(total>0) data.getDouble(key)/total else 0.0,color)
                }
                mode("rail","Angkutan umum",StudioUi.BLUE)
                mode("walk","Jalan kaki",StudioUi.LEAF)
                mode("unserved","Tanpa akses",StudioUi.RED)
                body.addView(chart)
                val network = StudioDecision(activity,"Jaringan angkutan umum",n("lines")+" line · "+n("stations")+" stasiun").apply {
                    fact("Komuter",n("commuteRail"))
                    fact("Perjalanan lain",n("outingsRail"))
                    fact("Naik kendaraan, termasuk transit",n("boardings"))
                    if (includeRegion) {
                        fact("Perjalanan kota",numbers.format(total-data.getDouble("regionalTrips")))
                        fact("Perjalanan antarwilayah",n("regionalTrips"))
                        fact("Transit antarwilayah",n("regionalRail"))
                    }
                }
                body.addView(network,android.widget.LinearLayout.LayoutParams(-1,-2).apply { topMargin=StudioUi.dp(activity,8) })
                body.announceForAccessibility("Ringkasan perjalanan selesai dihitung")
            }
        }
        panel.setOnDismissListener { task.cancel(false) }
    }
}
