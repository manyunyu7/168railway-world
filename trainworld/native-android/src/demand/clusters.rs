//! The web's demand clusters (T-326, `workers/demandClusters.ts`) on Android: the network split
//! into clusters that share no rider, each solved on its own sub-network, so that after an edit
//! only the clusters it touched are solved again (`Inputs::solved`). A cluster is joined up from
//! populations, stations and lines: a line joins its stations (its reverse run's too); a station
//! complex and a passage join their stations; stations within 1 km join; a city joins every station
//! within 30 km of its cells' box; the regional market joins each of its 6 km zones to every station
//! within 30 km of that zone's box (one node per zone, T-409). Every population of a cluster crowds
//! on the cluster's own loads, which are the whole network's there, since no other population puts
//! a rider on its lines: so a cluster's figures are those of one solve of everything. Reach is judged
//! generously: joining two clusters that share nothing costs only time.
use super::{
    network, pack_cells, pack_frames, solve_net, zone_trip_rows, Fill, Inputs,
    Intercity, LocalPack, Net, PendingRows, Solved, World, ALL_ZONES,
};
use crate::passenger_account::Forecast;
use std::sync::{Arc, Mutex};
use trainworld_sim::track::frame::Frame;

/// A city reaches a station within this of its cells' bounding box (the 4 km walk and the 15 km
/// ride from a home's group centre, up to about 9 km off the cell): `CITY_REACH_M` on the web.
const CITY_REACH_M: f64 = 30_000.;
/// The regional market reaches a station within this of a market zone's box (its rides reach about
/// 17 km): `MARKET_REACH_M` on the web.
const MARKET_REACH_M: f64 = 30_000.;
/// Stations this close are joined: merged platforms (100 m) and walking transfers (300 m) lie well
/// inside it.
const JOIN_M: f64 = 1_000.;
const M_PER_DEG: f64 = 111_320.;

/// A city of the solve as the split reads it: its frame and its cells' box in that frame (west,
/// south, east, north metres; None: no cells).
#[derive(Clone, Copy)]
pub(super) struct CityReach {
    pub(super) frame: Frame,
    pub(super) cells: Option<[f64; 4]>,
}

/// One cluster: its populations, stations and lines.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Cluster {
    /// its cities (indices among the solve's packs), in their order
    pub(super) cities: Vec<usize>,
    /// the market zones (their world ids, ascending) whose stations are in it: the market solves a
    /// part of its own here when any (`IntercityApi::beside`)
    pub(super) zones: Vec<u64>,
    /// its stations and lines, ascending (indices in the whole network)
    pub(super) stations: Vec<usize>,
    pub(super) lines: Vec<usize>,
}
impl Cluster {
    pub(super) fn market(&self) -> bool {
        !self.zones.is_empty()
    }
}

/// `cells`' box: x, y pairs (None: no cells).
pub(super) fn cell_box(xy: impl Iterator<Item = (f64, f64)>) -> Option<[f64; 4]> {
    let mut b = [f64::INFINITY, f64::INFINITY, f64::NEG_INFINITY, f64::NEG_INFINITY];
    let mut any = false;
    for (x, y) in xy {
        any = true;
        b = [b[0].min(x), b[1].min(y), b[2].max(x), b[3].max(y)];
    }
    any.then_some(b)
}

/// A pack's cells' box in its own frame, read straight from its `x_m` and `y_m` arrays.
pub(super) fn pack_box(header: &serde_json::Value, cells: &[u8]) -> Option<[f64; 4]> {
    let array = |name: &str| -> Option<Vec<f32>> {
        let a = header["arrays"].as_array()?.iter().find(|a| a["name"] == name)?;
        if a["dtype"] != "f32" {
            return None;
        }
        let (off, count) = (a["offset"].as_u64()? as usize, a["count"].as_u64()? as usize);
        let bytes = cells.get(off..off.checked_add(count.checked_mul(4)?)?)?;
        Some(bytes.chunks_exact(4).map(|b| f32::from_le_bytes(b.try_into().unwrap())).collect())
    };
    match (array("x_m"), array("y_m")) {
        (Some(x), Some(y)) if x.len() == y.len() => {
            cell_box(x.iter().zip(&y).map(|(&x, &y)| (f64::from(x), f64::from(y))))
        }
        // another layout: the reader's own
        _ => {
            let city = trainworld_sim::demand::pack::parse(&header.to_string(), cells).ok()?;
            cell_box(city.x.iter().zip(&city.y).map(|(&x, &y)| (f64::from(x), f64::from(y))))
        }
    }
}

struct Joins(Vec<usize>);
impl Joins {
    fn find(&mut self, mut i: usize) -> usize {
        while self.0[i] != i {
            self.0[i] = self.0[self.0[i]];
            i = self.0[i];
        }
        i
    }
    fn join(&mut self, a: usize, b: usize) {
        let (ra, rb) = (self.find(a), self.find(b));
        if ra != rb {
            self.0[ra.max(rb)] = ra.min(rb);
        }
    }
}

