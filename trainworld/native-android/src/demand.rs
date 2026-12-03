//! Commute assignment for a snapshot of the native editor. A background thread owns both
//! the snapshot and solver so advancing trains and editing the live track stay independent.
use super::World;
use jni::{
    objects::{JByteArray, JClass, JString},
    sys::{jint, jstring},
    JNIEnv,
};
use serde_json::{json, Value};
use std::collections::{BTreeSet, HashMap};
use trainworld_sim::{
    demand::api::DemandApi,
    track::frame::{Frame, FrameKind},
};

/// Stage timings of the calling thread, for `open_bench` (no-ops outside tests).
#[cfg(test)]
pub(super) mod prof {
    use std::{cell::RefCell, time::Instant};
    thread_local! { pub static LOG: RefCell<Option<(Instant, Vec<(String, f64)>)>> = const { RefCell::new(None) }; }
    pub fn start() { LOG.with_borrow_mut(|l| *l = Some((Instant::now(), vec![]))); }
    pub fn mark(name: &str) {
        LOG.with_borrow_mut(|l| if let Some((t, v)) = l.as_mut() {
            v.push((name.into(), t.elapsed().as_secs_f64() * 1e3));
            *t = Instant::now();
        });
    }
    pub fn take() -> Vec<(String, f64)> { LOG.with_borrow_mut(|l| l.take().map(|x| x.1).unwrap_or_default()) }
}
#[cfg(not(test))]
mod prof {
    #[inline(always)]
    pub fn mark(_: &str) {}
}

const ATTRACTIONS: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/attractions.bin"));

fn attractions(city: &str, frame: &Frame) -> Vec<f32> {
    let Some([w, s, e, n]) = super::demand_zones::bounds(city) else {
        return vec![];
    };
    let dy = 1000. / 111_320.;
    let dx = dy / s.abs().max(n.abs()).min(85.).to_radians().cos();
    let mut sites = Vec::new();
    for row in ATTRACTIONS.chunks_exact(24) {
        let value = |i: usize| f64::from_le_bytes(row[i..i + 8].try_into().unwrap());
        let (lon, lat) = (value(0), value(8));
        if lon >= w - dx && lon <= e + dx && lat >= s - dy && lat <= n + dy {
            let (x, y) = frame.from_lonlat(lon, lat);
            sites.extend([x as f32, y as f32, value(16) as f32]);
        }
    }
    sites
}

type MarketInput<'a> = (&'a [u8], &'a [u8], &'a [&'a str]);
struct LocalPack {
    header: String,
    cells: Vec<u8>,
    country: String,
}

fn commute(
    save: &[u8],
    packs: &[LocalPack],
    period: usize,
    market_input: Option<MarketInput>,
) -> Result<Value, String> {
    Ok(solve(save, packs, &[period], market_input, None, None, None)?.remove(0))
}

type Everyday = trainworld_sim::demand::everyday::EverydayApi;
type Intercity = trainworld_sim::demand::intercity::IntercityApi;
type Slots = Vec<(
    trainworld_sim::demand::api::CommuteSlot,
    trainworld_sim::demand::everyday::EverydaySlot,
)>;

/// How far the forecast of the clock's open (`SimulationEngine.openProgress`) has come, 0 to 1, as
/// f32 bits: the populations' rounds done over all of them, the setup before and the account after
/// each a small part.
static OPEN_PROGRESS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
/// The share of the open before the periods' rounds start (files, the solvers and the market).
const SETUP_SHARE: f32 = 0.1;
/// The share of the open after the rounds (the account).
const ACCOUNT_SHARE: f32 = 0.05;
thread_local! {
    /// Whether this thread's solve is the clock's open, which reports into `OPEN_PROGRESS`.
    static REPORT_OPEN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}
/// Whether a clock's open waits for the solve cache. The solve it needs is often already running for
/// something else opened with the world (the map's layers, a train preview, the achievements), which
/// holds the cache while the open waits and then reads its result: that solve reports too then, or
/// the percent stood still for minutes (Seluruh Indonesia).
static OPEN_WAITING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// Whether a solve holding the cache (`Inputs::solved`) runs now: the one an open can wait for.
static CACHE_SOLVING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// Whether the open waits for the solve running now (see `OPEN_WAITING`).
fn followed() -> bool {
    use std::sync::atomic::Ordering::Relaxed;
    CACHE_SOLVING.load(Relaxed) && OPEN_WAITING.load(Relaxed)
}
/// Whether a solve here reports into `OPEN_PROGRESS`.
fn reports() -> bool {
    REPORT_OPEN.get() || followed()
}
/// Sets a flag for as long as it lives.
struct Raised(&'static std::sync::atomic::AtomicBool);
impl Raised {
    fn new(flag: &'static std::sync::atomic::AtomicBool, on: bool) -> Option<Self> {
        on.then(|| {
            flag.store(true, std::sync::atomic::Ordering::Relaxed);
            Self(flag)
        })
    }
}
impl Drop for Raised {
    fn drop(&mut self) {
        self.0.store(false, std::sync::atomic::Ordering::Relaxed);
    }
}
/// Runs `f` (the clock's open on this thread) with its solve reporting into `OPEN_PROGRESS`,
/// from 0 to 1.
pub(super) fn reporting_open<R>(f: impl FnOnce() -> R) -> R {
    set_open_progress(0.);
    REPORT_OPEN.set(true);
    struct Done;
    impl Drop for Done {
        fn drop(&mut self) {
            REPORT_OPEN.set(false);
        }
    }
    let _done = Done;
    let r = f();
    set_open_progress(1.);
    r
}
/// A step of the clock's open before its rounds (files read, streets in, the solvers built), so the
/// percent moves while a big world (Seluruh Indonesia: ±1 min) sets up rather than standing still;
/// only on the open's own thread and never backwards.
pub(super) fn open_stage(f: f32) {
    if reports() {
        raise_open_progress(f);
    }
}
/// `OPEN_PROGRESS` up to `f`, never down: the populations' passes tick from several threads at once.
fn raise_open_progress(f: f32) {
    // non-negative f32s order as their bits do
    OPEN_PROGRESS.fetch_max(f.clamp(0., 1.).to_bits(), std::sync::atomic::Ordering::Relaxed);
}
pub(super) fn open_progress() -> f32 {
    f32::from_bits(OPEN_PROGRESS.load(std::sync::atomic::Ordering::Relaxed))
}
pub(super) fn set_open_progress(f: f32) {
    OPEN_PROGRESS.store(f.clamp(0., 1.).to_bits(), std::sync::atomic::Ordering::Relaxed);
}
/// Counts the rounds of a solve into `OPEN_PROGRESS` (only the clock's forecast reports one).
struct Rounds {
    done: std::sync::atomic::AtomicUsize,
    total: usize,
    report: bool,
    /// the share of the open's rounds this solve is: start, length (a demand cluster's)
    share: (f32, f32),
}
impl Rounds {
    fn tick(&self) {
        let done = self.done.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
        if (self.report || followed()) && self.total > 0 {
            let f = self.share.0 + self.share.1 * done.min(self.total) as f32 / self.total as f32;
            raise_open_progress(SETUP_SHARE + (1. - SETUP_SHARE - ACCOUNT_SHARE) * f);
        }
    }
}

/// At most `permits` populations' passes at once (the device's cores, up to 8), however many
/// periods run: the threads beyond wait rather than share the cores and hold their working memory.
struct Gate {
    free: std::sync::Mutex<usize>,
    freed: std::sync::Condvar,
}
impl Gate {
    fn new(permits: usize) -> Self {
        Gate { free: std::sync::Mutex::new(permits.max(1)), freed: std::sync::Condvar::new() }
    }
    fn run<R>(&self, f: impl FnOnce() -> R) -> R {
        let mut free = self.free.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        while *free == 0 {
            free = self.freed.wait(free).unwrap_or_else(std::sync::PoisonError::into_inner);
        }
        *free -= 1;
        drop(free);
        struct Back<'a>(&'a Gate);
        impl Drop for Back<'_> {
            fn drop(&mut self) {
                *self.0.free.lock().unwrap_or_else(std::sync::PoisonError::into_inner) += 1;
                self.0.freed.notify_one();
            }
        }
        let _back = Back(self);
        f()
    }
}
/// The threads a solve works its periods on: the device's cores, at most 8.
fn solve_threads() -> usize {
    #[cfg(test)]
    if let Some(n) = std::env::var("WORLD_SOLVE_THREADS").ok().and_then(|v| v.parse().ok()) {
        return n;
    }
    std::thread::available_parallelism().map_or(1, |n| n.get()).min(8)
}

/// One round of the regional market's period `.0` (round `.1` on the frozen loads `.2`), asked of
/// the thread holding the market; it answers whether the round went and the market's loads after
/// it (segments, boardings, alightings).
type MarketAsk = (usize, usize, Vec<f32>, std::sync::mpsc::Sender<(bool, Vec<f32>)>);

/// Round `round` of one period's populations (each city's commuters, then its everyday outings,
/// and the market), all on the same frozen load `load`; the market's loads after it, empty without
/// a market. The commuters run here and the outings beside them, as the web's workers do.
#[allow(clippy::too_many_arguments)]
fn advance(
    cities: &[(DemandApi, Everyday)],
    slots: &mut Slots,
    market: Option<&std::sync::mpsc::Sender<MarketAsk>>,
    gate: &Gate,
    rounds: &Rounds,
    period: usize,
    round: usize,
    load: &[f32],
) -> Option<Vec<f32>> {
    let answer = market.map(|ask| {
        let (tx, rx) = std::sync::mpsc::channel();
        let sent = ask.send((period, round, load.to_vec(), tx)).is_ok();
        (sent, rx)
    });
    let (work, outings): (Vec<_>, Vec<_>) = slots.iter_mut().map(|(c, e)| (c, e)).unzip();
    let (a, b) = std::thread::scope(|scope| {
        let everyday = scope.spawn(|| {
            gate.run(|| {
                cities.iter().zip(outings).all(|((_, e), s)| {
                    let ok = match round {
                        0 => e.solve_slot(s),
                        4 => e.cap_slot(s, load),
                        _ => e.crowd_slot(s, load),
                    };
                    rounds.tick();
                    ok
                })
            })
        });
        let a = gate.run(|| {
            cities.iter().zip(work).all(|((c, _), s)| {
                let ok = match round {
                    0 => c.solve_slot(s),
                    4 => c.cap_slot(s, load),
                    _ => c.crowd_slot(s, load),
                };
                rounds.tick();
                ok
            })
        });
        (a, everyday.join().unwrap_or(false))
    });
    let regional = match answer {
        None => Some(vec![]),
        Some((true, rx)) => rx.recv().ok().and_then(|(ok, loads)| ok.then_some(loads)),
        Some((false, _)) => None,
    };
    (a && b).then_some(regional?)
}

/// What one period's rounds leave for its accounts: the boardings before crowding, those of the
/// last crowding round, and its populations' slots.
struct PeriodRun {
    free_board: Vec<f32>,
    rounds_board: Vec<f32>,
}

/// Period `period`'s rounds, as the web's worker runs them: the free-flow solve, three crowding
/// rounds and the capacity cut, every population seeing the same frozen load each round.
fn run_period(
    cities: &[(DemandApi, Everyday)],
    slots: &mut Slots,
    market: Option<&std::sync::mpsc::Sender<MarketAsk>>,
    gate: &Gate,
    rounds: &Rounds,
    period: usize,
) -> Result<PeriodRun, String> {
    let Some(mut regional) = advance(cities, slots, market, gate, rounds, period, 0, &[]) else {
        return Err("Periode perjalanan tidak tersedia".into());
    };
    // Match the web worker's three rounds: freeze the combined loads before advancing
    // either population, since each shares the same seats and boarding capacity.
    let mut free_board = Vec::new();
    let mut rounds_board = Vec::new();
    for round in 0..=3 {
        let mut frozen = Vec::<f32>::new();
        for (work, outings) in slots.iter() {
            let combined = work.loads().map_or(vec![], |l| l.concat());
            let everyday = outings.loads().map_or(vec![], |l| l.concat());
            if frozen.is_empty() {
                frozen.resize(combined.len(), 0.);
            }
            if combined.len() != frozen.len() || everyday.len() != frozen.len() {
                return Err("Susunan ruas perjalanan berbeda".into());
            }
            for ((total, a), b) in frozen.iter_mut().zip(combined).zip(everyday) {
                *total += a;
                *total += b;
            }
        }
        if market.is_some() {
            if regional.len() != frozen.len() {
                return Err("Susunan jaringan regional berbeda".into());
            }
            for (f, x) in frozen.iter_mut().zip(&regional) {
                *f += x;
            }
        }
        let nodes = frozen.len() / 3;
        let board = &frozen[nodes..2 * nodes];
        if round == 0 {
            free_board.extend_from_slice(board);
        }
        if round == 3 {
            // The web accounts for passengers who would have boarded without crowding.
            let arrivals = free_board
                .iter()
                .zip(board)
                .map(|(free, last)| free.max(*last))
                .collect::<Vec<_>>();
            rounds_board.extend_from_slice(board);
            free_board = arrivals;
            frozen.extend(&free_board);
            if advance(cities, slots, market, gate, rounds, period, 4, &frozen).is_none() {
                return Err("Susunan kapasitas akhir berbeda".into());
            }
            break;
        }
        let Some(next) = advance(cities, slots, market, gate, rounds, period, round + 1, &frozen) else {
            return Err("Perhitungan kapasitas tidak tersedia".into());
        };
        regional = next;
    }
    Ok(PeriodRun { free_board, rounds_board })
}

