//! The map's geometry packed for Android (`Engine.geometryBin`, decoded by `WorldGeometry.kt`).
//!
//! `Engine.geometry` sent everything as one JSON text: ~19 MB on Seluruh Indonesia, nearly all of
//! it the routes' and tracks' coordinate lists, which the phone then parsed into millions of boxed
//! numbers at open and after every edit. Here the rows stay JSON (small: names, colours, kinds,
//! stations, bands…) and the long integer lists ride apart as zigzag deltas in LEB128 varints, which
//! `WorldGeometry.kt` reads straight into the `FloatArray`/`IntArray` the map layers draw from.
//!
//! Layout (version 1), every count and value an unsigned LEB128 varint:
//! ```text
//! "TWGB" 1
//! headLen, head (UTF-8 JSON: the whole geometry, minus routes[].points/at and tracks[].points/heights)
//! routeCount, per route (in head.routes order): n, n zigzag deltas of points; m, m zigzag deltas of at
//! trackCount, per track (in head.tracks order): n, n zigzag deltas of points; h+1 (0: no heights), h zigzag deltas
//! ```
//! Points are deltas from the previous value two places back (x from x, y from y), starting from 0;
//! `at` and heights from the previous value. Differences wrap in 32 bits, so every i32 round-trips.

use serde_json::{json, Value};

pub(crate) const MAGIC: &[u8; 4] = b"TWGB";
pub(crate) const VERSION: u8 = 1;

/// A passenger line's drawn path: `run_polyline` rounded to whole units, and per point its path
/// entry (`line_bands::route_entries`), empty when the two do not line up.
pub(crate) struct Route {
    pub points: Vec<i32>,
    pub at: Vec<u32>,
}

/// A track edge's centre line, rounded, and its per-point heights on a ramp (`rail_detail::heights`).
pub(crate) struct Track {
    pub points: Vec<i32>,
    pub heights: Option<Vec<i32>>,
}

/// The geometry split in two: `head` holds `routes` and `tracks` rows without their lists.
pub(crate) struct Parts {
    pub head: Value,
    pub routes: Vec<Route>,
    pub tracks: Vec<Track>,
}

impl Parts {
    /// The JSON `Engine.geometry` has always sent.
    pub fn into_json(self) -> Value {
        let mut head = self.head;
        if let Some(rows) = head["routes"].as_array_mut() {
            for (row, r) in rows.iter_mut().zip(self.routes) {
                row["points"] = json!(r.points);
                row["at"] = json!(r.at);
            }
        }
        if let Some(rows) = head["tracks"].as_array_mut() {
            for (row, t) in rows.iter_mut().zip(self.tracks) {
                if let Some(h) = t.heights {
                    row["heights"] = json!(h);
                }
                row["points"] = json!(t.points);
            }
        }
        head
    }

    pub fn encode(&self) -> Vec<u8> {
        let head = serde_json::to_vec(&self.head).unwrap_or_default();
        let lists: usize = self.routes.iter().map(|r| r.points.len() + r.at.len()).sum::<usize>()
            + self.tracks.iter().map(|t| t.points.len() + t.heights.as_ref().map_or(0, Vec::len)).sum::<usize>();
        let mut out = Vec::with_capacity(head.len() + lists * 2 + 64);
        out.extend_from_slice(MAGIC);
        out.push(VERSION);
        varint(&mut out, head.len() as u32);
        out.extend_from_slice(&head);
        varint(&mut out, self.routes.len() as u32);
        for r in &self.routes {
            points(&mut out, &r.points);
            deltas(&mut out, r.at.iter().map(|&v| v as i32), r.at.len());
        }
        varint(&mut out, self.tracks.len() as u32);
        for t in &self.tracks {
            points(&mut out, &t.points);
            match &t.heights {
                None => varint(&mut out, 0),
                Some(h) => {
                    varint(&mut out, h.len() as u32 + 1);
                    for_deltas(&mut out, h.iter().copied());
                }
            }
        }
        out
    }
}