/// The clusters of network `net` with the cities `cities` and the market's zones `zones`
/// (`IntercityApi::zone_boxes`: per zone its world id, then its sites' box in degrees; None: no
/// market). Each holds at least one population, in the order of their first population; the lines
/// no population reaches, which nobody rides, come last as a cluster of no population (when any).
/// A market zone no station reaches is in no cluster (no rail trip has an end there).
pub(super) fn split(net: &Net, cities: &[CityReach], zones: Option<&[f64]>) -> Vec<Cluster> {
    let (s_n, p_n) = (net.stations(), cities.len());
    let m_n = zones.map_or(0, |z| z.len() / 5);
    let market = s_n + p_n;
    let mut j = Joins((0..market + m_n.max(1)).collect());
    let mut at = 0;
    for &n in &net.counts {
        let n = n as usize;
        for k in at + 1..at + n {
            j.join(net.stops[k - 1] as usize, net.stops[k] as usize);
        }
        at += n;
    }
    for (a, b) in net.stops.iter().zip(&net.reverse) {
        j.join(*a as usize, *b as usize);
    }
    for (s, &c) in net.complexes.iter().enumerate() {
        j.join(s, c as usize);
    }
    for pair in net.passages.chunks_exact(2) {
        j.join(pair[0] as usize, pair[1] as usize);
    }
    // stations within `JOIN_M` of each other, by a grid of `JOIN_M`
    let mut grid: std::collections::HashMap<(i64, i64), Vec<usize>> = Default::default();
    for s in 0..s_n {
        let (x, y) = (net.xy[2 * s], net.xy[2 * s + 1]);
        let (gx, gy) = ((x / JOIN_M).floor() as i64, (y / JOIN_M).floor() as i64);
        for dx in -1..=1 {
            for dy in -1..=1 {
                for &t in grid.get(&(gx + dx, gy + dy)).map_or(&[][..], |v| &v[..]) {
                    if (x - net.xy[2 * t]).hypot(y - net.xy[2 * t + 1]) <= JOIN_M {
                        j.join(s, t);
                    }
                }
            }
        }
        grid.entry((gx, gy)).or_default().push(s);
    }
    for (i, city) in cities.iter().enumerate() {
        let Some(b) = city.cells else { continue };
        for s in 0..s_n {
            let (x, y) = city.frame.from_lonlat(net.ll[2 * s], net.ll[2 * s + 1]);
            if x >= b[0] - CITY_REACH_M
                && x <= b[2] + CITY_REACH_M
                && y >= b[1] - CITY_REACH_M
                && y <= b[3] + CITY_REACH_M
            {
                j.join(s, s_n + i);
            }
        }
    }
    if let Some(zones) = zones {
        // a grid of `GD` degrees; each zone's box widened by the reach at its own latitude
        const GD: f64 = 0.5;
        let dy = MARKET_REACH_M / M_PER_DEG;
        let pad = |z: usize| {
            let lat = zones[5 * z + 2].abs().max(zones[5 * z + 4].abs()).min(85.);
            (dy / lat.to_radians().cos(), dy)
        };
        let mut cells: std::collections::HashMap<(i64, i64), Vec<usize>> = Default::default();
        for z in 0..m_n {
            let [w, so, e, no] = [1, 2, 3, 4].map(|k| zones[5 * z + k]);
            if w.is_nan() || e.is_nan() || w > e {
                continue;
            }
            let (dx, dy) = pad(z);
            for gx in ((w - dx) / GD).floor() as i64..=((e + dx) / GD).floor() as i64 {
                for gy in ((so - dy) / GD).floor() as i64..=((no + dy) / GD).floor() as i64 {
                    cells.entry((gx, gy)).or_default().push(z);
                }
            }
        }
        for s in 0..s_n {
            let (x, y) = (net.ll[2 * s], net.ll[2 * s + 1]);
            let key = ((x / GD).floor() as i64, (y / GD).floor() as i64);
            for &z in cells.get(&key).map_or(&[][..], |v| &v[..]) {
                let (dx, dy) = pad(z);
                let b = 5 * z;
                if x >= zones[b + 1] - dx
                    && x <= zones[b + 3] + dx
                    && y >= zones[b + 2] - dy
                    && y <= zones[b + 4] + dy
                {
                    j.join(s, market + z);
                }
            }
        }
    }
    // the clusters, in the order of their first population
    let mut roots: Vec<usize> = vec![];
    let mut out: Vec<Cluster> = vec![];
    let mut of = |root: usize, out: &mut Vec<Cluster>| -> usize {
        match roots.iter().position(|&r| r == root) {
            Some(k) => k,
            None => {
                roots.push(root);
                out.push(Cluster { cities: vec![], zones: vec![], stations: vec![], lines: vec![] });
                out.len() - 1
            }
        }
    };
    for i in 0..p_n {
        let r = j.find(s_n + i);
        let k = of(r, &mut out);
        out[k].cities.push(i);
    }
    if let Some(zones) = zones {
        let railed: std::collections::HashSet<usize> = (0..s_n).map(|s| j.find(s)).collect();
        for z in 0..m_n {
            let r = j.find(market + z);
            if railed.contains(&r) {
                let k = of(r, &mut out);
                out[k].zones.push(zones[5 * z] as u64);
            }
        }
    }
    let index: std::collections::HashMap<usize, usize> =
        roots.iter().enumerate().map(|(k, &r)| (r, k)).collect();
    let mut nobody = Cluster { cities: vec![], zones: vec![], stations: vec![], lines: vec![] };
    let station_root: Vec<usize> = (0..s_n).map(|s| j.find(s)).collect();
    for (s, r) in station_root.iter().enumerate() {
        match index.get(r) {
            Some(&k) => out[k].stations.push(s),
            None => nobody.stations.push(s),
        }
    }
    let mut at = 0;
    for (l, &n) in net.counts.iter().enumerate() {
        match index.get(&station_root[net.stops[at] as usize]) {
            Some(&k) => out[k].lines.push(l),
            None => nobody.lines.push(l),
        }
        at += n as usize;
    }
    for c in &mut out {
        c.zones.sort_unstable();
    }
    if !nobody.lines.is_empty() {
        out.push(nobody);
    }
    out
}

/// Cluster `c`'s own network: its stations (in their order) and lines (in theirs), every station,
/// stop and route node figure taken from `net` and renumbered.
pub(super) fn subset(net: &Net, c: &Cluster) -> Net {
    let mut local = vec![u32::MAX; net.stations()];
    for (i, &s) in c.stations.iter().enumerate() {
        local[s] = i as u32;
    }
    let per_station = |v: &[f32]| -> Vec<f32> {
        if v.is_empty() {
            vec![]
        } else {
            c.stations.iter().map(|&s| v[s]).collect()
        }
    };
    let mut out = Net {
        ll: c.stations.iter().flat_map(|&s| [net.ll[2 * s], net.ll[2 * s + 1]]).collect(),
        xy: c.stations.iter().flat_map(|&s| [net.xy[2 * s], net.xy[2 * s + 1]]).collect(),
        nodes: c.stations.iter().map(|&s| net.nodes[s]).collect(),
        upgrades: c.stations.iter().map(|&s| net.upgrades[s]).collect(),
        // a complex is numbered by its first station, which is in the cluster too
        complexes: c.stations.iter().map(|&s| local[net.complexes[s] as usize]).collect(),
        passages: net
            .passages
            .chunks_exact(2)
            .filter(|p| local[p[0] as usize] != u32::MAX && local[p[1] as usize] != u32::MAX)
            .flat_map(|p| [local[p[0] as usize], local[p[1] as usize]])
            .collect(),
        terms: (
            per_station(&net.terms.0),
            per_station(&net.terms.1),
            if net.terms.2.is_empty() { vec![] } else { c.lines.iter().map(|&l| net.terms.2[l]).collect() },
        ),
        ..Net::default()
    };
    // each line's first stop, and each stop's first bus point
    let mut stop_at = vec![0usize; net.counts.len() + 1];
    for (l, &n) in net.counts.iter().enumerate() {
        stop_at[l + 1] = stop_at[l] + n as usize;
    }
    let mut catch_at = vec![0usize; net.catch_n.len() + 1];
    for (k, &n) in net.catch_n.iter().enumerate() {
        catch_at[k + 1] = catch_at[k] + n as usize;
    }
    let all = net.stops.len();
    let mut span: Vec<Vec<f32>> = vec![vec![]; 5];
    for &l in &c.lines {
        let (g, n) = (stop_at[l], net.counts[l] as usize);
        out.line_ids.push(net.line_ids[l]);
        out.counts.push(n as u32);
        out.tph.extend_from_slice(&net.tph[3 * l..3 * l + 3]);
        out.cars.push(net.cars[l]);
        out.tram.push(net.tram[l]);
        out.ferry.push(net.ferry[l]);
        out.stops.extend(net.stops[g..g + n].iter().map(|&s| local[s as usize]));
        out.reverse.extend(net.reverse[g..g + n].iter().map(|&s| local[s as usize]));
        out.catch_n.extend_from_slice(&net.catch_n[g..g + n]);
        out.catch_ll.extend_from_slice(&net.catch_ll[2 * catch_at[g]..2 * catch_at[g + n]]);
        out.times.extend_from_slice(&net.times[6 * g..6 * (g + n)]);
        out.hop_km.extend_from_slice(&net.hop_km[2 * g..2 * (g + n)]);
        out.base_mul.extend_from_slice(&net.base_mul[2 * g..2 * (g + n)]);
        out.rate_mul.extend_from_slice(&net.rate_mul[2 * g..2 * (g + n)]);
        if !net.span.is_empty() {
            for (q, part) in span.iter_mut().enumerate() {
                part.extend_from_slice(&net.span[2 * (q * all + g)..2 * (q * all + g + n)]);
            }
        }
    }
    let span = span.concat();
    // as the whole network's: none where every one is 1
    if span.iter().any(|&v| v != 1.) {
        out.span = span;
    }
    out
}