/// Every period of `periods` run at once (`run_period`, the populations' passes held to
/// `solve_threads` at a time), the market's rounds on this thread, which holds it; each period's
/// result in `periods`' order. Each population's figures are those of the periods run one after
/// the other to the bit: a period's rounds read only its own state and the same frozen loads.
fn run_periods(
    cities: &mut [(DemandApi, Everyday)],
    mut market: Option<&mut Intercity>,
    periods: &[usize],
    report: bool,
    share: (f32, f32),
) -> Vec<(Result<PeriodRun, String>, Slots)> {
    let gate = Gate::new(solve_threads());
    // Progress per population pass (each city's commuters and outings) and per market round, not
    // per whole round: a big world's first round (the free-flow solve of every city and the
    // intercity market) took a minute with the clock's percent standing at 10%.
    let rounds = Rounds {
        done: 0.into(),
        total: 5 * periods.len() * (2 * cities.len() + usize::from(market.is_some())),
        report,
        share,
    };
    let mut held: Vec<Slots> = periods
        .iter()
        .map(|&q| {
            cities
                .iter_mut()
                .map(|(c, e)| (c.take_period(q), e.take_period(q)))
                .collect()
        })
        .collect();
    let shared: &[(DemandApi, Everyday)] = cities;
    let (gate, rounds) = (&gate, &rounds);
    let runs = std::thread::scope(|scope| {
        let (ask, asked) = std::sync::mpsc::channel::<MarketAsk>();
        let has_market = market.is_some();
        let workers: Vec<_> = periods
            .iter()
            .zip(held.iter_mut())
            .map(|(&q, slots)| {
                let ask = has_market.then(|| ask.clone());
                std::thread::Builder::new()
                    .name(format!("forecast-{q}"))
                    .spawn_scoped(scope, move || run_period(shared, slots, ask.as_ref(), gate, rounds, q))
            })
            .collect();
        drop(ask);
        // the market's rounds, in the order the periods ask for them, until every period is done
        if let Some(m) = market.as_deref_mut() {
            for (q, round, load, answer) in asked {
                let ok = match round {
                    0 => m.solve(q),
                    4 => m.cap_with_external(q, &load),
                    _ => m.crowd_with_external(q, &load),
                };
                let loads = if ok && round < 4 { [m.seg(q), m.board(q), m.alight(q)].concat() } else { vec![] };
                rounds.tick();
                let _ = answer.send((ok, loads));
            }
        }
        workers
            .into_iter()
            .map(|w| match w {
                Ok(w) => w.join().unwrap_or_else(|_| Err("Perhitungan perjalanan terputus".into())),
                Err(e) => Err(e.to_string()),
            })
            .collect::<Vec<_>>()
    });
    runs.into_iter().zip(held).collect()
}
/// The trip rows' zone meaning every local zone of the solve (the opened cities of a world, each
/// zone's rows in turn, all in the one world frame once packed).
pub(super) const ALL_ZONES: &str = "*";
/// Trip rows (`trip_cells::rows` or `purpose_rows`, longitude and latitude first) per local zone of
/// a solve, in its zone order.
pub(super) type ZoneRows = Vec<(String, Vec<f64>)>;
/// `ZoneRows` packed for the map (`pack_cells`), per local zone.
/// (shared: a demand cluster's rows are its network's too, `clusters`)
pub(super) type ZoneCells = Vec<(String, std::sync::Arc<[f32]>)>;
/// Which trip rows a solve also works out (`solve`'s `cells`).
// (the clock's forecast solves by clusters, `clusters::solve`; these serve `solve` and its tests)
#[allow(dead_code)]
pub(super) enum TripRows<'a> {
    /// zone `.0`'s rows (`ALL_ZONES`: every zone's), with each filter purpose's when `.1`, into
    /// `.2` before the solve returns
    Into(&'a str, bool, &'a mut ZoneRows),
    /// every zone's filter purpose rows, worked out on a thread of their own once the periods
    /// are in, so the forecast is not kept waiting for them
    Later(std::sync::Arc<PendingRows>),
}
impl TripRows<'_> {
    /// whether zone `zone`'s periods are kept for the rows
    fn keeps(&self, zone: &str) -> bool {
        match self {
            TripRows::Into(id, _, _) => *id == ALL_ZONES || *id == zone,
            TripRows::Later(_) => true,
        }
    }
}
/// `TripRows::Later`'s rows once in, each zone's packed for the map (`pack_cells`).
#[derive(Default)]
pub(super) struct PendingRows {
    rows: std::sync::Mutex<Option<Result<std::sync::Arc<ZoneCells>, String>>>,
    done: std::sync::Condvar,
}
impl PendingRows {
    fn ready(&self) -> bool {
        self.rows
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some()
    }
    /// whether their thread gave up (the next lens solves again)
    fn failed(&self) -> bool {
        self.rows
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .is_some_and(Result::is_err)
    }
    /// The rows, waiting for them while their thread works.
    fn wait(&self) -> Result<std::sync::Arc<ZoneCells>, String> {
        let mut rows = self
            .rows
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        loop {
            if let Some(done) = rows.as_ref() {
                return done.clone();
            }
            rows = self
                .done
                .wait(rows)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
    }
}
/// The regional population handed to the rows' thread (`TripRows::Later`).
struct Regional(Option<trainworld_sim::demand::intercity::IntercityApi>);
// SAFETY: `IntercityApi` is not `Send` only for the `Rc`s of its market. Every one of them belongs
// to this value: `regional::open` drops its pack store before it returns, `solve` clones none out
// and no thread-local keeps one. Moving the sole owner moves the whole graph, so no count is ever
// touched from two threads.
unsafe impl Send for Regional {}
/// Fills a `PendingRows` once; dropped unfilled (a panic, a failed spawn) it gives up, so no lens
/// waits for ever.
struct Fill(std::sync::Arc<PendingRows>);
impl Fill {
    fn put(&self, rows: Result<ZoneCells, String>) {
        let mut slot = self
            .0
            .rows
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if slot.is_none() {
            *slot = Some(rows.map(std::sync::Arc::new));
        }
        self.0.done.notify_all();
    }
}
impl Drop for Fill {
    fn drop(&mut self) {
        self.put(Err("Perhitungan perjalanan terputus".into()));
    }
}
/// The trip rows of zone `id` (`ALL_ZONES`: every zone of the solve) from the solved populations.
fn zone_trip_rows(
    id: &str,
    by_purpose: bool,
    frames: &[(String, Frame)],
    cities: &[(DemandApi, trainworld_sim::demand::everyday::EverydayApi)],
    market: Option<&trainworld_sim::demand::intercity::IntercityApi>,
) -> Result<ZoneRows, String> {
    let rows = if by_purpose {
        crate::trip_cells::purpose_rows
    } else {
        crate::trip_cells::rows
    };
    let mut out = ZoneRows::new();
    for ((zone, frame), (work, outings)) in frames.iter().zip(cities) {
        if id == ALL_ZONES || zone == id {
            out.push((zone.clone(), rows(zone, *frame, work, outings, market)?));
        }
    }
    if out.is_empty() {
        return Err("Zona perjalanan tidak tersedia".into());
    }
    Ok(out)
}
/// What the trip lenses' call (`Inputs::trip_cells`) is doing, for its progress line: 0 nothing,
/// 1 reading the network, 2 waiting for a solve already running (the clock's), 3 solving.
static LENS_STAGE: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);
fn lens_stage(stage: i32) {
    LENS_STAGE.store(stage, std::sync::atomic::Ordering::Relaxed);
}
/// `rows`' zone `id` (`ALL_ZONES`: each zone's in turn) as one run of rows; None for no such zone.
fn zone_rows<T: Copy, V: std::ops::Deref<Target = [T]>>(rows: &[(String, V)], id: &str) -> Option<Vec<T>> {
    let mut out = Vec::new();
    let mut found = false;
    for (zone, part) in rows {
        if id == ALL_ZONES || zone == id {
            found = true;
            out.extend_from_slice(part);
        }
    }
    found.then_some(out)
}
/// Filter purpose rows as the map draws them: each row's position in the world frame `frame`
/// instead of its longitude and latitude, its counts after it, as floats.
fn pack_cells(frame: Frame, rows: &[f64]) -> Vec<f32> {
    let mut packed = Vec::with_capacity(rows.len());
    for row in rows.chunks_exact(crate::trip_cells::PURPOSE_STRIDE) {
        let (x, y) = frame.from_lonlat(row[0], row[1]);
        packed.extend([x as f32, y as f32]);
        packed.extend(row[2..].iter().map(|v| *v as f32));
    }
    packed
}
/// The network a solve gives its populations: the running lines with two or more stops, their
/// stations in node order, and what the solvers read per station, line, stop and route node (a
/// line's route nodes are its run 0's stops then its run 1's, `2n` in a row). A demand cluster's
/// network is one of these too (`clusters::subset`).
#[derive(Clone, Default)]
pub(super) struct Net {
    /// per line: its id, stop count, trains an hour at each demand level, cars, tram and ferry flags
    pub(super) line_ids: Vec<u32>,
    pub(super) counts: Vec<u32>,
    pub(super) tph: Vec<f32>,
    pub(super) cars: Vec<f32>,
    pub(super) tram: Vec<u8>,
    pub(super) ferry: Vec<u8>,
    /// per stop (lines in turn): its station, its reverse run's station, its bus stretch's points
    pub(super) stops: Vec<u32>,
    pub(super) reverse: Vec<u32>,
    pub(super) catch_n: Vec<u32>,
    /// the bus stretches' points, longitude and latitude, stop by stop
    pub(super) catch_ll: Vec<f64>,
    /// per line, `6n`: each run's three demand levels' run times
    pub(super) times: Vec<f32>,
    /// per route node: the hop's km and its fare multipliers
    pub(super) hop_km: Vec<f32>,
    pub(super) base_mul: Vec<f32>,
    pub(super) rate_mul: Vec<f32>,
    /// per period, per route node, two numbers (empty: every one 1)
    pub(super) span: Vec<f32>,
    /// per station: longitude and latitude, x and y in the world frame, its node, upgrades and
    /// complex (the complex's first station)
    pub(super) ll: Vec<f64>,
    pub(super) xy: Vec<f64>,
    pub(super) nodes: Vec<u32>,
    pub(super) upgrades: Vec<u8>,
    pub(super) complexes: Vec<u32>,
    /// station pairs a passage joins
    pub(super) passages: Vec<u32>,
    /// Android's extras (`extras::demand_terms`): per station, per station, per line (each empty: none)
    pub(super) terms: (Vec<f32>, Vec<f32>, Vec<f32>),
}
impl Net {
    pub(super) fn stations(&self) -> usize {
        self.nodes.len()
    }
}
/// Each pack's city id and frame.
fn pack_frames(packs: &[LocalPack]) -> Result<Vec<(String, Frame)>, String> {
    let mut frames = Vec::new();
    for pack in packs {
        let city: Value = serde_json::from_str(&pack.header).map_err(|e| e.to_string())?;
        let origin = &city["origin"];
        frames.push((
            city["city"].as_str().unwrap_or("").to_owned(),
            Frame::new(
                FrameKind::Equirect,
                origin["lon"].as_f64().ok_or("Bujur tidak ada")?,
                origin["lat"].as_f64().ok_or("Lintang tidak ada")?,
            ),
        ));
    }
    Ok(frames)
}
/// The network of `api` as the populations take it; `before` is the cars parked in the last solve
/// of this network (the car parks' room, `extras`).
fn network(
    api: &mut trainworld_sim::track::wasm::TrackApi,
    header: &Value,
    fares: &super::fares::Fares,
    before: &std::collections::BTreeMap<u32, f64>,
) -> Result<Net, String> {
    let nodes = api.nodes_info();
    let mut coords: HashMap<u32, (f64, f64)> = nodes
        .chunks_exact(10)
        .map(|r| (r[0] as u32, (r[1], r[2])))
        .collect();
    let rows = api.lines_info();
    let mut lines = Vec::new();
    let mut ids = BTreeSet::new();
    for row in rows.chunks_exact(22).filter(|r| r[3] == 1.) {
        let id = row[0] as u32;
        if api.is_bus(id) {
            for stop in api.bus_stops(id).chunks_exact(8).filter(|s| s[5] < 0.) {
                coords.entry(stop[0] as u32).or_insert((stop[1], stop[2]));
            }
        }
        let stops = api.line_stops(id);
        let reverse = api.line_back_stops(id);
        if stops.len() < 2 || !stops.iter().all(|id| coords.contains_key(id)) {
            continue;
        }
        let back =
            if reverse.len() == stops.len() && reverse.iter().all(|id| coords.contains_key(id)) {
                reverse
            } else {
                stops.clone()
            };
        ids.extend(stops.iter().chain(&back).copied());
        lines.push((id, row, stops, back));
    }
    let mut net = Net::default();
    let mut ix = HashMap::new();
    for id in ids {
        ix.insert(id, (net.ll.len() / 2) as u32);
        let (x, y) = coords[&id];
        let (x, y) = (f64::from(x as f32), f64::from(y as f32));
        let ll = api.to_lonlat(x, y);
        net.ll.extend_from_slice(&ll[..2]);
        net.xy.extend([x, y]);
        net.nodes.push(id);
    }
    for (id, row, served, back) in &lines {
        let n = served.len();
        net.line_ids.push(*id);
        net.counts.push(n as u32);
        net.stops.extend(served.iter().map(|id| ix[id]));
        net.reverse.extend(back.iter().map(|id| ix[id]));
        net.tph.extend(row[5..8].iter().map(|v| *v as f32));
        net.cars.push(if api.is_bus(*id) {
            1. / 3.
        } else if api.is_ferry(*id) {
            2.
        } else {
            row[21] as f32
        });
        for run in 0..2 {
            for level in 0..3 {
                let arr = api.stop_times(*id, run, level);
                let dep = api.stop_departures(*id, run, level);
                let mut v = vec![0.; n];
                for j in 0..n
                    .saturating_sub(1)
                    .min(arr.len().saturating_sub(1))
                    .min(dep.len())
                {
                    let dwell = if j == 0 { 0. } else { dep[j] - arr[j] };
                    v[if run == 0 { j } else { n - 1 - j }] = (arr[j + 1] - dep[j] + dwell) as f32;
                }
                if api.line_loop(*id) == 1 {
                    v[if run == 0 { n - 1 } else { 0 }] = row[19].max(1.) as f32
                }
                net.times.extend(v);
            }
        }
    }
    let mut upgrades = vec![0u8; ix.len()];
    for pair in api.station_upgrades().chunks_exact(2) {
        if let Some(i) = ix.get(&pair[0]) {
            upgrades[*i as usize] = pair[1] as u8;
        }
    }
    let mut complexes: Vec<u32> = (0..ix.len() as u32).collect();
    let world_net = &api.world().net;
    for (&station, &index) in &ix {
        if station as usize >= world_net.node_count() || complexes[index as usize] != index {
            continue;
        }
        let members = world_net.built_complex_of(station);
        if let Some(group) = members.iter().filter_map(|s| ix.get(s)).min().copied() {
            for member in members.iter().filter_map(|s| ix.get(s)) {
                complexes[*member as usize] = group;
            }
        }
    }
    for (id, hall) in world_net.buildings.iter().enumerate() {
        if hall.is_some() {
            for member in api.building_members(id as u32) {
                if let Some(&slot) = ix.get(&member) {
                    upgrades[slot as usize] |= trainworld_sim::track::upgrades::IN_BUILDING;
                }
            }
        }
    }
    net.upgrades = upgrades;
    net.complexes = complexes;
    for pair in api.station_links().chunks_exact(2) {
        if let (Some(a), Some(b)) = (ix.get(&pair[0]), ix.get(&pair[1])) {
            net.passages.extend([*a, *b]);
        }
    }
    // Android's paid parking and adverts (`extras`): the solve's stations in order
    net.terms = crate::extras::demand_terms(header, api, &net.nodes, &net.line_ids, before)
        .unwrap_or_default();
    let all = net.stops.len();
    let mut span = vec![1.; 10 * all];
    let mut off = 0;
    for (id, _, ss, _) in &lines {
        let n = ss.len();
        let part = api.line_span(*id);
        if part.len() == 10 * n {
            for q in 0..5 {
                span[2 * (q * all + off)..2 * (q * all + off + n)]
                    .copy_from_slice(&part[2 * q * n..2 * (q + 1) * n]);
            }
        }
        off += n;
        net.tram.push(api.line_tram(*id) as u8);
        net.ferry.push(api.is_ferry(*id) as u8);
        let catches = if api.is_bus(*id) {
            api.bus_catches(*id)
        } else {
            vec![]
        };
        let mut k = 0;
        for _ in 0..n {
            let count = catches.get(k).copied().unwrap_or(0.) as usize;
            net.catch_n.push(count as u32);
            if k < catches.len() {
                k += 1;
            }
            if count > (catches.len() - k) / 2 {
                return Err("Koridor bus tidak lengkap".into());
            }
            for v in catches[k..k + 2 * count].chunks_exact(2) {
                let ll = api.to_lonlat(f64::from(v[0] as f32), f64::from(v[1] as f32));
                net.catch_ll.extend_from_slice(&ll[..2]);
            }
            k += 2 * count;
        }
    }
    for (id, _, ss, _) in &lines {
        let (own, rate) =
            fares.multiplier(*id, api.line_fast(*id), api.is_ferry(*id), api.is_bus(*id));
        for run in 0..2 {
            let hops = api.line_stop_s(*id, run);
            for k in 0..ss.len() {
                net.hop_km.push(if k + 1 < hops.len() {
                    ((hops[k + 1] - hops[k]) / 1000.).max(0.) as f32
                } else {
                    0.
                });
                net.base_mul.push(own);
                net.rate_mul.push(rate);
            }
        }
    }
    if span.iter().any(|&v| v != 1.) {
        net.span = span;
    }
    Ok(net)
}
/// The regional market given network `net` and the market fares (`regional::open` opened it).
fn set_market(m: &mut Intercity, net: &Net, fares: &super::fares::Fares) -> Result<(), String> {
    let scalar = |v: &Value, k: &str| v[k].as_f64().unwrap() as f32;
    let regional = &fares.market;
    m.set_fare_weight(scalar(regional, "weight"))?;
    m.set_fare_factors(&regional["factors"].to_string())?;
    m.set_complexes(&net.complexes);
    m.set_upgrades(&net.upgrades);
    m.set_terms(&net.terms.0, &net.terms.1, &net.terms.2);
    m.set_passages(&net.passages);
    m.set_span(&net.span);
    m.set_bus_ll(&net.catch_n, &net.catch_ll);
    m.set_back_stops(&net.reverse);
    m.set_network_ll(&net.ll, &net.counts, &net.stops, &net.times, &net.tph, &net.cars)?;
    m.set_fares(scalar(regional, "base"), scalar(regional, "rate"), &net.hop_km)?;
    m.set_fare_mul(&net.rate_mul)?;
    m.set_base_mul(&net.base_mul)?;
    m.set_fare_curve(&curve_of(regional))?;
    Ok(())
}
fn curve_of(v: &Value) -> Vec<f32> {
    v["curve"]
        .as_array()
        .unwrap()
        .iter()
        .map(|x| x.as_f64().unwrap() as f32)
        .collect()
}
/// What `solve_net` leaves: each period's figures, and the populations it solved (each city's
/// commuters and outings, in the packs' order, and the market) for their trip rows.
struct Solved {
    results: Vec<Value>,
    cities: Vec<(DemandApi, Everyday)>,
    market: Option<Intercity>,
}
/// Which periods `solve_net` keeps once accounted for: the cities' whose zone `.0` says, the
/// market's when `.1`.
type Keeps<'a> = (&'a dyn Fn(&str) -> bool, bool);
/// Periods `periods` of the populations of `packs` (cities `frames`) and the market `open_market`
/// opens (None: no market), on network `net`, into `account` when given; `progress` is the share of
/// the open's rounds this solve is (start, length).
#[allow(clippy::too_many_arguments)]
fn solve_net(
    net: &Net,
    header: &Value,
    fares: &super::fares::Fares,
    packs: &[&LocalPack],
    frames: &[(String, Frame)],
    periods: &[usize],
    open_market: impl FnOnce() -> Result<Option<Intercity>, String>,
    mut account: Option<&mut super::passenger_account::Forecast>,
    geo: Option<&crate::demand_zones::Geography>,
    keeps: Keeps,
    progress: (f32, f32),
) -> Result<Solved, String> {
    let scalar = |v: &Value, k: &str| v[k].as_f64().unwrap() as f32;
    // each city's two populations, built on a thread of its own while this one opens the market
    let build = |pack: &LocalPack, id: String, frame: Frame| -> Result<(DemandApi, Everyday), String> {
        let project = |points: &[f64]| -> Vec<f32> {
            points
                .chunks_exact(2)
                .flat_map(|ll| {
                    let (x, y) = frame.from_lonlat(ll[0], ll[1]);
                    [x as f32, y as f32]
                })
                .collect()
        };
        let xy = project(&net.ll);
        let catch_xy = project(&net.catch_ll);
        let sites = attractions(&id, &frame);
        #[cfg(test)]
        if let Ok(path) = std::env::var("WORLD_NETWORK_EXPORT") {
            let packed = json!({"attractions":sites,"xy":xy,"ll":net.ll,"counts":net.counts,"stops":net.stops,"back":net.reverse,"times":net.times,"tph":net.tph,"cars":net.cars,"complexes":net.complexes,"upgrades":net.upgrades,"passages":net.passages,"span":net.span,"tram":net.tram,"ferry":net.ferry,"catchN":net.catch_n,"catchXY":catch_xy,"catchLL":net.catch_ll,"hopKm":net.hop_km,"baseMul":net.base_mul,"rateMul":net.rate_mul,"localFare":fares.local,"marketFare":fares.market,"rawFare":fares.raw,"country":pack.country});
            std::fs::write(path, packed.to_string()).map_err(|e| e.to_string())?;
        }
        let mut solver = DemandApi::new(&pack.header, &pack.cells)?;
        let mut outings = trainworld_sim::demand::everyday::EverydayApi::beside_with(
            &solver,
            &pack.header,
            &pack.cells,
            &sites,
        )?;
        let local = &super::fares::Fares::read(&header["fares"], &pack.country).local;
        let wallet = scalar(local, "weight");
        solver.set_fare_weight(wallet)?;
        outings.set_fare_weight(wallet)?;
        solver.set_chunked(true);
        solver.set_complexes(&net.complexes);
        outings.set_complexes(&net.complexes);
        solver.set_upgrades(&net.upgrades);
        outings.set_upgrades(&net.upgrades);
        let terms = &net.terms;
        solver.set_terms(&terms.0, &terms.1, &terms.2);
        outings.set_terms(&terms.0, &terms.1, &terms.2);
        solver.set_passages(&net.passages);
        outings.set_passages(&net.passages);
        solver.set_span(&net.span);
        outings.set_span(&net.span);
        solver.set_tram_lines(&net.tram);
        solver.set_bus(&net.catch_n, &catch_xy);
        outings.set_bus(&net.catch_n, &catch_xy);
        solver.set_back_stops(&net.reverse);
        outings.set_back_stops(&net.reverse);
        solver.set_network(&xy, &net.counts, &net.stops, &net.times, &net.tph, &net.cars)?;
        outings.set_network(&xy, &net.counts, &net.stops, &net.times, &net.tph, &net.cars)?;
        let (base, rate) = (scalar(local, "base"), scalar(local, "rate"));
        solver.set_fares(base, rate, &net.hop_km)?;
        outings.set_fares(base, rate, &net.hop_km)?;
        solver.set_fare_mul(&net.rate_mul)?;
        outings.set_fare_mul(&net.rate_mul)?;
        solver.set_base_mul(&net.base_mul)?;
        outings.set_base_mul(&net.base_mul)?;
        let curve = curve_of(local);
        solver.set_fare_curve(&curve)?;
        outings.set_fare_curve(&curve)?;
        let transfer = scalar(local, "transfer");
        solver.set_transfer_fare(transfer)?;
        outings.set_transfer_fare(transfer)?;
        outings.set_ferry(&net.ferry)?;
        Ok((solver, outings))
    };
    let (cities, market) = std::thread::scope(|scope| {
        let build = &build;
        let builders: Vec<_> = packs
            .iter()
            .zip(frames.iter().cloned())
            .map(|(&pack, (id, frame))| scope.spawn(move || build(pack, id, frame)))
            .collect();
        let market = open_market().and_then(|m| {
            m.map(|mut m| set_market(&mut m, net, fares).map(|_| m)).transpose()
        });
        let cities = builders
            .into_iter()
            .map(|b| b.join().unwrap_or_else(|_| Err("Perhitungan perjalanan terputus".into())))
            .collect::<Result<Vec<_>, String>>();
        (cities, market)
    });
    let mut cities = cities?;
    let mut market = market?;
    prof::mark("solve: city solvers and market (parallel)");
    open_stage(0.09);
    if let Some(account) = account.as_deref_mut() {
        account.set_layout(&frames.iter().map(|f| f.0.clone()).collect::<Vec<_>>());
        if let Some(geo) = geo {
            let mut prices = std::collections::BTreeMap::new();
            let mut at = 0;
            for (&id, &n) in net.line_ids.iter().zip(&net.counts) {
                let zones = net.stops[at..at + n as usize]
                    .iter()
                    .map(|&s| {
                        let i = 2 * s as usize;
                        geo.zone(net.ll[i], net.ll[i + 1])
                    })
                    .collect();
                account.line_zones(id, zones, fares, &mut prices);
                at += n as usize;
            }
        }
    }
    prof::mark("solve: account layout");
    open_stage(SETUP_SHARE);
    let runs = if cities.is_empty() && market.is_none() {
        // no population (the lines no population reaches): nobody rides
        let zero = vec![0.; net.hop_km.len()];
        periods
            .iter()
            .map(|_| (Ok(PeriodRun { free_board: zero.clone(), rounds_board: zero.clone() }), vec![]))
            .collect()
    } else {
        run_periods(&mut cities, market.as_mut(), periods, reports(), progress)
    };
    prof::mark("solve: periods' rounds (parallel)");
    // Each period is accounted for as when the periods were solved in turn: the populations hold
    // it and the periods before it that were kept, none after it (`transfers_day` reads them all).
    let mut later: Vec<_> = periods
        .iter()
        .map(|&q| market.as_mut().map(|m| m.take_period(q)))
        .collect();
    let mut results = Vec::new();
    for ((&period, (run, slots)), held) in periods.iter().zip(runs).zip(later.iter_mut()) {
        for ((work, outings), (c, e)) in cities.iter_mut().zip(slots) {
            work.put_period(c);
            outings.put_period(e);
        }
        if let (Some(m), Some(slot)) = (market.as_mut(), held.take()) {
            m.put_period(slot);
        }
        let PeriodRun { free_board, rounds_board } = run?;
        let mut work = [0.; 14];
        let mut other = [0.; 14];
        let mut boardings = 0.;
        for (solver, outings) in &cities {
            for (total, values) in [
                (&mut work, solver.summary(period)),
                (&mut other, outings.summary(period)),
            ] {
                total[0] = values[0];
                for i in 1..total.len() {
                    total[i] += values[i];
                }
            }
            boardings += solver
                .board(period)
                .into_iter()
                .chain(outings.board(period))
                .map(f64::from)
                .sum::<f64>();
        }
        let regional = market
            .as_ref()
            .map(|m| m.summary(period))
            .unwrap_or_else(|| vec![0.; 4]);
        let regional_board = market.as_ref().map(|m| m.board(period)).unwrap_or_default();
        boardings += regional_board.into_iter().map(f64::from).sum::<f64>();
        results.push(
        json!({"period":period,"lines":net.line_ids.len(),"stations":net.stations(),"rounds":work[0],"commuteRail":work[2],"outingsRail":other[2],"regionalRail":regional[2],"regionalTrips":regional[1],"trips":work[1]+other[1]+regional[1],"rail":work[2]+other[2]+regional[2],"walk":work[3]+other[3]+regional[3],"unserved":work[13]+other[13],"boardings":boardings}),
    );
        if let Some(account) = account.as_deref_mut() {
            // cars parked: the home-end commuters riding to a car park, both ways, halved
            for (solver, _) in &cities {
                for (i, v) in solver.parked_riders(period, trainworld_sim::demand::days::AVERAGE).into_iter().enumerate() {
                    if let Some(&node) = net.nodes.get(i) {
                        account.add_parked(node, f64::from(v) / 2.);
                    }
                }
            }
            account.add_period(
                period,
                &cities,
                market.as_ref(),
                &free_board,
                &rounds_board,
                &net.line_ids,
                &net.counts,
                &net.hop_km,
                &net.base_mul,
                &net.rate_mul,
                &fares.market,
            )?;
        }
        for (i, (work, other)) in cities.iter_mut().enumerate() {
            if (keeps.0)(&frames[i].0) {
                continue;
            }
            work.forget_period(period);
            other.forget_period(period);
        }
        if !keeps.1 {
            if let Some(m) = market.as_mut() {
                m.forget_period(period);
            }
        }
    }
    prof::mark("solve: summaries + account periods");
    Ok(Solved { results, cities, market })
}
fn solve(
    save: &[u8],
    packs: &[LocalPack],
    periods: &[usize],
    market_input: Option<MarketInput>,
    account: Option<&mut super::passenger_account::Forecast>,
    geo: Option<&crate::demand_zones::Geography>,
    // the zone whose trip rows to write, and whether with each filter purpose's (`trip_cells`)
    cells: Option<TripRows>,
) -> Result<Vec<Value>, String> {
    prof::mark("before solve");
    let mut world = World::open(save).ok_or("Simpanan tidak dapat dibaca")?;
    install_streets(&mut world, packs)?;
    prof::mark("solve: open save + install streets");
    solve_on(&mut world, packs, periods, market_input, account, geo, cells)
}
/// Every pack's street speeds into `world` (its buses timed on them), as the solve needs them.
fn install_streets(world: &mut World, packs: &[LocalPack]) -> Result<(), String> {
    let headers = packs
        .iter()
        .map(|p| serde_json::from_str::<Value>(&p.header))
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())?;
    super::city_surface::install_all_streets(
        &mut world.api,
        headers.iter().zip(packs).map(|(h, p)| (h, &p.cells[..])),
    );
    Ok(())
}
/// `solve` on `world`, the save as opened with every pack's streets in (`install_streets`), the
/// whole network as one: the reference the clock's solve by clusters (`clusters::solve`) matches.
#[allow(clippy::too_many_arguments)]
fn solve_on(
    world: &mut World,
    packs: &[LocalPack],
    periods: &[usize],
    market_input: Option<MarketInput>,
    account: Option<&mut super::passenger_account::Forecast>,
    geo: Option<&crate::demand_zones::Geography>,
    // the zone whose trip rows to write, and whether with each filter purpose's (`trip_cells`)
    cells: Option<TripRows>,
) -> Result<Vec<Value>, String> {
    let first = packs.first().ok_or("Paket kota tidak tersedia")?;
    let fares = super::fares::Fares::read(&world.header["fares"], &first.country);
    let frames = pack_frames(packs)?;
    let empty = std::collections::BTreeMap::new();
    let before = account.as_deref().map_or(&empty, |a| a.parked_before()).clone();
    let net = network(&mut world.api, &world.header, &fares, &before)?;
    prof::mark("solve: network arrays");
    open_stage(0.07);
    let keeps = |zone: &str| cells.as_ref().is_some_and(|c| c.keeps(zone));
    let packs: Vec<&LocalPack> = packs.iter().collect();
    let open_market = || -> Result<Option<Intercity>, String> {
        market_input
            .map(|(index, drives, zones)| super::regional::open(index, drives, zones))
            .transpose()
    };
    let Solved { results, cities, market } = solve_net(
        &net,
        &world.header,
        &fares,
        &packs,
        &frames,
        periods,
        open_market,
        account,
        geo,
        (&keeps, cells.is_some()),
        (0., 1.),
    )?;
    match cells {
        Some(TripRows::Into(id, by_purpose, out)) => {
            *out = zone_trip_rows(id, by_purpose, &frames, &cities, market.as_ref())?;
        }
        Some(TripRows::Later(pending)) => {
            let fill = Fill(pending);
            let regional = Regional(market);
            let world_frame = world.api.world().net.frame();
            // a failed spawn drops `fill`, which tells the waiting lenses
            let _ = std::thread::Builder::new()
                .name("trip-rows".into())
                .spawn(move || {
                    let market = regional;
                    let rows = zone_trip_rows(ALL_ZONES, true, &frames, &cities, market.0.as_ref());
                    fill.put(rows.map(|zones| {
                        zones
                            .into_iter()
                            .map(|(zone, rows)| (zone, pack_cells(world_frame, &rows).into()))
                            .collect()
                    }))
                });
        }
        None => {}
    }
    Ok(results)
}
#[derive(Clone, PartialEq, serde::Deserialize)]
pub(super) struct DemandFiles {
    local: Vec<[String; 2]>,
    markets: Vec<String>,
    index: Option<String>,
    drives: Option<String>,
    boundaries: Option<String>,
    /// The trip lenses' zones in view that no station reaches (`NativeRidership.inputs`
    /// includeViewed): each solved bare as the web's aux worker does (T-325), never part of the
    /// solve, so the lenses and the clock share one.
    #[serde(default)]
    bare: Vec<[String; 2]>,
}
pub(super) struct Inputs {
    /// the files of the solve (`bare` left out: those zones are not in it)
    files: DemandFiles,
    bare: Vec<[String; 2]>,
    packs: Vec<LocalPack>,
    markets: Vec<String>,
    index: Vec<u8>,
    drives: Vec<u8>,
    geo: crate::demand_zones::Geography,
}
impl DemandFiles {
    pub(super) fn read(&self) -> Result<Inputs, String> {
        use std::fs;
        let mut packs = Vec::new();
        for [h, c] in &self.local {
            let header = fs::read_to_string(h).map_err(|e| e.to_string())?;
            let city: Value = serde_json::from_str(&header).map_err(|e| e.to_string())?;
            let country = city["country"].as_str().unwrap_or("").to_owned();
            packs.push(LocalPack {
                header,
                country,
                cells: fs::read(c).map_err(|e| e.to_string())?,
            });
        }
        let markets = self
            .markets
            .iter()
            .map(fs::read_to_string)
            .collect::<Result<_, _>>()
            .map_err(|e| e.to_string())?;
        let read_optional = |p: &Option<String>| {
            p.as_ref()
                .map(fs::read)
                .transpose()
                .map(Option::unwrap_or_default)
                .map_err(|e| e.to_string())
        };
        let ids = self
            .markets
            .iter()
            .filter_map(|s| {
                let p = std::path::Path::new(s);
                let name = p.file_name()?.to_str()?;
                Some(
                    if name == "market.json" {
                        p.parent()?.file_name()?.to_str()?
                    } else {
                        name.strip_suffix(".market.json")?
                    }
                    .to_owned(),
                )
            })
            .collect::<Vec<_>>();
        let geo = self
            .boundaries
            .as_ref()
            .map(|s| crate::demand_zones::Geography::read(std::path::Path::new(s), &ids))
            .transpose()?
            .unwrap_or_default();
        open_stage(0.03);
        Ok(Inputs {
            files: DemandFiles {
                bare: vec![],
                ..self.clone()
            },
            bare: self.bare.clone(),
            geo,
            packs,
            markets,
            index: read_optional(&self.index)?,
            drives: read_optional(&self.drives)?,
        })
    }
}
/// Zones solved bare (`bare_rows`), by their files, most recent first: a bare zone's trips do not
/// depend on the network, so each is solved once.
#[allow(clippy::type_complexity)]
static BARE: std::sync::Mutex<Vec<([String; 2], std::sync::Arc<(String, Vec<f64>)>)>> =
    std::sync::Mutex::new(Vec::new());