fn varint(out: &mut Vec<u8>, mut v: u32) {
    while v >= 0x80 {
        out.push(v as u8 | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

fn zigzag(v: i32) -> u32 {
    ((v << 1) ^ (v >> 31)) as u32
}

fn for_deltas(out: &mut Vec<u8>, values: impl Iterator<Item = i32>) {
    let mut last = 0i32;
    for v in values {
        varint(out, zigzag(v.wrapping_sub(last)));
        last = v;
    }
}

fn deltas(out: &mut Vec<u8>, values: impl Iterator<Item = i32>, n: usize) {
    varint(out, n as u32);
    for_deltas(out, values);
}

fn points(out: &mut Vec<u8>, p: &[i32]) {
    varint(out, p.len() as u32);
    let mut last = [0i32; 2];
    for (i, &v) in p.iter().enumerate() {
        varint(out, zigzag(v.wrapping_sub(last[i & 1])));
        last[i & 1] = v;
    }
}

/// The reader `WorldGeometry.kt` mirrors, back to `Engine.geometry`'s JSON (tests).
#[cfg(test)]
pub(crate) fn decode(bytes: &[u8]) -> Option<Value> {
    struct R<'a>(&'a [u8], usize);
    impl R<'_> {
        fn u(&mut self) -> Option<u32> {
            let mut v = 0u32;
            for shift in (0..35).step_by(7) {
                let b = *self.0.get(self.1)?;
                self.1 += 1;
                v |= ((b & 0x7f) as u32) << shift;
                if b < 0x80 {
                    return Some(v);
                }
            }
            None
        }
        fn list(&mut self, n: usize, stride: usize) -> Option<Vec<i32>> {
            let mut last = [0i32; 2];
            let mut out = Vec::with_capacity(n);
            for i in 0..n {
                let z = self.u()?;
                let d = ((z >> 1) as i32) ^ -((z & 1) as i32);
                let k = if stride == 2 { i & 1 } else { 0 };
                last[k] = last[k].wrapping_add(d);
                out.push(last[k]);
            }
            Some(out)
        }
    }
    if bytes.get(..4)? != MAGIC || *bytes.get(4)? != VERSION {
        return None;
    }
    let mut r = R(bytes, 5);
    let n = r.u()? as usize;
    let mut head: Value = serde_json::from_slice(bytes.get(r.1..r.1 + n)?).ok()?;
    r.1 += n;
    let routes = r.u()? as usize;
    let rows = head["routes"].as_array_mut()?;
    if rows.len() != routes {
        return None;
    }
    for row in rows.iter_mut() {
        let n = r.u()? as usize;
        row["points"] = json!(r.list(n, 2)?);
        let m = r.u()? as usize;
        row["at"] = json!(r.list(m, 1)?.into_iter().map(|v| v as u32).collect::<Vec<_>>());
    }
    let tracks = r.u()? as usize;
    let rows = head["tracks"].as_array_mut()?;
    if rows.len() != tracks {
        return None;
    }
    for row in rows.iter_mut() {
        let n = r.u()? as usize;
        let p = r.list(n, 2)?;
        let h = r.u()? as usize;
        if h > 0 {
            row["heights"] = json!(r.list(h - 1, 1)?);
        }
        row["points"] = json!(p);
    }
    (r.1 == bytes.len()).then_some(head)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::World;
    use std::time::Instant;

    const INDO: &[u8] = include_bytes!("../android-lib/src/main/assets/world-native/scenarios/indo.save");
    const JAK: &[u8] = include_bytes!("../android-lib/src/main/assets/world-native/scenarios/jak.save");
    const NYC: &[u8] = include_bytes!("../../T-007-real-nyc.save");

    fn worlds() -> Vec<(&'static str, World)> {
        let mut built = World::workshop();
        built.build_path(&[[0., 0.], [1200., 0.], [2900., 240.]], "Utama", 111600.).unwrap();
        built.build_service([0., 0.], [2500., 900.], "Hudson", 111600.).unwrap();
        vec![
            ("indo", World::open(INDO).unwrap()),
            ("jak", World::open(JAK).unwrap()),
            ("nyc", World::open(NYC).unwrap()),
            ("workshop", built),
            ("empty", World::workshop()),
        ]
    }

    #[test]
    fn edge_values_round_trip() {
        let extremes = vec![0, 1, -1, i32::MAX, i32::MIN, i32::MAX, i32::MIN + 1, 5, -5];
        let parts = Parts {
            head: json!({"routes":[{"id":0}],"tracks":[{"id":1},{"id":2}]}),
            routes: vec![Route { points: extremes.clone(), at: vec![u32::MAX, 0, 7, u32::MAX] }],
            tracks: vec![
                Track { points: extremes.clone(), heights: Some(vec![i32::MIN, 0, i32::MAX]) },
                Track { points: vec![], heights: Some(vec![]) },
            ],
        };
        let bytes = parts.encode();
        assert_eq!(decode(&bytes).unwrap(), parts.into_json());
        assert!(decode(&bytes[..bytes.len() - 1]).is_none());
    }

    /// The binary decodes to exactly the JSON `geometry` sent before this change, kept verbatim in
    /// `legacy_geometry` below; the split JSON entry matches it too.
    #[test]
    fn binary_decodes_to_the_json_geometry() {
        for (name, w) in worlds() {
            let legacy = legacy_geometry(&w);
            let parts = w.geometry_parts();
            let bytes = parts.encode();
            assert_eq!(decode(&bytes).as_ref(), Some(&legacy), "{name}: binary differs from the JSON");
            assert_eq!(w.geometry(), legacy, "{name}: geometry() differs from the JSON");
        }
    }

    /// Before/after on Seluruh Indonesia (`cargo test --release --lib geometry_bin -- --nocapture`).
    #[test]
    fn indonesia_is_compact_and_quick() {
        let w = World::open(INDO).unwrap();
        let geometry = w.geometry();
        assert!(geometry["stations"].as_array().unwrap().len() > 400);
        let runs = 5;
        let t = Instant::now();
        let mut json_len = 0;
        for _ in 0..runs {
            json_len = legacy_geometry(&w).to_string().len();
        }
        let json_time = t.elapsed() / runs;
        let t = Instant::now();
        let mut bin_len = 0;
        for _ in 0..runs {
            bin_len = w.geometry_parts().encode().len();
        }
        let bin_time = t.elapsed() / runs;
        let parts = w.geometry_parts();
        let t = Instant::now();
        let bytes = parts.encode();
        let pack_only = t.elapsed();
        let head = serde_json::to_vec(&parts.head).unwrap().len();
        println!(
            "Seluruh Indonesia geometry: JSON {json_len} B in {json_time:?} (build + stringify); \
             binary {bin_len} B in {bin_time:?} (build + encode; encode alone {pack_only:?}, head JSON {head} B)"
        );
        assert_eq!(bytes.len(), bin_len);
        assert!(bin_len * 3 < json_len, "binary {bin_len} B vs JSON {json_len} B");
    }

    /// Writes `WorldGeometryTest`'s fixture (android-lib/src/test/resources/geometry): a small
    /// scenario's packed geometry and the JSON it stands for (`cargo test --lib write_kotlin_fixture -- --ignored`).
    #[test]
    #[ignore = "regenerates the Kotlin decoder's fixture"]
    fn write_kotlin_fixture() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("android-lib/src/test/resources/geometry");
        std::fs::create_dir_all(&dir).unwrap();
        let mut w = World::open(include_bytes!("../android-lib/src/main/assets/world-native/scenarios/jak_bogor.save")).unwrap();
        // a ramp, so tracks carry heights too
        let a = w.api.from_lonlat(106.80, -6.30);
        let b = w.api.from_lonlat(106.83, -6.30);
        let ends = [0., 0., a[0], a[1], 0., 0., 0., b[0], b[1], 2.];
        assert_eq!(w.api.add_route(&ends, &[], 2, false), 0, "{}", w.api.issue_kinds());
        let json = legacy_geometry(&w);
        assert!(json["tracks"].as_array().unwrap().iter().any(|t| t.get("heights").is_some()));
        std::fs::write(dir.join("jak_bogor.bin"), w.geometry_parts().encode()).unwrap();
        std::fs::write(dir.join("jak_bogor.json"), json.to_string()).unwrap();
    }

    /// `World::geometry` as it was before `geometry_parts` (533e987), the equivalence reference.
    fn legacy_geometry(w: &World) -> Value {
        use crate::{line_bands, line_look, passages, rail_detail, station_map};
        let lines = w.api.lines_info();
        let mut routes = Vec::new();
        for row in lines.chunks_exact(22).filter(|r| r[2] == 1.) {
            let id = row[0] as u32;
            let path = w.api.run_polyline(id, 0, line_bands::ROUTE_STEP_M);
            let points: Vec<i32> = path.iter().map(|v| v.round() as i32).collect();
            let at = line_bands::route_entries(&w.api, id, row[9]);
            routes.push(json!({"id":id,"color":row[1] as u32,"points":points,"name":w.api.line_name(id),"at":if at.len() * 2 == points.len() { at } else { vec![] }}));
        }
        let crossovers = rail_detail::crossovers(&w.api);
        let tracks: Vec<_> = w.api.edges_info().chunks_exact(10)
             .map(|row| {
                let id = row[0] as u32;
                let points: Vec<i32> = w.api.edge_polyline(id, 0.0).into_iter()
                    .map(|coordinate| coordinate.round() as i32).collect();
                let mut t = json!({"id":id, "kind": w.api.edge_kind(id),
                       "level": row[8] as i32, "built":row[4] == 1.0, "topLevel": row[9] as i32, "length":row[5], "speed":row[7], "tracks": row[3] as u8,
                       "crossover": crossovers.contains(&id)});
                if let Some(h) = rail_detail::heights(&w.api, id, row[8] as i32, row[9] as i32, &points) { t["heights"] = json!(h); }
                t["points"] = json!(points);
                t
            }).collect();
        let nodes=w.api.nodes_info();
        let loose_ends:Vec<_>=nodes.chunks_exact(10).filter(|r| r[4]==1.)
            .map(|r| json!([r[1],r[2],w.api.node_kind(r[0] as u32)])).collect();
        let planned_stations:Vec<_> = nodes.chunks_exact(10)
            .filter(|r|r[7] > 0. && r[8] == 0.).map(|r|json!([r[1],r[2],w.api.node_name(r[0] as u32)])).collect();
        let edge_use = station_map::edge_use(&w.api, &lines);
        let mut stops = Vec::new();
        for (packed,row) in nodes.chunks_exact(10).enumerate().filter(|(_,r)| r[7] > 0. && r[8] > 0.) {
            stops.push(json!([
                row[1].round() as i32,
                row[2].round() as i32,
                w.api.node_name(row[0] as u32),
                row[0] as u32,
                station_map::shape(&w.api, row[0] as usize, &edge_use),
                packed,
                w.api.world().net.complex_of(row[0] as u32).into_iter().min().unwrap_or(row[0] as u32)
            ]));
        }
        for id in w.api.bus_lines() {
            let names = w.service_stop_names(id);
            let line_name = w.api.line_name(id);
            for (s, name) in w.api.bus_stops(id).chunks_exact(8).zip(names) {
                if s[5] < 0. {
                    stops.push(json!([s[1].round() as i32, s[2].round() as i32, format!("{name} · {line_name}"), -1]));
                }
            }
        }
        let water: Value = serde_json::from_str(include_str!("../assets/nyc-water.json")).unwrap();
        let b = water["bounds"].as_array().unwrap();
        let sw = w.api.from_lonlat(b[0].as_f64().unwrap(), b[1].as_f64().unwrap());
        let ne = w.api.from_lonlat(b[2].as_f64().unwrap(), b[3].as_f64().unwrap());
        let origin = w.api.frame_origin();
        let home = w.api.from_lonlat(origin[0], origin[1]);
        json!({"opened":w.header["opened"],"viewed":w.header["androidViewed"],"mercatorPerFrame":if w.api.frame_kind() == 2 { 1. } else {1. / origin[1].to_radians().cos().max(0.01)},"cash":w.api.cash(),"requiresStudioClock":w.requires_studio_clock(),"homePoint":home,"waterBox":[sw[0],sw[1],ne[0],ne[1]],"looseEnds":loose_ends,"lastTrackEnd":w.header["androidTrackEnd"],"plannedStations":planned_stations,"routes":routes,"looks":line_look::looks(w),"bands":line_bands::bands(&w.api, &lines).to_json(),"tracks":tracks,"stations":stops,"passages":passages::drawn(&w.api),"clock":w.header["clock"],"city":w.header["city"]})
    }
}