/// A 128-bit key of everything fed to it (FNV-1a, two seeds), as the web's cluster signature.
#[derive(Clone)]
pub(super) struct Key(u64, u64);
impl Key {
    pub(super) fn new() -> Self {
        Key(0xcbf2_9ce4_8422_2325, 0x6c62_272e_07bb_0142)
    }
    pub(super) fn bytes(&mut self, b: &[u8]) -> &mut Self {
        for &x in b {
            self.0 = (self.0 ^ u64::from(x)).wrapping_mul(0x0000_0100_0000_01b3);
            self.1 = (self.1 ^ u64::from(x)).wrapping_mul(0x0000_0100_0000_01b3).rotate_left(5);
        }
        // the end of each part, so two parts cannot run into each other
        self.0 = (self.0 ^ 0xff).wrapping_mul(0x0000_0100_0000_01b3);
        self.1 = (self.1 ^ (b.len() as u64)).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        self
    }
    pub(super) fn str(&mut self, s: &str) -> &mut Self {
        self.bytes(s.as_bytes())
    }
    pub(super) fn f32s(&mut self, v: &[f32]) -> &mut Self {
        self.bytes(&v.iter().flat_map(|x| x.to_bits().to_le_bytes()).collect::<Vec<_>>())
    }
    pub(super) fn f64s(&mut self, v: &[f64]) -> &mut Self {
        self.bytes(&v.iter().flat_map(|x| x.to_bits().to_le_bytes()).collect::<Vec<_>>())
    }
    pub(super) fn u32s(&mut self, v: &[u32]) -> &mut Self {
        self.bytes(&v.iter().flat_map(|x| x.to_le_bytes()).collect::<Vec<_>>())
    }
    /// The network's every figure.
    pub(super) fn net(&mut self, n: &Net) -> &mut Self {
        self.u32s(&n.line_ids).u32s(&n.counts).f32s(&n.tph).f32s(&n.cars).bytes(&n.tram).bytes(&n.ferry);
        self.u32s(&n.stops).u32s(&n.reverse).u32s(&n.catch_n).f64s(&n.catch_ll).f32s(&n.times);
        self.f32s(&n.hop_km).f32s(&n.base_mul).f32s(&n.rate_mul).f32s(&n.span);
        self.f64s(&n.ll).f64s(&n.xy).u32s(&n.nodes).bytes(&n.upgrades).u32s(&n.complexes);
        self.u32s(&n.passages).f32s(&n.terms.0).f32s(&n.terms.1).f32s(&n.terms.2)
    }
    pub(super) fn done(&self) -> u128 {
        (u128::from(self.0) << 64) | u128::from(self.1)
    }
}

/// A cluster as solved: the key of everything its figures depend on, its forecast (its lines,
/// trips, cities and cars parked) and its cities' trip rows.
pub(super) struct ClusterSolve {
    key: u128,
    forecast: Forecast,
    rows: Arc<PendingRows>,
}
/// What a solve by clusters gives `Inputs::solved`: the network's forecast and trip rows (its
/// clusters' put together) and its clusters, for the next network to keep.
pub(super) struct Solve {
    pub(super) forecast: Forecast,
    pub(super) rows: Arc<PendingRows>,
    pub(super) clusters: Vec<Arc<ClusterSolve>>,
}
/// The market's zone boxes (`IntercityApi::zone_boxes`) by the files it opens from, so a solve
/// whose clusters with the market are all kept opens no market.
#[allow(clippy::type_complexity)]
static ZONE_BOXES: Mutex<Option<(String, Arc<Vec<f64>>)>> = Mutex::new(None);
/// The populations of the clusters solved now and the market they came from, handed to the trip
/// rows' thread: per cluster its rows to fill, its cities and their populations, and its market part.
struct Fresh {
    clusters: Vec<(Fill, Vec<(String, Frame)>, Solved)>,
    composed: Option<Intercity>,
}
// SAFETY: `IntercityApi` is not `Send` only for the `Rc`s of its market. The composed market and
// every part made `beside` it share them, and all of them are in this value: `regional::open` drops
// its pack store before it returns, and a part is made only into a `Solved` here. Moving the sole
// owners together moves the whole graph, so no count is ever touched from two threads.
unsafe impl Send for Fresh {}