const KEPT_BARE: usize = 4;
/// The trip rows (`trip_cells::purpose_rows`, longitude and latitude first) of a zone no station
/// reaches, as the web's aux worker solves it (demand.worker.ts `openBare`, T-325): the zone alone,
/// on an empty network and with no market, every period solved once. Kept in `BARE`.
fn bare_rows(files: &[String; 2]) -> Result<std::sync::Arc<(String, Vec<f64>)>, String> {
    let mut cache = BARE.lock().map_err(|_| "Perhitungan perjalanan terputus")?;
    if let Some(i) = cache.iter().position(|(key, _)| key == files) {
        let kept = cache.remove(i);
        let rows = kept.1.clone();
        cache.insert(0, kept);
        return Ok(rows);
    }
    lens_stage(3);
    let header = std::fs::read_to_string(&files[0]).map_err(|e| e.to_string())?;
    let cells = std::fs::read(&files[1]).map_err(|e| e.to_string())?;
    let rows = std::sync::Arc::new(solve_bare(&header, &cells)?);
    cache.insert(0, (files.clone(), rows.clone()));
    cache.truncate(KEPT_BARE);
    Ok(rows)
}
/// `bare_rows`' solve of one zone's pack (`header`, `cells`): its id and trip rows.
fn solve_bare(header: &str, cells: &[u8]) -> Result<(String, Vec<f64>), String> {
    let city: Value = serde_json::from_str(header).map_err(|e| e.to_string())?;
    let id = city["city"].as_str().unwrap_or("").to_owned();
    let origin = &city["origin"];
    let frame = Frame::new(
        FrameKind::Equirect,
        origin["lon"].as_f64().ok_or("Bujur tidak ada")?,
        origin["lat"].as_f64().ok_or("Lintang tidak ada")?,
    );
    let mut work = DemandApi::new(header, cells)?;
    let mut outings = trainworld_sim::demand::everyday::EverydayApi::beside_with(
        &work,
        header,
        cells,
        &attractions(&id, &frame),
    )?;
    work.set_network(&[], &[], &[], &[], &[], &[])?;
    outings.set_network(&[], &[], &[], &[], &[], &[])?;
    for period in 0..5 {
        if !(work.solve(period) && outings.solve(period)) {
            return Err("Periode perjalanan tidak tersedia".into());
        }
    }
    let rows = crate::trip_cells::purpose_rows(&id, frame, &work, &outings, None)?;
    Ok((id, rows))
}
// Preview, playback, network overlays and the trip lenses share an assignment for identical
// track, fares and immutable release assets. Holding the lock during the solve coalesces
// overlapping callers: a lens opened while the clock is still warming waits for that solve.
struct CachedForecast {
    track: Vec<u8>,
    /// What of Android's extras the demand reads (`extras::demand_key`).
    extras: Value,
    fares: Value,
    files: DemandFiles,
    /// None for a network with no running service (nothing to forecast, trips still drawn)
    forecast: Option<std::sync::Arc<crate::passenger_account::Forecast>>,
    /// every zone's filter purpose rows (`trip_cells::purpose_rows`): the Home, Destination and
    /// Total trips lenses
    cells: std::sync::Arc<PendingRows>,
    /// the network's demand clusters as solved (`clusters`): the next network's keeps those it
    /// has unchanged
    clusters: Vec<std::sync::Arc<clusters::ClusterSolve>>,
}
/// The last solves, most recent first: the network in hand and the one before (an edit undone
/// reads its forecast again).
static FORECAST: std::sync::Mutex<Vec<CachedForecast>> = std::sync::Mutex::new(Vec::new());
/// The latest forecast of network `track` (else the latest of any), for the inspectors' parking and
/// advert figures; None while a solve holds the cache or before any.
pub(super) fn latest_forecast(track: &[u8]) -> Option<std::sync::Arc<crate::passenger_account::Forecast>> {
    let cache = FORECAST.try_lock().ok()?;
    let exact = cache.iter().find(|c| c.track == track && c.forecast.is_some());
    exact.or_else(|| cache.iter().find(|c| c.forecast.is_some()))?.forecast.clone()
}
const KEPT_SOLVES: usize = 2;
impl Inputs {
    /// The zones of the boundaries read (`DemandFiles::boundaries`), for the all cities view.
    pub(super) fn geography(&self) -> &crate::demand_zones::Geography {
        &self.geo
    }
    /// The forecast of `world`, which is the save opened as it was saved (`World::open`): the solve
    /// runs on it, its streets installed, rather than on a second opening of the save.
    pub(super) fn forecast(
        &self,
        _save: &[u8],
        world: &mut World,
    ) -> Result<std::sync::Arc<crate::passenger_account::Forecast>, String> {
        Ok(self
            .solved(world, false)?
            .and_then(|(f, _)| f)
            .unwrap_or_default())
    }
    /// The trip lenses' cells of zone `zone` (`ALL_ZONES` for every one): per cell its x and y in
    /// the world frame then `trip_cells::PURPOSE_STRIDE - 2` counts. Read from the clock's solve
    /// when that is for the same network and files, otherwise solved once and kept.
    pub(super) fn trip_cells(&self, save: &[u8], zone: &str) -> Result<Vec<f32>, String> {
        lens_stage(1);
        let packed = (|| {
            let mut world = World::open(save).ok_or("Simpanan tidak dapat dibaca")?;
            let (_, pending) = self
                .solved(&mut world, true)?
                .ok_or("Data perjalanan belum tersedia")?;
            if !pending.ready() {
                lens_stage(2);
            }
            let cells = pending.wait()?;
            if self.bare.is_empty() {
                return zone_rows(&cells, zone)
                    .ok_or_else(|| "Zona perjalanan tidak tersedia".to_string());
            }
            let frame = world.api.world().net.frame();
            let mut parts: Vec<(&str, std::borrow::Cow<[f32]>)> = cells
                .iter()
                .map(|(id, rows)| (id.as_str(), std::borrow::Cow::Borrowed(&rows[..])))
                .collect();
            let mut bare = Vec::new();
            for files in &self.bare {
                bare.push(bare_rows(files)?);
            }
            for rows in &bare {
                if !parts.iter().any(|(id, _)| *id == rows.0) {
                    parts.push((&rows.0, std::borrow::Cow::Owned(pack_cells(frame, &rows.1))));
                }
            }
            let mut out = Vec::new();
            let mut found = false;
            for (id, rows) in &parts {
                if zone == ALL_ZONES || *id == zone {
                    found = true;
                    out.extend_from_slice(rows);
                }
            }
            found
                .then_some(out)
                .ok_or_else(|| "Zona perjalanan tidak tersedia".to_string())
        })();
        lens_stage(0);
        packed
    }
    /// The five periods' solve for `world` (streets installed here, and the solve run on it), from the cache when the track,
    /// fares and files match. With no running service there is nothing to forecast: None unless
    /// `cells` asks for the trip rows anyway (everyone walks or drives).
    #[allow(clippy::type_complexity)]
    fn solved(
        &self,
        world: &mut World,
        cells: bool,
    ) -> Result<
        Option<(
            Option<std::sync::Arc<crate::passenger_account::Forecast>>,
            std::sync::Arc<PendingRows>,
        )>,
        String,
    > {
        install_streets(world, &self.packs)?;
        prof::mark("solved: install streets (editor world)");
        open_stage(0.05);
        let running = world.api.world().svc.lines.iter().any(|s| s.running);
        if !running && !cells {
            return Ok(None);
        }
        let track = world.api.save();
        let fares = world.header["fares"].clone();
        let mut cache = match FORECAST.try_lock() {
            Ok(cache) => cache,
            Err(std::sync::TryLockError::WouldBlock) => {
                if cells {
                    lens_stage(2);
                }
                let _waiting = Raised::new(&OPEN_WAITING, REPORT_OPEN.get());
                FORECAST
                    .lock()
                    .map_err(|_| "Perhitungan perjalanan terputus")?
            }
            Err(_) => return Err("Perhitungan perjalanan terputus".into()),
        };
        // a solve whose rows were lost is solved again for a lens (its forecast still serves)
        cache.retain(|c| !(cells && c.cells.failed()));
        let extras = crate::extras::demand_key(&world.header);
        if let Some(i) = cache.iter().position(|c| {
            c.track == track && c.extras == extras && c.fares == fares && c.files == self.files
        }) {
            let saved = cache.remove(i);
            let found = (saved.forecast.clone(), saved.cells.clone());
            cache.insert(0, saved);
            return Ok(Some(found));
        }
        if cells {
            lens_stage(3);
        }
        open_stage(0.06);
        let mut forecast = running.then(crate::passenger_account::Forecast::default);
        // the car parks' room reads the cars of the last solve of this network
        if let (Some(f), Some(Some(last))) = (
            forecast.as_mut(),
            cache.iter().find(|c| c.track == track).map(|c| c.forecast.as_ref()),
        ) {
            f.set_parked_before(last.parked_all().clone());
        }
        let solving = Raised::new(&CACHE_SOLVING, true);
        // T-326: by clusters, those of the networks kept that this one has unchanged read again
        let before = forecast.as_ref().map(|f| f.parked_before().clone()).unwrap_or_default();
        let kept: Vec<_> = cache.iter().flat_map(|c| c.clusters.iter().cloned()).collect();
        let clusters::Solve { forecast: whole, rows, clusters } =
            clusters::solve(self, world, &kept, before)?;
        drop(solving);
        let forecast = forecast.map(|_| std::sync::Arc::new(whole));
        cache.insert(
            0,
            CachedForecast {
                track,
                extras,
                fares,
                files: self.files.clone(),
                forecast: forecast.clone(),
                cells: rows.clone(),
                clusters,
            },
        );
        cache.truncate(KEPT_SOLVES);
        Ok(Some((forecast, rows)))
    }
    pub(super) fn account(
        &self,
        save: &[u8],
        world: &mut World,
    ) -> Result<super::timed_account::Account, String> {
        self.account_and_forecast(save, world).map(|(a, _)| a)
    }
    /// `account` and the forecast it was made from (the train and station inspectors' riders).
    pub(super) fn account_and_forecast(
        &self,
        save: &[u8],
        world: &mut World,
    ) -> Result<
        (
            super::timed_account::Account,
            std::sync::Arc<crate::passenger_account::Forecast>,
        ),
        String,
    > {
        let forecast = self.forecast(save, world)?;
        prof::mark("after forecast");
        let costs = super::operating::Costs::with_prices(&mut world.api, &forecast.run_prices());
        let clock = world.header["clock"].as_f64().ok_or("Jam tidak valid")?;
        let upkeep = self.geo.upkeep(&mut world.api);
        let mut account =
            super::timed_account::Account::new(&forecast, &mut world.api, clock, &costs, upkeep);
        account.extras = crate::extras::Daily::new(&world.header, &world.api, &forecast);
        world.operating = Some(costs);
        prof::mark("account: costs + timed account + extras");
        Ok((account, forecast))
    }