/// Every period of the network of `world` (its packs' streets installed, `Inputs::solved`) solved by
/// clusters: those `kept` (from the networks before) has with the same key are read again, the rest
/// solved on their own networks, one after another. `before`: the cars parked in the last solve of
/// this network.
pub(super) fn solve(
    inputs: &Inputs,
    world: &mut World,
    kept: &[Arc<ClusterSolve>],
    before: std::collections::BTreeMap<u32, f64>,
) -> Result<Solve, String> {
    super::prof::mark("before solve");
    let first = inputs.packs.first().ok_or("Paket kota tidak tersedia")?;
    let fares = super::super::fares::Fares::read(&world.header["fares"], &first.country);
    let frames = pack_frames(&inputs.packs)?;
    let api = &mut world.api;
    let net = network(api, &world.header, &fares, &before)?;
    let world_frame = api.world().net.frame();
    super::prof::mark("solve: network arrays");
    super::open_stage(0.07);
    // the market's zones, from the market of these files when it was last opened
    let zone_ids: Vec<&str> = inputs.markets.iter().map(String::as_str).collect();
    let files = &inputs.files;
    let market_files = format!("{:?}|{:?}|{:?}", files.markets, files.index, files.drives);
    let open = || crate::regional::open(&inputs.index, &inputs.drives, &zone_ids);
    let mut composed = None;
    let boxes = if zone_ids.is_empty() {
        None
    } else {
        let known = ZONE_BOXES
            .lock()
            .ok()
            .and_then(|b| b.as_ref().filter(|(k, _)| *k == market_files).map(|(_, v)| v.clone()));
        Some(match known {
            Some(b) => b,
            None => {
                let m = open()?;
                let b = Arc::new(m.zone_boxes());
                composed = Some(m);
                if let Ok(mut cache) = ZONE_BOXES.lock() {
                    *cache = Some((market_files.clone(), b.clone()));
                }
                b
            }
        })
    };
    let reach: Vec<CityReach> = inputs
        .packs
        .iter()
        .zip(&frames)
        .map(|(p, (_, frame))| {
            let header: serde_json::Value = serde_json::from_str(&p.header).unwrap_or_default();
            CityReach { frame: *frame, cells: pack_box(&header, &p.cells) }
        })
        .collect();
    let split = split(&net, &reach, boxes.as_deref().map(|b| &b[..]));
    // what every cluster's figures depend on beside its own network and populations
    let mut common = Key::new();
    common.str("clusters 1").str(&world.header["fares"].to_string());
    common.str(&serde_json::json!([fares.local, fares.market, fares.raw]).to_string());
    common.str(&format!("{:?}|{market_files}", files.boundaries));
    let (x, y) = world_frame.to_lonlat(0., 0.);
    let (x1, y1) = world_frame.to_lonlat(1e5, 1e5);
    common.f64s(&[x, y, x1, y1]);
    let mut jobs = vec![];
    for c in &split {
        let sub = subset(&net, c);
        let mut key = common.clone();
        key.net(&sub).u32s(&c.zones.iter().map(|&z| z as u32).collect::<Vec<_>>());
        key.f64s(&c.zones.iter().map(|&z| z as f64).collect::<Vec<_>>());
        for &i in &c.cities {
            key.str(&files.local[i][0]).str(&files.local[i][1]).str(&inputs.packs[i].country);
        }
        let key = key.done();
        let found = kept.iter().find(|k| k.key == key && !k.rows.failed()).cloned();
        jobs.push((c, sub, key, found));
    }
    let todo: Vec<usize> = (0..jobs.len()).filter(|&k| jobs[k].3.is_none()).collect();
    // each cluster solved now's share of the open's rounds: its populations' passes
    let weight = |c: &Cluster| (2 * c.cities.len() + usize::from(c.market())).max(1) as f32;
    let total: f32 = todo.iter().map(|&k| weight(jobs[k].0)).sum();
    let needs_market = todo.iter().any(|&k| !jobs[k].0.cities.is_empty() || jobs[k].0.market());
    if needs_market && boxes.is_some() && composed.is_none() {
        composed = Some(open()?);
    }
    #[cfg(test)]
    SOLVED.with_borrow_mut(|s| s.push(todo.iter().map(|&k| jobs[k].0.clone()).collect()));
    let mut fresh = Fresh { clusters: vec![], composed: None };
    let mut done = Vec::with_capacity(jobs.len());
    let mut start = 0.;
    for (c, sub, key, found) in jobs {
        if let Some(found) = found {
            done.push(found);
            continue;
        }
        let packs: Vec<&LocalPack> = c.cities.iter().map(|&i| &inputs.packs[i]).collect();
        let own: Vec<(String, Frame)> = c.cities.iter().map(|&i| frames[i].clone()).collect();
        let part = if c.market() {
            composed.as_ref().map(|m| {
                let mut p = m.beside();
                p.set_sampled(true);
                #[cfg(test)]
                if crate::regional::FAR_OFF.load(std::sync::atomic::Ordering::Relaxed) {
                    p.set_far_chunks(false);
                }
                p
            })
        } else {
            None
        };
        let share = weight(c) / total;
        let mut forecast = Forecast::default();
        let solved = solve_net(
            &sub,
            &world.header,
            &fares,
            &packs,
            &own,
            &[0, 1, 2, 3, 4],
            || Ok(part),
            Some(&mut forecast),
            Some(&inputs.geo),
            (&|_| true, true),
            (start, share),
        )?;
        start += share;
        let rows = Arc::new(PendingRows::default());
        fresh.clusters.push((Fill(rows.clone()), own, solved));
        done.push(Arc::new(ClusterSolve { key, forecast, rows }));
    }
    super::prof::mark("solve: clusters");
    let mut forecast = Forecast::default();
    forecast.set_parked_before(before);
    for c in &done {
        forecast.absorb(&c.forecast);
    }
    super::prof::mark("solve: clusters' forecasts added up");
    // the trip rows: each cluster solved now's from its populations (a city with no market part
    // reads the composed market, which no network changes), then the network's, the packs' order
    let rows = Arc::new(PendingRows::default());
    let fill = Fill(rows.clone());
    let order: Vec<String> = frames.iter().map(|f| f.0.clone()).collect();
    let parts: Vec<Arc<PendingRows>> = done.iter().map(|c| c.rows.clone()).collect();
    fresh.composed = composed;
    // a failed spawn drops `fill` and the clusters' fills, which tell the waiting lenses
    let _ = std::thread::Builder::new().name("trip-rows".into()).spawn(move || {
        let fresh = fresh;
        let Fresh { clusters, composed } = fresh;
        for (fill, frames, solved) in clusters {
            if frames.is_empty() {
                fill.put(Ok(vec![]));
                continue;
            }
            let market = solved.market.as_ref().or(composed.as_ref());
            let rows = zone_trip_rows(ALL_ZONES, true, &frames, &solved.cities, market);
            fill.put(rows.map(|zones| {
                zones.into_iter().map(|(zone, rows)| (zone, pack_cells(world_frame, &rows).into())).collect()
            }));
        }
        drop(composed);
        let mut all = vec![];
        for part in parts {
            match part.wait() {
                Ok(zones) => all.extend(zones.iter().cloned()),
                Err(e) => return fill.put(Err(e)),
            }
        }
        all.sort_by_key(|(zone, _)| order.iter().position(|o| o == zone));
        fill.put(Ok(all));
    });
    Ok(Solve { forecast, rows, clusters: done })
}
#[cfg(test)]
thread_local! {
    /// The clusters each solve on this thread solved (not kept), for the tests.
    pub(super) static SOLVED: std::cell::RefCell<Vec<Vec<Cluster>>> = const { std::cell::RefCell::new(vec![]) };
}

#[cfg(test)]
mod tests {
    use super::*;
    use trainworld_sim::track::frame::FrameKind;

    /// Two lines of three stations each, `km` apart, and a third line far off.
    fn net(km: f64) -> Net {
        let mut n = Net::default();
        let at = [(0., 0.), (2000., 0.), (4000., 0.), (km * 1000., 0.), (km * 1000. + 2000., 0.), (km * 1000. + 4000., 0.), (900_000., 0.), (902_000., 0.)];
        let f = Frame::new(FrameKind::Equirect, 106.8, -6.2);
        for (i, &(x, y)) in at.iter().enumerate() {
            let (lon, lat) = f.to_lonlat(x, y);
            n.ll.extend([lon, lat]);
            n.xy.extend([x, y]);
            n.nodes.push(100 + i as u32);
            n.upgrades.push(0);
            n.complexes.push(i as u32);
        }
        n.line_ids = vec![7, 8, 9];
        n.counts = vec![3, 3, 2];
        n.stops = vec![0, 1, 2, 3, 4, 5, 6, 7];
        n.reverse = n.stops.clone();
        n.catch_n = vec![0; 8];
        n.tph = vec![6.; 9];
        n.cars = vec![4.; 3];
        n.tram = vec![0; 3];
        n.ferry = vec![0; 3];
        n.times = (0..48).map(|v| v as f32).collect();
        n.hop_km = (0..16).map(|v| v as f32).collect();
        n.base_mul = vec![1.; 16];
        n.rate_mul = vec![1.; 16];
        n
    }
    fn city(lon: f64, lat: f64) -> CityReach {
        CityReach { frame: Frame::new(FrameKind::Equirect, lon, lat), cells: Some([-2000., -2000., 2000., 2000.]) }
    }

    #[test]
    fn far_cities_are_apart_and_unreached_lines_ride_nobody() {
        let n = net(200.);
        let f = Frame::new(FrameKind::Equirect, 106.8, -6.2);
        let (lon, lat) = f.to_lonlat(200_000., 0.);
        let cs = split(&n, &[city(106.8, -6.2), city(lon, lat)], None);
        assert_eq!(cs.len(), 3);
        assert_eq!((cs[0].cities.clone(), cs[0].lines.clone(), cs[0].stations.clone()), (vec![0], vec![0], vec![0, 1, 2]));
        assert_eq!((cs[1].cities.clone(), cs[1].lines.clone()), (vec![1], vec![1]));
        assert_eq!((cs[2].cities.clone(), cs[2].lines.clone(), cs[2].stations.clone()), (vec![], vec![2], vec![6, 7]));
        // a line from one city to the other joins them
        let mut joined = n.clone();
        joined.counts = vec![6, 2];
        joined.line_ids = vec![7, 9];
        let cs = split(&joined, &[city(106.8, -6.2), city(lon, lat)], None);
        assert_eq!(cs[0].cities, vec![0, 1]);
        // and so do stations within a kilometre
        let mut near = net(40.);
        let cs = split(&near, &[city(106.8, -6.2)], None);
        assert_eq!(cs[0].lines, vec![0]);
        near.xy[6] = 4800.;
        let cs = split(&near, &[city(106.8, -6.2)], None);
        assert_eq!(cs[0].lines, vec![0, 1]);
    }

    #[test]
    fn a_market_zone_joins_the_stations_near_it() {
        let n = net(200.);
        let f = Frame::new(FrameKind::Equirect, 106.8, -6.2);
        let (lon, lat) = f.to_lonlat(200_000., 0.);
        let (lon0, lat0) = (106.8, -6.2);
        // zone 5 at the first city, zone 9 at the second, zone 11 far from every station
        let zones = [5., lon0 - 0.01, lat0 - 0.01, lon0 + 0.01, lat0 + 0.01, 9., lon - 0.01, lat - 0.01, lon + 0.01, lat + 0.01, 11., 0., 0., 0.1, 0.1];
        let cs = split(&n, &[city(106.8, -6.2)], Some(&zones));
        assert_eq!(cs.len(), 3);
        assert_eq!((cs[0].cities.clone(), cs[0].zones.clone()), (vec![0], vec![5]));
        assert_eq!((cs[1].cities.clone(), cs[1].zones.clone(), cs[1].lines.clone()), (vec![], vec![9], vec![1]));
        assert_eq!(cs[2].lines, vec![2]);
    }

    #[test]
    fn a_subset_keeps_its_lines_figures() {
        let mut n = net(200.);
        n.span = (0..80).map(|v| 1. + v as f32).collect();
        n.passages = vec![3, 5, 0, 2];
        n.complexes[4] = 3;
        let c = Cluster { cities: vec![], zones: vec![], stations: vec![3, 4, 5], lines: vec![1] };
        let s = subset(&n, &c);
        assert_eq!(s.line_ids, vec![8]);
        assert_eq!(s.stops, vec![0, 1, 2]);
        assert_eq!(s.nodes, vec![103, 104, 105]);
        assert_eq!(s.complexes, vec![0, 0, 2]);
        assert_eq!(s.passages, vec![0, 2]);
        assert_eq!(s.times, n.times[18..36]);
        assert_eq!(s.hop_km, n.hop_km[6..12]);
        // per period, its route nodes
        let want: Vec<f32> = (0..5).flat_map(|q| n.span[16 * q + 6..16 * q + 12].to_vec()).collect();
        assert_eq!(s.span, want);
    }

    /// The largest gap between `a` and `b`'s figures over the larger, and the figures' sum.
    fn largest_gap(a: &Forecast, b: &Forecast) -> (f64, f64) {
        let mb: std::collections::BTreeMap<_, _> = b.figures().into_iter().collect();
        let (mut gap, mut sum) = (0f64, 0f64);
        for (k, x) in a.figures() {
            let y = mb.get(&k).copied().unwrap_or(0.);
            sum += x.abs();
            if x != y {
                gap = gap.max((x - y).abs() / x.abs().max(y.abs()));
            }
        }
        (gap, sum)
    }
    /// How far `a` is from `b` where it counts: the day's trips, the boardings a day in all, and
    /// per line with 1,000 boardings a day or more the largest and the median gap in its boardings.
    fn line_gaps(a: &Forecast, b: &Forecast) -> String {
        let (da, db) = (a.day_boardings(), b.day_boardings());
        let total = |d: &std::collections::BTreeMap<u32, Vec<f64>>| d.values().flatten().sum::<f64>();
        let mut gaps: Vec<(f64, u32)> = db
            .iter()
            .filter_map(|(id, v)| {
                let w: f64 = v.iter().sum();
                let x: f64 = da.get(id).map_or(0., |v| v.iter().sum());
                (w >= 1000.).then(|| ((x - w).abs() / w, *id))
            })
            .collect();
        gaps.sort_by(|x, y| x.0.total_cmp(&y.0));
        let (ta, tb) = (total(&da), total(&db));
        let trips = |f: &Forecast| f.figures().into_iter().find(|(k, _)| k == "trips[6]").map_or(0., |x| x.1);
        format!(
            "boardings a day {ta:.0} vs {tb:.0} ({:+.4}%), trips {:+.4}%, {} lines: largest gap {:.4}% (line {}), median {:.4}%",
            100. * (ta / tb - 1.),
            100. * (trips(a) / trips(b) - 1.),
            gaps.len(),
            100. * gaps.last().map_or(0., |g| g.0),
            gaps.last().map_or(0, |g| g.1),
            100. * gaps.get(gaps.len() / 2).map_or(0., |g| g.0),
        )
    }
    /// `save` opened with the packs' streets, as `Inputs::solved` hands it on.
    fn opened(inputs: &Inputs, save: &[u8]) -> World {
        let mut world = World::open(save).unwrap();
        super::super::install_streets(&mut world, &inputs.packs).unwrap();
        world
    }
    /// `a` and `b`'s figures, by name, apart by more than a ten-thousandth (and 0.01): none.
    pub(in crate::demand) fn differences(a: &Forecast, b: &Forecast) -> Vec<String> {
        let (a, b) = (a.figures(), b.figures());
        let (ma, mb): (std::collections::BTreeMap<_, _>, std::collections::BTreeMap<_, _>) =
            (a.into_iter().collect(), b.into_iter().collect());
        let mut out = vec![];
        for k in ma.keys().chain(mb.keys()).collect::<std::collections::BTreeSet<_>>() {
            let (x, y) = (ma.get(k).copied().unwrap_or(0.), mb.get(k).copied().unwrap_or(0.));
            if (x - y).abs() > 1e-4 * x.abs().max(y.abs()) + 1e-2 {
                out.push(format!("{k}: {x} vs {y}"));
            }
        }
        out
    }