    fn estimate(&self, save: &[u8], period: usize) -> Result<Value, String> {
        if period >= 5 {
            return Err("Periode perjalanan tidak tersedia".into());
        }
        let zones: Vec<_> = self.markets.iter().map(String::as_str).collect();
        let market = (!zones.is_empty()).then_some((
            self.index.as_slice(),
            self.drives.as_slice(),
            zones.as_slice(),
        ));
        commute(save, &self.packs, period, market)
    }
}

#[no_mangle]
pub extern "system" fn Java_world_nativegame_NativeRidership_estimate(
    mut env: JNIEnv,
    _: JClass,
    save: JByteArray,
    manifest: JString,
    period: jint,
) -> jstring {
    let result = (|| {
        let save = env.convert_byte_array(save).map_err(|e| e.to_string())?;
        let spec: String = env.get_string(&manifest).map_err(|e| e.to_string())?.into();
        let files: DemandFiles = serde_json::from_str(&spec).map_err(|e| e.to_string())?;
        let data = files.read()?;
        data.estimate(&save, period as usize)
    })()
    .unwrap_or_else(|e| json!({"error":e}));
    env.new_string(result.to_string())
        .map_or(std::ptr::null_mut(), |s| s.into_raw())
}
mod clusters;
#[cfg(test)]
mod legacy;
#[cfg(test)]
mod open_bench;
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn zone_rows_join_zones_and_pack_projects_positions() {
        let stride = crate::trip_cells::PURPOSE_STRIDE;
        let row = |lon: f64, v: f64| {
            let mut r = vec![lon, -6.2];
            r.extend((2..stride).map(|k| v + k as f64));
            r
        };
        let rows: ZoneRows = vec![
            ("jak".into(), [row(106.8, 0.), row(106.9, 1.)].concat()),
            ("bdg".into(), vec![]),
            ("bgr".into(), row(106.7, 2.)),
        ];
        assert_eq!(zone_rows(&rows, ALL_ZONES).unwrap().len(), 3 * stride);
        assert_eq!(zone_rows(&rows, "bgr").unwrap(), row(106.7, 2.));
        assert_eq!(zone_rows(&rows, "bdg").unwrap(), Vec::<f64>::new());
        assert!(zone_rows(&rows, "sby").is_none());
        let world = World::workshop();
        let all = zone_rows(&rows, ALL_ZONES).unwrap();
        let packed = pack_cells(world.api.world().net.frame(), &all);
        assert_eq!(packed.len(), all.len());
        for (p, r) in packed.chunks_exact(stride).zip(all.chunks_exact(stride)) {
            let xy = world.api.from_lonlat(r[0], r[1]);
            assert_eq!(p[..2], [xy[0] as f32, xy[1] as f32]);
            assert!(p[2..].iter().zip(&r[2..]).all(|(a, b)| *a == *b as f32));
        }
    }
    /// A small synthetic zone pack `id` with its frame's origin at `lon`, `lat`: its header (with
    /// the everyday layer's jobs) and cells.
    pub(super) fn zone_pack(id: &str, lon: f64, lat: f64) -> (String, Vec<u8>) {
        use trainworld_sim::demand::pack;
        let (mut x, mut y, mut pop, mut jobs, mut h3) = (vec![], vec![], vec![], vec![], vec![]);
        for i in 0..15 {
            for j in 0..15 {
                let (dx, dy) = (i as f32 - 7., j as f32 - 7.);
                x.push(324. * dx);
                y.push(324. * dy);
                let r = dx.hypot(dy);
                pop.push(2000. / (1. + r));
                jobs.push(if r < 3. { 3000. / (1. + r) } else { 50. });
                h3.push(1 + (15 * i + j) as u64);
            }
        }
        let city = pack::City { name: id.into(), h3, x, y, pop, jobs, region: vec![], gravity: None };
        let (header, mut bin) = pack::write(&city);
        let mut h: Value = serde_json::from_str(&header).unwrap();
        for name in ["errand_jobs", "leisure_jobs"] {
            let offset = bin.len();
            bin.extend(city.jobs.iter().flat_map(|v| v.to_le_bytes()));
            h["arrays"].as_array_mut().unwrap().push(json!({"name":name,"dtype":"f32","per":"cell","count":city.jobs.len(),"offset":offset}));
        }
        h["city"] = id.into();
        h["origin"] = json!({"lon":lon,"lat":lat});
        (h.to_string(), bin)
    }
    /// A workshop save with one running service.
    pub(super) fn served_save() -> Vec<u8> {
        let mut w = World::workshop();
        let t = w.header["clock"].as_f64().unwrap();
        w.build_service([0., 0.], [3500., 600.], "Hudson", t).unwrap();
        w.save(t).unwrap()
    }
    /// Android's paid parking and adverts on the Jakarta scenario (`jak.save`) and its city pack
    /// (WORLD_JAK_PACK: a folder with jak.json and jak.bin): the scale against the fares, and a
    /// dearer car park or an advert costing riders. Prints the figures for the report.
    #[test]
    #[ignore = "requires the Jakarta city pack"]
    fn jakarta_parking_and_adverts() {
        use crate::extras::{self, Daily};
        let dir = std::path::PathBuf::from(std::env::var("WORLD_JAK_PACK").unwrap());
        let packs = [LocalPack {
            header: std::fs::read_to_string(dir.join("jak.json")).unwrap(),
            cells: std::fs::read(dir.join("jak.bin")).unwrap(),
            country: "ID".into(),
        }];
        let mut w = World::open(include_bytes!(
            "../android-lib/src/main/assets/world-native/scenarios/jak.save"
        ))
        .unwrap();
        let clock = w.header["clock"].as_f64().unwrap();
        let net = &w.api.world().net;
        let stations: Vec<u32> = (0..net.node_count() as u32)
            .filter(|&n| net.is_station(n) && net.node_built[n as usize])
            .collect();
        w.api.set_unlimited(true);
        w.header["mode"] = "sandbox".into();
        let parks: Vec<u32> = stations
            .iter()
            .copied()
            .filter(|&n| w.api.set_station_upgrade(&[n], trainworld_sim::track::upgrades::PARK_RIDE, true) == 0)
            .collect();
        let run = |w: &World| {
            let save = w.save(clock).unwrap();
            let mut f = crate::passenger_account::Forecast::default();
            let out = solve(&save, &packs, &[0, 1, 2, 3, 4], None, Some(&mut f), None, None).unwrap();
            let rail: f64 = out.iter().map(|p| p["rail"].as_f64().unwrap()).sum();
            let back = World::open(&save).unwrap();
            (f, rail, back)
        };
        let set_fee = |w: &mut World, fee: f64, size: usize| {
            for &n in &parks {
                extras::set_park(w, n, fee, size, clock).unwrap();
            }
        };
        // the default fee, every station's car park small
        let (f, rail_5k, back) = run(&w);
        let fares: f64 = f.map_lines().values().map(|l| l.fares).sum();
        let (traffic, lines) = extras::traffic(&f, &back.api);
        let cars: f64 = parks.iter().map(|&n| f.parked(n)).sum();
        let daily = Daily::new(&back.header, &back.api, &f);
        let parking = daily.income(0., 86400.).0;
        let uncapped: f64 = parks.iter().map(|&n| f.parked(n)).sum::<f64>() * extras::rupiah(extras::FEE_DEFAULT);
        eprintln!("parking with room for every car: US$M {uncapped:.4}/day ({:.1}% of fares)", 100. * uncapped / f.map_lines().values().map(|l| l.fares).sum::<f64>());
        let boardings: f64 = lines.values().sum();
        eprintln!("stations {} parks {} boardings/day {boardings:.0} rail trips {rail_5k:.0}", stations.len(), parks.len());
        eprintln!("fares/day US$M {fares:.4}; parked cars/day {cars:.0}; parking/day US$M {parking:.4} ({:.1}% of fares)", 100. * parking / fares);
        let upkeep = extras::park_upkeep_day(&back.header, &back.api);
        eprintln!("parking upkeep/day US$M {upkeep:.4}");
        let mut busiest: Vec<(u32, f64)> = traffic.iter().map(|(&n, &v)| (n, v)).collect();
        busiest.sort_by(|a, b| b.1.total_cmp(&a.1));
        for &(n, people) in busiest.iter().take(6) {
            let (used, money) = extras::park_day(extras::park(&back.header, n), f.parked(n));
            let ad = people * extras::rupiah(extras::AD_STATION_RP);
            // the station's share of the fares by its boardings and alightings
            let share = fares * people / (2. * boardings);
            eprintln!(
                "  {} people/day {people:.0}: cars {:.0} (in slots {used:.0}) parking US$M {money:.4}; station advert US$M {ad:.4}/day = {:.1}% of its fares, contract US$M {:.2}",
                back.api.node_name(n), f.parked(n), 100. * ad / share, extras::ad_price(false, Some(ad))
            );
        }
        let mut most: Vec<(u32, f64)> = parks.iter().map(|&n| (n, f.parked(n))).collect();
        most.sort_by(|a, b| b.1.total_cmp(&a.1));
        for &(n, c) in most.iter().take(5) {
            eprintln!("  most parked: {} cars {c:.0}", back.api.node_name(n));
        }
        for (&l, &riders) in lines.iter().take(6) {
            let ad = riders * extras::rupiah(extras::AD_TRAIN_RP);
            eprintln!("  line {} riders/day {riders:.0}: train advert US$M {ad:.4}/day = {:.1}% of fares/rider, contract US$M {:.2}", back.api.line_name(l), 100. * ad / (fares * riders / boardings), extras::ad_price(true, Some(ad)));
        }
        assert!(cars > 0., "Jakarta's commuters park at the stations");
        for size in 1..3 {
            let money: f64 = parks.iter().map(|&n| extras::park_day(extras::Park { fee: extras::FEE_DEFAULT, size }, f.parked(n)).1).sum();
            eprintln!("every car park {}: parking US$M {money:.4}/day ({:.1}% of fares)", extras::SIZES[size].0, 100. * money / fares);
        }
        // free parking rides more than the dearest
        set_fee(&mut w, 0., 2);
        let (free, rail_free, _) = run(&w);
        set_fee(&mut w, extras::FEE_MAX, 2);
        let (dear, rail_dear, _) = run(&w);
        let cars_of = |f: &crate::passenger_account::Forecast| parks.iter().map(|&n| f.parked(n)).sum::<f64>();
        eprintln!("rail trips: free {rail_free:.0}, Rp 5.000 {rail_5k:.0}, Rp 20.000 {rail_dear:.0}; cars: free {:.0}, Rp 20.000 {:.0}", cars_of(&free), cars_of(&dear));
        assert!(rail_free > rail_dear);
        assert!(cars_of(&free) > cars_of(&dear));
        // an advert at the busiest station: fewer people there
        set_fee(&mut w, extras::FEE_DEFAULT, 0);
        let top = busiest[0].0;
        extras::set_ad(&mut w, false, top, true, clock).unwrap();
        let (ad, _, back) = run(&w);
        let after = extras::traffic(&ad, &back.api).0[&top];
        eprintln!("advert at {}: people/day {:.0} -> {after:.0} ({:+.2}%)", back.api.node_name(top), busiest[0].1, 100. * (after / busiest[0].1 - 1.));
        assert!(after < busiest[0].1);
        // a train advert on the first line
        extras::set_ad(&mut w, false, top, false, clock).unwrap();
        let (&l0, &r0) = lines.iter().next().unwrap();
        extras::set_ad(&mut w, true, l0, true, clock).unwrap();
        let (ad, _, back) = run(&w);
        let r1 = extras::traffic(&ad, &back.api).1[&l0];
        eprintln!("train advert on {}: riders/day {r0:.0} -> {r1:.0} ({:+.2}%)", back.api.line_name(l0), 100. * (r1 / r0 - 1.));
        assert!(r1 < r0);
    }
    /// T-325: a zone no station reaches has, solved bare (the web aux worker's `openBare`), the
    /// very trip rows a solve of the network gives it.
    #[test]
    fn bare_zone_is_what_a_solve_gives_a_zone_no_station_reaches() {
        let save = served_save();
        let (header, cells) = zone_pack("far", 120., -30.);
        let packs = [LocalPack { header: header.clone(), cells: cells.clone(), country: String::new() }];
        let mut rows = ZoneRows::new();
        solve(&save, &packs, &[0, 1, 2, 3, 4], None, None, None, Some(TripRows::Into(ALL_ZONES, true, &mut rows))).unwrap();
        let (id, bare) = solve_bare(&header, &cells).unwrap();
        assert_eq!(id, "far");
        assert_eq!(rows.len(), 1);
        assert!(!bare.is_empty());
        assert_eq!(rows[0].1.len(), bare.len());
        let stride = crate::trip_cells::PURPOSE_STRIDE;
        let mut bad = std::collections::BTreeMap::new();
        for (k, (a, b)) in rows[0].1.iter().zip(&bare).enumerate() {
            if (a - b).abs() > 1e-4 * a.abs().max(1.) {
                let e = bad.entry(k % stride).or_insert((0, 0f64, 0f64));
                e.0 += 1; e.1 += a; e.2 += b;
            }
        }
        let tot: Vec<f64> = (0..10).map(|c| rows[0].1.chunks_exact(stride).map(|r| r[c]).sum::<f64>()).collect();
        let totb: Vec<f64> = (0..10).map(|c| bare.chunks_exact(stride).map(|r| r[c]).sum::<f64>()).collect();
        assert!(bad.is_empty(), "{bad:?}\n{tot:?}\n{totb:?}");
    }
    /// The lenses' manifest with zones in view (`bare`) reads the clock's solve of the same
    /// manifest without them (one cache entry, the very rows), each bare zone's rows after.
    #[test]
    fn lens_with_zones_in_view_reads_the_clock_solve() {
        let dir = std::env::temp_dir().join(format!("bare-lens-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let write = |id: &str, lon: f64, lat: f64| -> [String; 2] {
            let (h, c) = zone_pack(id, lon, lat);
            let hp = dir.join(format!("{id}.json"));
            let cp = dir.join(format!("{id}.bin"));
            std::fs::write(&hp, h).unwrap();
            std::fs::write(&cp, c).unwrap();
            [hp.display().to_string(), cp.display().to_string()]
        };
        let home = write("nyx", -73.985, 40.758);
        let viewed = write("far", 120., -30.);
        let save = served_save();
        let clock: DemandFiles = serde_json::from_value(json!({"local":[home],"markets":[]})).unwrap();
        let lens: DemandFiles = serde_json::from_value(json!({"local":[home],"markets":[],"bare":[viewed]})).unwrap();
        let (clock, lens) = (clock.read().unwrap(), lens.read().unwrap());
        assert!(clock.files == lens.files, "one cache key");
        let mut world = World::open(&save).unwrap();
        clock.account_and_forecast(&save, &mut world).unwrap();
        let rows = |inputs: &Inputs| {
            let mut world = World::open(&save).unwrap();
            inputs.solved(&mut world, true).unwrap().unwrap().1
        };
        let solved = rows(&clock);
        assert!(std::sync::Arc::ptr_eq(&solved, &rows(&lens)), "the lens solved again");
        let own = clock.trip_cells(&save, ALL_ZONES).unwrap();
        let all = lens.trip_cells(&save, ALL_ZONES).unwrap();
        assert_eq!(lens.trip_cells(&save, "nyx").unwrap(), own);
        let frame = world.api.world().net.frame();
        let far = pack_cells(frame, &bare_rows(&viewed).unwrap().1);
        assert!(!far.is_empty());
        assert_eq!(lens.trip_cells(&save, "far").unwrap(), far);
        assert_eq!(all, [own, far].concat());
        // the bare zone is solved once
        let kept = bare_rows(&viewed).unwrap();
        assert!(std::sync::Arc::ptr_eq(&kept, &bare_rows(&viewed).unwrap()));
        let _ = std::fs::remove_dir_all(&dir);
    }
    /// The trip lenses read the clock's solve (`Inputs::trip_cells` after `account_and_forecast`)
    /// and draw exactly what their own solve gave (the old `tripCells`: every period kept, no
    /// forecast), and times both. Inputs as `NativeRidership.inputs` makes them, from
    /// WORLD_CITY_DATA (packs, `market-drives.bin`, boundaries), WORLD_CITY, WORLD_MARKET_INDEX and
    /// WORLD_SAVE. WORLD_LENS_PHASE=before|after runs only the clock's solve, before or after the
    /// lenses joined it (peak memory per run).
    #[test]
    #[ignore = "requires the pinned city packs and a network save"]
    fn trip_lens_from_clock_solve() {
        use std::time::Instant;
        let dir = std::env::var("WORLD_CITY_DATA").unwrap();
        let home = std::env::var("WORLD_CITY").unwrap();
        let save = std::fs::read(std::env::var("WORLD_SAVE").unwrap()).unwrap();
        let zones = crate::demand_zones::plan(&save, std::path::Path::new(&dir)).unwrap();
        let ids = |k: &str| -> Vec<String> {
            zones[k]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v.as_str().unwrap().to_owned())
                .collect()
        };
        let mut local = vec![home.clone()];
        local.extend(ids("local").into_iter().filter(|z| *z != home));
        let mut markets = ids("markets");
        if !markets.contains(&home) {
            markets.push(home.clone());
        }
        let spec = json!({
            "local": local.iter().map(|z| [format!("{dir}/{z}.json"), format!("{dir}/{z}.bin")]).collect::<Vec<_>>(),
            "markets": markets.iter().map(|z| format!("{dir}/{z}.market.json")).collect::<Vec<_>>(),
            "index": std::env::var("WORLD_MARKET_INDEX").unwrap(),
            "drives": format!("{dir}/market-drives.bin"),
            "boundaries": dir,
        });
        let files: DemandFiles = serde_json::from_value(spec).unwrap();
        let world = World::open(&save).unwrap();
        let lines = world
            .api
            .world()
            .svc
            .lines
            .iter()
            .filter(|s| s.running)
            .count();
        eprintln!("local {local:?}, markets {markets:?}, running lines {lines}");
        let t = Instant::now();
        let data = files.read().unwrap();
        eprintln!("read inputs: {:?}", t.elapsed());
        let zone_ids: Vec<_> = data.markets.iter().map(String::as_str).collect();
        let market = Some((data.index.as_slice(), data.drives.as_slice(), &zone_ids[..]));
        match std::env::var("WORLD_LENS_PHASE").as_deref() {
            Ok("before") => {
                let t = Instant::now();
                let mut f = crate::passenger_account::Forecast::default();
                solve(
                    &save,
                    &data.packs,
                    &[0, 1, 2, 3, 4],
                    market,
                    Some(&mut f),
                    Some(&data.geo),
                    None,
                )
                .unwrap();
                eprintln!("clock solve without the lenses' rows: {:?}", t.elapsed());
                return;
            }
            Ok("after") => {
                let t = Instant::now();
                let mut world = World::open(&save).unwrap();
                data.account_and_forecast(&save, &mut world).unwrap();
                eprintln!("clock solve with the lenses' rows: {:?}", t.elapsed());
                return;
            }
            _ => {}
        }
        // the old tripCells: its own solve, every period kept
        let t = Instant::now();
        let mut rows = ZoneRows::new();
        solve(
            &save,
            &data.packs,
            &[0, 1, 2, 3, 4],
            market,
            None,
            None,
            Some(TripRows::Into(ALL_ZONES, true, &mut rows)),
        )
        .unwrap();
        let frame = World::open(&save).unwrap().api.world().net.frame();
        let packed = |id: &str| {
            let rows = zone_rows(&rows, id).unwrap();
            let fresh = World::open(&save).unwrap();
            // the old tripCells' projection, through the editor's API
            let mut out = Vec::with_capacity(rows.len());
            for row in rows.chunks_exact(crate::trip_cells::PURPOSE_STRIDE) {
                out.extend(
                    fresh
                        .api
                        .from_lonlat(row[0], row[1])
                        .into_iter()
                        .map(|v| v as f32),
                );
                out.extend(row[2..].iter().map(|v| *v as f32));
            }
            assert_eq!(out, pack_cells(frame, &rows));
            out
        };
        let expected = packed(ALL_ZONES);
        eprintln!(
            "lens, own solve (before): {:?}, {} cells",
            t.elapsed(),
            expected.len() / crate::trip_cells::PURPOSE_STRIDE
        );
        // the clock's solve, then the lens on the same network
        FORECAST.lock().unwrap().clear();
        let t = Instant::now();
        let mut world = World::open(&save).unwrap();
        let (_, forecast) = data.account_and_forecast(&save, &mut world).unwrap();
        eprintln!("clock solve with the lenses' rows: {:?}", t.elapsed());
        let t = Instant::now();
        let got = files.read().unwrap().trip_cells(&save, ALL_ZONES).unwrap();
        eprintln!("lens after the clock (after): {:?}", t.elapsed());
        assert_eq!(got.len(), expected.len());
        assert!(
            got.iter()
                .zip(&expected)
                .all(|(a, b)| a.to_bits() == b.to_bits()),
            "lens cells differ"
        );
        for zone in &local {
            let one = data.trip_cells(&save, zone).unwrap();
            assert_eq!(one, packed(zone), "{zone}");
        }
        // the same forecast again, from the cache
        let mut again = World::open(&save).unwrap();
        assert!(std::sync::Arc::ptr_eq(
            &forecast,
            &data.forecast(&save, &mut again).unwrap()
        ));
        // an edit away and back: the lens solves once more, then reads its own
        let mut edited = World::open(&save).unwrap();
        edited.header["fares"]["lensProbe"] = 1.into();
        let other = edited
            .save(edited.header["clock"].as_f64().unwrap())
            .unwrap();
        let t = Instant::now();
        data.trip_cells(&other, ALL_ZONES).unwrap();
        eprintln!("lens on another network (own solve): {:?}", t.elapsed());
        let t = Instant::now();
        assert_eq!(data.trip_cells(&save, ALL_ZONES).unwrap(), got);
        data.trip_cells(&other, ALL_ZONES).unwrap();
        eprintln!("both lenses again from the cache: {:?}", t.elapsed());
        // WORLD_VIEWED: zones in view that no station reaches (a pan to a neighbour). The lens
        // carries them bare, as the web does, and still reads the clock's solve; before, they joined
        // the lens's own solve (local and market both) and the lens solved again.
        let Ok(viewed) = std::env::var("WORLD_VIEWED") else {
            return;
        };
        let viewed: Vec<_> = viewed.split(',').filter(|z| !local.iter().any(|l| l == z)).collect();
        let pair = |z: &str| [format!("{dir}/{z}.json"), format!("{dir}/{z}.bin")];
        let mut lens = serde_json::to_value(&spec_of(&local, &markets, &dir)).unwrap();
        lens["bare"] = json!(viewed.iter().map(|z| pair(z)).collect::<Vec<_>>());
        let lens: DemandFiles = serde_json::from_value(lens).unwrap();
        let t = Instant::now();
        let got = lens.read().unwrap().trip_cells(&save, ALL_ZONES).unwrap();
        eprintln!("lens with {viewed:?} in view, first (bare solve): {:?}", t.elapsed());
        let t = Instant::now();
        assert_eq!(lens.read().unwrap().trip_cells(&save, ALL_ZONES).unwrap(), got);
        eprintln!("lens with {viewed:?} in view, again: {:?}", t.elapsed());
        assert_eq!(got[..expected.len()], expected[..], "the clock's zones as the clock solved them");
        let mut old_local = local.clone();
        let mut old_markets = markets.clone();
        for z in &viewed {
            old_local.push(z.to_string());
            if !old_markets.iter().any(|m| m == z) {
                old_markets.push(z.to_string());
            }
        }
        let old: DemandFiles = serde_json::from_value(spec_of(&old_local, &old_markets, &dir)).unwrap();
        let t = Instant::now();
        old.read().unwrap().trip_cells(&save, ALL_ZONES).unwrap();
        eprintln!("lens with {viewed:?} in its own solve (before): {:?}", t.elapsed());
    }
    fn spec_of(local: &[String], markets: &[String], dir: &str) -> Value {
        json!({
            "local": local.iter().map(|z| [format!("{dir}/{z}.json"), format!("{dir}/{z}.bin")]).collect::<Vec<_>>(),
            "markets": markets.iter().map(|z| format!("{dir}/{z}.market.json")).collect::<Vec<_>>(),
            "index": std::env::var("WORLD_MARKET_INDEX").unwrap(),
            "drives": format!("{dir}/market-drives.bin"),
            "boundaries": dir,
        })
    }
    /// The purpose filter's rows (`trip_cells::purpose_rows`) against every purpose's: the same
    /// cells and totals in the first eight counts, and the seven purposes never above them (the
    /// longer trips make the rest). WORLD_CITY_DATA holds `<city>.json/.bin/.market.json` and
    /// `market-drives.bin`; WORLD_MARKET_INDEX the regional index; WORLD_SAVE a network save.
    /// The Traffic view's riders per map filter purpose (`purpose_spans`) against every purpose's
    /// (`spans`, unchanged): one row of seven a span, none negative, together never above the
    /// span's riders (the longer trips make the rest), on rail and bus lines both. Inputs as in
    /// `purpose_cells`, the boundaries in WORLD_CITY_DATA too.
    #[test]
    #[ignore = "requires the pinned city pack and an original network save"]
    fn purpose_traffic() {
        let dir = std::env::var("WORLD_CITY_DATA").unwrap();
        let id = std::env::var("WORLD_CITY").unwrap();
        let save = std::fs::read(std::env::var("WORLD_SAVE").unwrap()).unwrap();
        let spec = json!({
            "local": [[format!("{dir}/{id}.json"), format!("{dir}/{id}.bin")]],
            "markets": [format!("{dir}/{id}.market.json")],
            "index": std::env::var("WORLD_MARKET_INDEX").unwrap(),
            "drives": format!("{dir}/market-drives.bin"),
            "boundaries": dir,
        });
        let files: DemandFiles = serde_json::from_value(spec).unwrap();
        let mut world = World::open(&save).unwrap();
        let forecast = files.read().unwrap().forecast(&save, &mut world).unwrap();
        crate::operating::Costs::with_prices(&mut world.api, &forecast.run_prices());
        let layers = serde_json::to_value(crate::network_layers::build(
            &world.api,
            &forecast.map_lines(),
        ))
        .unwrap();
        let col = |k: &str| -> Vec<f64> {
            layers[k]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v.as_f64().unwrap())
                .collect()
        };
        let (spans, parts) = (col("spans"), col("purpose_spans"));
        let np = crate::trip_cells::PURPOSES.len();
        assert!(!spans.is_empty());
        assert_eq!(spans.len() / 5 * np, parts.len());
        let (mut all, mut filtered, mut bus) = (0., vec![0.; np], 0.);
        for (s, p) in spans.chunks_exact(5).zip(parts.chunks_exact(np)) {
            assert!(p.iter().all(|v| *v >= 0.), "negative riders {p:?}");
            let sum: f64 = p.iter().sum();
            assert!(
                sum <= s[3] * 1.0001 + 0.01,
                "purposes {sum} above the span's {}",
                s[3]
            );
            all += s[3];
            for (f, v) in filtered.iter_mut().zip(p) {
                *f += v;
            }
            if world.api.is_bus(s[0] as u32) {
                bus += sum;
            }
        }
        let shares: Vec<_> = crate::trip_cells::PURPOSES
            .iter()
            .zip(&filtered)
            .map(|((n, _), v)| format!("{n} {:.1}%", 100. * v / all))
            .collect();
        eprintln!(
            "spans {}, riders-km rows {all:.0}, bus by purpose {bus:.0}: {}",
            spans.len() / 5,
            shares.join(", ")
        );
        assert!(filtered[0] > 0., "no work riders");
    }
    #[test]
    #[ignore = "requires the pinned city pack and an original network save"]
    fn purpose_cells() {
        let dir = std::path::PathBuf::from(std::env::var("WORLD_CITY_DATA").unwrap());
        let id = std::env::var("WORLD_CITY").unwrap();
        let read = |p: std::path::PathBuf| std::fs::read(p).unwrap();
        let save = read(std::env::var("WORLD_SAVE").unwrap().into());
        // WORLD_LOCAL_PACKS: the zones of the solve (default WORLD_CITY); WORLD_CITY `*` asks for all
        let locals = std::env::var("WORLD_LOCAL_PACKS").unwrap_or_else(|_| id.clone());
        let headers: Vec<_> = locals
            .split(',')
            .map(|z| std::fs::read_to_string(dir.join(format!("{z}.market.json"))).unwrap())
            .collect();
        let packs: Vec<_> = locals
            .split(',')
            .zip(&headers)
            .map(|(z, zone)| LocalPack {
                header: std::fs::read_to_string(dir.join(format!("{z}.json"))).unwrap(),
                cells: read(dir.join(format!("{z}.bin"))),
                country: serde_json::from_str::<Value>(zone).unwrap()["country"]
                    .as_str()
                    .unwrap_or("")
                    .to_owned(),
            })
            .collect();
        let index = read(std::env::var("WORLD_MARKET_INDEX").unwrap().into());
        let drives = read(dir.join("market-drives.bin"));
        let zones: Vec<_> = headers.iter().map(String::as_str).collect();
        let market = Some((index.as_slice(), drives.as_slice(), &zones[..]));
        let run = |by_purpose| {
            let mut cells = Vec::new();
            solve(
                &save,
                &packs,
                &[0, 1, 2, 3, 4],
                market,
                None,
                None,
                Some(TripRows::Into(&id, by_purpose, &mut cells)),
            )
            .unwrap();
            zone_rows(&cells, &id).unwrap()
        };
        let (all, parts) = (run(false), run(true));
        let stride = crate::trip_cells::PURPOSE_STRIDE;
        assert_eq!(all.len() % 10, 0);
        assert_eq!(parts.len() % stride, 0);
        assert_eq!(all.len() / 10, parts.len() / stride, "cells");
        let names = crate::trip_cells::PURPOSES.map(|p| p.0);
        let mut sums = vec![0f64; 1 + names.len()];
        for (a, p) in all.chunks_exact(10).zip(parts.chunks_exact(stride)) {
            for k in 0..10 {
                assert!(
                    (a[k] - p[k]).abs() <= 1e-6 * a[k].abs().max(1.),
                    "column {k}: {} vs {}",
                    a[k],
                    p[k]
                );
            }
            for k in 0..8 {
                let filtered: f64 = (0..names.len()).map(|j| p[10 + 8 * j + k]).sum();
                assert!(
                    filtered <= a[2 + k] * 1.0001 + 0.01,
                    "purposes {filtered} above every purpose's {}",
                    a[2 + k]
                );
            }
            for (j, s) in sums.iter_mut().enumerate() {
                *s += p[2 + 8 * j..10 + 8 * j].iter().sum::<f64>();
            }
        }
        let shares: Vec<_> = names
            .iter()
            .zip(&sums[1..])
            .map(|(n, s)| format!("{n} {:.1}%", 100. * s / sums[0]))
            .collect();
        eprintln!(
            "cells {}, legs {:.0}: {}",
            all.len() / 10,
            sums[0],
            shares.join(", ")
        );
        assert!(
            names
                .iter()
                .zip(&sums[1..])
                .all(|(n, s)| *s > 0. || *n == "airport"),
            "a purpose with no trips"
        );
    }
    #[test]
    #[ignore = "requires the pinned city pack and an original network save"]
    fn city_commute() {
        let dir = std::path::PathBuf::from(std::env::var("WORLD_CITY_DATA").unwrap());
        let id = std::env::var("WORLD_CITY").unwrap();
        let read = std::fs::read;
        let save = read(std::path::PathBuf::from(
            std::env::var("WORLD_SAVE").unwrap(),
        ))
        .unwrap();
        let locals = std::env::var("WORLD_LOCAL_PACKS").unwrap_or_else(|_| id.clone());
        let packs: Vec<_> = locals
            .split(',')
            .map(|z| {
                let zone: Value =
                    serde_json::from_slice(&read(dir.join(format!("{z}.market.json"))).unwrap())
                        .unwrap();
                LocalPack {
                    header: std::fs::read_to_string(dir.join(format!("{z}.json"))).unwrap(),
                    cells: read(dir.join(format!("{z}.bin"))).unwrap(),
                    country: zone["country"].as_str().unwrap_or("").to_owned(),
                }
            })
            .collect();
        let base = std::env::var("WORLD_MARKET_INDEX").ok();
        let mi = base.as_ref().map(|p| std::fs::read(p).unwrap());
        let drives = base
            .as_ref()
            .map(|_| std::fs::read(dir.join("market-drives.bin")).unwrap());
        let market_zones = std::env::var("WORLD_MARKET_ZONES").unwrap_or_else(|_| id.clone());
        let zone_headers: Vec<_> = market_zones
            .split(',')
            .map(|z| std::fs::read_to_string(dir.join(format!("{z}.market.json"))).unwrap())
            .collect();
        let zones: Vec<_> = zone_headers.iter().map(String::as_str).collect();
        let market = mi
            .as_ref()
            .zip(drives.as_ref())
            .map(|(i, d)| (i.as_slice(), d.as_slice(), zones.as_slice()));
        let period = std::env::var("WORLD_PERIOD").map_or(0, |value| {
            value.parse::<usize>().expect("WORLD_PERIOD must be 0..4")
        });
        assert!(period < 5);
        if let Ok(dir) = std::env::var("WORLD_ACCOUNT_EXPORT") {
            let mut forecast = crate::passenger_account::Forecast::default();
            let zone_ids = market_zones
                .split(',')
                .map(str::to_owned)
                .collect::<Vec<_>>();
            let geo = crate::demand_zones::Geography::read(
                &std::path::PathBuf::from(std::env::var("WORLD_CITY_DATA").unwrap()),
                &zone_ids,
            )
            .unwrap();
            let mut cells = Vec::new();
            let output = std::env::var("WORLD_TRIP_EXPORT").ok();
            // with each filter purpose's counts after every purpose's (`trip_cells::purpose_rows`)
            let by_purpose = std::env::var("WORLD_TRIP_PURPOSES").is_ok();
            solve(
                &save,
                &packs,
                &[0, 1, 2, 3, 4],
                market,
                Some(&mut forecast),
                Some(&geo),
                output
                    .as_ref()
                    .map(|_| TripRows::Into(id.as_str(), by_purpose, &mut cells)),
            )
            .unwrap();
            if let Some(path) = output {
                let cells = zone_rows(&cells, &id).unwrap();
                std::fs::write(path, serde_json::to_vec(&cells).unwrap()).unwrap();
            }
            let dir = std::path::PathBuf::from(dir);
            std::fs::create_dir_all(&dir).unwrap();
            if let Ok(reference) = std::env::var("WORLD_REFERENCE_CHECKPOINT") {
                let reference = World::open(&std::fs::read(reference).unwrap()).unwrap();
                let mut world = World::open(&save).unwrap();
                super::install_streets(&mut world, &packs).unwrap();
                let costs =
                    crate::operating::Costs::with_prices(&mut world.api, &forecast.run_prices());
                if let Ok(out) = std::env::var("WORLD_NETWORK_LAYERS") {
                    std::fs::write(
                        out,
                        serde_json::to_vec(&crate::network_layers::build(
                            &world.api,
                            &forecast.map_lines(),
                        ))
                        .unwrap(),
                    )
                    .unwrap();
                }
                let upkeep = geo.upkeep(&mut world.api);
                let mut account = crate::timed_account::Account::new(
                    &forecast,
                    &mut world.api,
                    world.header["clock"].as_f64().unwrap(),
                    &costs,
                    upkeep,
                );
                if let Ok(path) = std::env::var("WORLD_PREVIEW_REFERENCE") {
                    let reference: Value =
                        serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
                    let time = reference["clock"].as_f64().unwrap();
                    let rows = crate::train_loads::Loads::new(&mut world, time)
                        .unwrap()
                        .rows(&world, time);
                    std::fs::write(
                        dir.join("trainLoads.json"),
                        json!({"clock":time,"rows":rows}).to_string(),
                    )
                    .unwrap();
                }
                world.operating = Some(costs);
                crate::finance::prepare_session(&mut world);
                crate::finance::tick_with_account(
                    &mut world,
                    reference.header["clock"].as_f64().unwrap(),
                    Some(&mut account),
                );
                std::fs::write(dir.join("settled.json"), world.header.to_string()).unwrap();
            }
            for day in 0..6 {
                let (packed, arrive) = forecast.riders(day);
                std::fs::write(
                    dir.join(format!("riders{day}.json")),
                    json!({ "day":day, "packed":packed, "arrive":arrive }).to_string(),
                )
                .unwrap();
            }
            std::fs::write(
                dir.join("transfers.json"),
                json!({"packed":forecast.transfers()}).to_string(),
            )
            .unwrap();
            std::fs::write(
                dir.join("income.json"),
                serde_json::to_vec(&forecast.income()).unwrap(),
            )
            .unwrap();
        }
        let r = commute(&save, &packs, period, market).unwrap();
        if market.is_some() {
            assert!(r["regionalTrips"].as_f64().unwrap() > 0.)
        }
        eprintln!("{r}");
        if let Ok(path) = std::env::var("WORLD_RESULT_EXPORT") {
            std::fs::write(path, r.to_string()).unwrap();
        }
        assert_eq!(r["rounds"].as_f64(), Some(3.0));
        assert!(r["outingsRail"].as_f64().unwrap() > 0.);
        assert!(r["rail"].as_f64().unwrap() > 0.);
        assert!(r["rail"].as_f64().unwrap() < r["trips"].as_f64().unwrap());
        assert!(r["boardings"].as_f64().unwrap() > 0.);
    }
}