    /// Three cities 150 km apart, each with a line, and a line no city reaches: the files of their
    /// packs and the save.
    struct Three {
        dir: std::path::PathBuf,
        world: World,
        clock: f64,
        inputs: Inputs,
    }
    impl Three {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("clusters-{name}-{}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            let mut world = World::workshop();
            let clock = world.header["clock"].as_f64().unwrap();
            let mut local = vec![];
            for (i, id) in ["aaa", "bbb", "ccc"].iter().enumerate() {
                let x = 150_000. * i as f64;
                world.build_path(&[[x - 2500., 0.], [x, 300.], [x + 2500., 600.]], &format!("Line {id}"), clock).unwrap();
                let ll = world.api.to_lonlat(x, 300.);
                let (h, c) = super::super::tests::zone_pack(id, ll[0], ll[1]);
                let (hp, cp) = (dir.join(format!("{id}.json")), dir.join(format!("{id}.bin")));
                std::fs::write(&hp, h).unwrap();
                std::fs::write(&cp, c).unwrap();
                local.push([hp.display().to_string(), cp.display().to_string()]);
            }
            world.build_service([0., 80_000.], [3000., 80_600.], "Nobody", clock).unwrap();
            let files: super::super::DemandFiles =
                serde_json::from_value(serde_json::json!({"local": local, "markets": []})).unwrap();
            let inputs = files.read().unwrap();
            Three { dir, world, clock, inputs }
        }
        fn save(&self) -> Vec<u8> {
            self.world.save(self.clock).unwrap()
        }
        /// One solve of the whole network, as before the clusters.
        fn whole(&self, save: &[u8]) -> (Forecast, super::super::ZoneRows) {
            let mut f = Forecast::default();
            let mut rows = vec![];
            super::super::solve(save, &self.inputs.packs, &[0, 1, 2, 3, 4], None, Some(&mut f), Some(&self.inputs.geo), Some(super::super::TripRows::Into(ALL_ZONES, true, &mut rows))).unwrap();
            (f, rows)
        }
    }
    impl Drop for Three {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }
    fn assert_rows(clustered: &Solve, whole: &super::super::ZoneRows, frame: Frame) {
        let rows = clustered.rows.wait().unwrap();
        assert_eq!(rows.iter().map(|r| r.0.clone()).collect::<Vec<_>>(), whole.iter().map(|r| r.0.clone()).collect::<Vec<_>>());
        for ((zone, got), (_, want)) in rows.iter().zip(whole) {
            let want = pack_cells(frame, want);
            assert_eq!(got.len(), want.len(), "{zone}");
            let bad = got.iter().zip(&want).filter(|(a, b)| (*a - *b).abs() > 1e-4 * a.abs().max(b.abs()) + 1e-3).count();
            assert_eq!(bad, 0, "{zone}: {bad} of {} figures differ", want.len());
        }
    }

    #[test]
    fn touched_clusters_alone_solve_again_as_the_whole_network_would() {
        let mut t = Three::new("touched");
        let save = t.save();
        let frame = t.world.api.world().net.frame();
        SOLVED.with_borrow_mut(Vec::clear);
        let first = solve(&t.inputs, &mut opened(&t.inputs, &save), &[], Default::default()).unwrap();
        // every city on its own, and the line nobody reaches
        let solved = SOLVED.with_borrow(|s| s[0].clone());
        assert_eq!(solved.iter().map(|c| (c.cities.clone(), c.lines.len())).collect::<Vec<_>>(), [(vec![0], 1), (vec![1], 1), (vec![2], 1), (vec![], 1)]);
        let (whole, rows) = t.whole(&save);
        let diff = differences(&first.forecast, &whole);
        assert!(diff.is_empty(), "{} differ: {:#?}", diff.len(), &diff[..diff.len().min(20)]);
        assert!(whole.figures().len() > 1000);
        let (gap, sum) = largest_gap(&first.forecast, &whole);
        eprintln!("cold: {} figures, sum {sum:.0}, largest relative gap {gap:e}", whole.figures().len());
        assert!(sum > 1e4, "riders");
        assert_rows(&first, &rows, frame);
        // the same network again: nothing solved
        let again = solve(&t.inputs, &mut opened(&t.inputs, &save), &first.clusters, Default::default()).unwrap();
        assert_eq!(SOLVED.with_borrow(|s| s[1].len()), 0);
        assert!(differences(&again.forecast, &whole).is_empty());
        // a new line in the second city: its cluster alone solves again
        t.world.build_path(&[[150_000., -3000.], [151_000., -1000.], [152_000., 1000.]], "More bbb", t.clock).unwrap();
        let edited = t.save();
        let second = solve(&t.inputs, &mut opened(&t.inputs, &edited), &first.clusters, Default::default()).unwrap();
        let solved = SOLVED.with_borrow(|s| s[2].clone());
        assert_eq!(solved.iter().map(|c| (c.cities.clone(), c.lines.len())).collect::<Vec<_>>(), [(vec![1], 2)]);
        let (whole, rows) = t.whole(&edited);
        let diff = differences(&second.forecast, &whole);
        assert!(diff.is_empty(), "{} differ: {:#?}", diff.len(), &diff[..diff.len().min(20)]);
        let (gap, sum) = largest_gap(&second.forecast, &whole);
        eprintln!("after the edit: sum {sum:.0}, largest relative gap {gap:e}");
        assert_rows(&second, &rows, frame);
        // and the forecast differs from the first network's where the edit was
        assert!(!differences(&second.forecast, &first.forecast).is_empty());
    }

    /// A synthetic zone pack `id` of `side`² cells 324 m apart around `lon`, `lat` (as the tests'
    /// `zone_pack`, larger).
    fn city_pack(id: &str, lon: f64, lat: f64, side: usize) -> (String, Vec<u8>) {
        use trainworld_sim::demand::pack;
        let (mut x, mut y, mut pop, mut jobs, mut h3) = (vec![], vec![], vec![], vec![], vec![]);
        let mid = (side as f32 - 1.) / 2.;
        for i in 0..side {
            for j in 0..side {
                let (dx, dy) = (i as f32 - mid, j as f32 - mid);
                x.push(324. * dx);
                y.push(324. * dy);
                let r = dx.hypot(dy) / (side as f32 / 15.);
                pop.push(2000. / (1. + r));
                jobs.push(if r < 3. { 3000. / (1. + r) } else { 50. });
                h3.push(1 + (side * i + j) as u64);
            }
        }
        let city = pack::City { name: id.into(), h3, x, y, pop, jobs, region: vec![], gravity: None };
        let (header, mut bin) = pack::write(&city);
        let mut h: serde_json::Value = serde_json::from_str(&header).unwrap();
        for name in ["errand_jobs", "leisure_jobs"] {
            let offset = bin.len();
            bin.extend(city.jobs.iter().flat_map(|v| v.to_le_bytes()));
            h["arrays"].as_array_mut().unwrap().push(serde_json::json!({"name":name,"dtype":"f32","per":"cell","count":city.jobs.len(),"offset":offset}));
        }
        h["city"] = id.into();
        h["country"] = "ID".into();
        h["origin"] = serde_json::json!({"lon":lon,"lat":lat});
        (h.to_string(), bin)
    }