#[no_mangle]
pub extern "system" fn Java_world_nativegame_NativeRidership_tripCells(
    mut env: JNIEnv,
    _: JClass,
    bytes: JByteArray,
    manifest: JString,
    city: JString,
) -> jni::sys::jfloatArray {
    let calculate = || -> Result<_, String> {
        let save = env.convert_byte_array(bytes).map_err(|e| e.to_string())?;
        let spec: String = env.get_string(&manifest).map_err(|e| e.to_string())?.into();
        let city: String = env.get_string(&city).map_err(|e| e.to_string())?.into();
        let files: DemandFiles = serde_json::from_str(&spec).map_err(|e| e.to_string())?;
        let packed = files.read()?.trip_cells(&save, &city)?;
        let size = i32::try_from(packed.len()).map_err(|e| e.to_string())?;
        let array = env.new_float_array(size).map_err(|e| e.to_string())?;
        env.set_float_array_region(&array, 0, &packed)
            .map_err(|e| e.to_string())?;
        Ok(array.into_raw())
    };
    match calculate() {
        Ok(array) => array,
        Err(reason) => {
            let _ = env.throw_new("java/lang/IllegalStateException", reason);
            std::ptr::null_mut()
        }
    }
}

/// `LENS_STAGE`: what a running `tripCells` is doing, for the lens's progress line.
#[no_mangle]
pub extern "system" fn Java_world_nativegame_NativeRidership_tripCellsStage(
    _: JNIEnv,
    _: JClass,
) -> jint {
    LENS_STAGE.load(std::sync::atomic::Ordering::Relaxed)
}