    /// Re-solve time after an edit in one city of a big network, the whole network (before T-326
    /// on Android) against its clusters: the bundled Seluruh Indonesia scenario (`indo.save`), a
    /// city pack at each of up to WORLD_BENCH_CITIES (default 16) places of its stations at least
    /// 80 km apart (synthetic, WORLD_BENCH_SIDE² cells, default 48²), Jakarta's real pack where
    /// WORLD_JAK_PACK names a folder with jak.json and jak.bin. Checks the clustered forecast
    /// against the whole one too.
    ///
    /// `cargo test --release --lib clusters_bench -- --ignored --nocapture`
    #[test]
    #[ignore = "a benchmark: minutes"]
    fn clusters_bench() {
        use std::time::Instant;
        let save = super::super::open_bench::scenario(&std::env::var("WORLD_BENCH_SCENARIO").unwrap_or_else(|_| "indo".into()));
        let cities: usize = std::env::var("WORLD_BENCH_CITIES").ok().and_then(|v| v.parse().ok()).unwrap_or(16);
        let side: usize = std::env::var("WORLD_BENCH_SIDE").ok().and_then(|v| v.parse().ok()).unwrap_or(48);
        let dir = std::env::temp_dir().join(format!("clusters-bench-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut world = World::open(&save).unwrap();
        let clock = world.header["clock"].as_f64().unwrap();
        let fares = super::super::super::fares::Fares::read(&world.header["fares"], "ID");
        let net = network(&mut world.api, &world.header, &fares, &Default::default()).unwrap();
        eprintln!("network: {} lines, {} stations, {} stops", net.counts.len(), net.stations(), net.stops.len());
        let mut local = vec![];
        let mut sites: Vec<(f64, f64, f64, f64)> = vec![];
        let far = |sites: &[(f64, f64, f64, f64)], x: f64, y: f64| sites.iter().all(|s| (s.0 - x).hypot(s.1 - y) >= 80_000.);
        if let Ok(jak) = std::env::var("WORLD_JAK_PACK") {
            let jak = std::path::Path::new(&jak);
            let h: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(jak.join("jak.json")).unwrap()).unwrap();
            let (lon, lat) = (h["origin"]["lon"].as_f64().unwrap(), h["origin"]["lat"].as_f64().unwrap());
            let xy = world.api.from_lonlat(lon, lat);
            sites.push((xy[0], xy[1], lon, lat));
            local.push([jak.join("jak.json").display().to_string(), jak.join("jak.bin").display().to_string()]);
        }
        // the stations' groups by lines alone: a city in each group first, then more by distance
        let mut groups = Joins((0..net.stations()).collect());
        let mut at = 0;
        for &n in &net.counts {
            for k in at + 1..at + n as usize {
                groups.join(net.stops[k - 1] as usize, net.stops[k] as usize);
            }
            at += n as usize;
        }
        let mut seen = std::collections::HashSet::new();
        let firsts: Vec<usize> = (0..net.stations()).filter(|&s| seen.insert(groups.find(s))).collect();
        eprintln!("{} groups of stations joined by lines", firsts.len());
        for s in firsts.into_iter().chain(0..net.stations()) {
            if sites.len() >= cities {
                break;
            }
            let (x, y) = (net.xy[2 * s], net.xy[2 * s + 1]);
            if far(&sites, x, y) {
                let (lon, lat) = (net.ll[2 * s], net.ll[2 * s + 1]);
                let id = format!("c{:02}", sites.len());
                let (h, c) = city_pack(&id, lon, lat, side);
                let (hp, cp) = (dir.join(format!("{id}.json")), dir.join(format!("{id}.bin")));
                std::fs::write(&hp, h).unwrap();
                std::fs::write(&cp, c).unwrap();
                local.push([hp.display().to_string(), cp.display().to_string()]);
                sites.push((x, y, lon, lat));
            }
        }
        // WORLD_CITY_DATA and WORLD_MARKET_INDEX: the real packs and market instead, as
        // `NativeRidership.inputs` asks for them (`open_bench::manifest`, home WORLD_HOME or jak)
        let files: super::super::DemandFiles = match std::env::var("WORLD_CITY_DATA") {
            Ok(data) => super::super::open_bench::manifest(&save, &data, &std::env::var("WORLD_HOME").unwrap_or_else(|_| "jak".into())),
            Err(_) => serde_json::from_value(serde_json::json!({"local": local, "markets": []})).unwrap(),
        };
        let t = Instant::now();
        let inputs = files.read().unwrap();
        eprintln!("inputs read in {:.2?}: {} local packs, {} market zones", t.elapsed(), inputs.packs.len(), inputs.markets.len());
        let zone_ids: Vec<&str> = inputs.markets.iter().map(String::as_str).collect();
        let market = (!zone_ids.is_empty()).then_some((inputs.index.as_slice(), inputs.drives.as_slice(), &zone_ids[..]));
        if std::env::var("WORLD_BENCH_FAR_OFF").is_ok() {
            crate::regional::FAR_OFF.store(true, std::sync::atomic::Ordering::Relaxed);
        }
        // with the market, its far place pairs are dealt over the served zones of each part
        // (`solved_pairs`), so the parts' figures match the whole's only on average
        let strict = inputs.markets.is_empty() || std::env::var("WORLD_BENCH_FAR_OFF").is_ok();
        let report = |diff: &[String], strict: bool| {
            eprintln!("{} figures differ past 1e-4{}", diff.len(), if diff.is_empty() { "" } else { ":" });
            for d in diff.iter().take(5) {
                eprintln!("  {d}");
            }
            if let Ok(path) = std::env::var("WORLD_BENCH_DIFFS") {
                let _ = std::fs::write(path, diff.join("\n"));
            }
            assert!(!strict || diff.is_empty());
        };
        let whole = |save: &[u8]| {
            let t = Instant::now();
            let mut f = Forecast::default();
            // as `Inputs::solved` solved it: every period kept for the trip rows
            let mut rows = vec![];
            super::super::solve(save, &inputs.packs, &[0, 1, 2, 3, 4], market, Some(&mut f), Some(&inputs.geo), Some(super::super::TripRows::Into(ALL_ZONES, true, &mut rows))).unwrap();
            (f, t.elapsed())
        };
        let (f0, t_whole0) = whole(&save);
        SOLVED.with_borrow_mut(Vec::clear);
        let t = Instant::now();
        let cold = solve(&inputs, &mut opened(&inputs, &save), &[], Default::default()).unwrap();
        let t_cold = t.elapsed();
        cold.rows.wait().unwrap();
        let split = SOLVED.with_borrow(|s| s[0].clone());
        eprintln!("{} cities ({} cells each synthetic), {} clusters (cities, lines, market zones): {:?}", inputs.packs.len(), side * side, split.len(), split.iter().map(|c| (c.cities.len(), c.lines.len(), c.zones.len())).collect::<Vec<_>>());
        let (gap, sum) = largest_gap(&cold.forecast, &f0);
        eprintln!("whole solve {t_whole0:.2?}; clusters from cold {t_cold:.2?}; figures sum {sum:.0}, largest relative gap {gap:e}");
        if std::env::var("WORLD_BENCH_ACCESS").is_ok() && !inputs.markets.is_empty() {
            // the market's own access lists on the whole network against the split's market zones
            let mut m = crate::regional::open(&inputs.index, &inputs.drives, &zone_ids).unwrap();
            let fares = super::super::super::fares::Fares::read(&world.header["fares"], &inputs.packs[0].country);
            let mut w = opened(&inputs, &save);
            let net = network(&mut w.api, &w.header, &fares, &Default::default()).unwrap();
            super::super::set_market(&mut m, &net, &fares).unwrap();
            let boxes = m.zone_boxes();
            let mut seen: std::collections::BTreeMap<u32, Vec<usize>> = Default::default();
            for (k, c) in split.iter().enumerate() {
                let mut mask = vec![0u8; net.stations()];
                for &s in &c.stations {
                    mask[s] = 1;
                }
                let zones = m.zones_at(&mask);
                let mine: std::collections::BTreeSet<u64> = c.zones.iter().copied().collect();
                let extra: Vec<u64> = zones.iter().map(|&z| boxes[5 * z as usize] as u64).filter(|g| !mine.contains(g)).collect();
                eprintln!("cluster {k}: {} zones reach its stations, {} in the split, {} not: {:?}", zones.len(), mine.len(), extra.len(), &extra[..extra.len().min(10)]);
                for z in zones {
                    seen.entry(z).or_default().push(k);
                }
            }
            let shared: Vec<_> = seen.iter().filter(|(_, v)| v.len() > 1).collect();
            eprintln!("zones reaching stations of two clusters or more: {} {:?}", shared.len(), &shared[..shared.len().min(10)]);
        }
        let diff = differences(&cold.forecast, &f0);
        eprintln!("cold: {}", line_gaps(&cold.forecast, &f0));
        report(&diff, strict);
        // an edit in a city cluster with lines (WORLD_BENCH_EDIT: `small`, the default, or `large`):
        // a new short service beside its first station
        let with_lines = split.iter().enumerate().filter(|(_, c)| !c.cities.is_empty() && !c.lines.is_empty());
        let (k, c) = if std::env::var("WORLD_BENCH_EDIT").as_deref() == Ok("large") {
            with_lines.max_by_key(|(_, c)| c.lines.len()).unwrap()
        } else {
            with_lines.min_by_key(|(_, c)| c.lines.len()).unwrap()
        };
        let s = c.stations[0];
        let (x, y) = (net.xy[2 * s], net.xy[2 * s + 1]);
        let built = [(600., 600.), (-600., 600.), (600., -600.), (-600., -600.), (1500., 0.), (0., 1500.)].iter().any(|&(dx, dy)| {
            world.build_path(&[[x + dx, y + dy], [x + 3. * dx, y + 3. * dy], [x + 5. * dx, y + 5. * dy]], "Bench edit", clock).is_ok()
        });
        assert!(built, "no room for the edit");
        let edited = world.save(clock).unwrap();
        let (f1, t_whole1) = whole(&edited);
        // as `Inputs::solved` after an edit: the caller's world opened, the packs' streets
        // installed in it, then the clusters
        let t = Instant::now();
        let mut world = World::open(&edited).unwrap();
        let t_open = t.elapsed();
        let t = Instant::now();
        super::super::install_streets(&mut world, &inputs.packs).unwrap();
        let t_streets = t.elapsed();
        let t = Instant::now();
        super::super::prof::start();
        let after = solve(&inputs, &mut world, &cold.clusters, Default::default()).unwrap();
        let t_after = t.elapsed();
        eprintln!("caller's World::open {t_open:.2?}, streets of every pack {t_streets:.2?}, clusters {t_after:.2?}");
        for (stage, ms) in super::super::prof::take() {
            eprintln!("  {ms:9.1} ms  {stage}");
        }
        after.rows.wait().unwrap();
        let again = SOLVED.with_borrow(|s| s[1].clone());
        let (gap, sum) = largest_gap(&after.forecast, &f1);
        eprintln!("edit in cluster {k} ({} lines, cities {:?}): whole re-solve {t_whole1:.2?}, clusters re-solve {t_after:.2?} ({} cluster(s) solved: {:?}); figures sum {sum:.0}, largest relative gap {gap:e}", c.lines.len(), c.cities, again.len(), again.iter().map(|c| (c.cities.clone(), c.lines.len())).collect::<Vec<_>>());
        let diff = differences(&after.forecast, &f1);
        eprintln!("after the edit: {}", line_gaps(&after.forecast, &f1));
        report(&diff, strict);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The zone plan (`demand_zones::plan`) of WORLD_BENCH_SCENARIO (default `indo`) with the
    /// boundaries in WORLD_CITY_DATA, as `NativeRidership.inputs` asks for it: the packs to fetch.
    #[test]
    #[ignore = "a tool: prints the zone plan"]
    fn print_plan() {
        let save = super::super::open_bench::scenario(&std::env::var("WORLD_BENCH_SCENARIO").unwrap_or_else(|_| "indo".into()));
        let dir = std::env::var("WORLD_CITY_DATA").unwrap();
        println!("PLAN {}", crate::demand_zones::plan(&save, std::path::Path::new(&dir)).unwrap());
    }
}