#[no_mangle]
pub extern "system" fn Java_world_nativegame_NativeRidership_networkLayers(
    mut env: JNIEnv,
    _: JClass,
    bytes: JByteArray,
    manifest: JString,
) -> jstring {
    let calculate = || -> Result<String, String> {
        let save = env.convert_byte_array(bytes).map_err(|e| e.to_string())?;
        let spec: String = env.get_string(&manifest).map_err(|e| e.to_string())?.into();
        let files: DemandFiles = serde_json::from_str(&spec).map_err(|e| e.to_string())?;
        let mut world = World::open(&save).ok_or("Simpanan tidak dapat dibaca")?;
        let forecast = files.read()?.forecast(&save, &mut world)?;
        super::operating::Costs::with_prices(&mut world.api, &forecast.run_prices());
        let mut layers = crate::network_layers::build(&world.api, &forecast.map_lines());
        layers.project(&world.api);
        serde_json::to_string(&layers).map_err(|e| e.to_string())
    };
    match calculate() {
        Ok(rows) => env
            .new_string(rows)
            .map_or(std::ptr::null_mut(), |s| s.into_raw()),
        Err(reason) => {
            let _ = env.throw_new("java/lang/IllegalStateException", reason);
            std::ptr::null_mut()
        }
    }
}
