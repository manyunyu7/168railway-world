//! The Android open of a big world, timed and checked on Seluruh Indonesia (`indo` scenario):
//! the editor's open (`Engine.open`, geometry, city surfaces), batched street speeds and what the
//! surfaces change. WORLD_CITY_DATA: the city packs as `open_bench` reads them, plus
//! `<id>.terrain` (the catalog's `terrain/<id>.terrain`).
//!
//! `cargo test --release --lib load_bench -- --ignored --nocapture`
use crate::World;
use std::time::Instant;

fn scenario(name: &str) -> Vec<u8> {
    std::fs::read(format!("{}/android-lib/src/main/assets/world-native/scenarios/{name}.save", env!("CARGO_MANIFEST_DIR"))).unwrap()
}

#[test]
#[ignore = "requires the city packs (WORLD_CITY_DATA)"]
fn editor_open_path() {
    let dir = std::env::var("WORLD_CITY_DATA").unwrap();
    let save = { let mut w = World::open(&scenario("indo")).unwrap(); for k in ["home","start"] { w.header[k] = serde_json::json!("jak"); } w.header["opened"] = serde_json::json!(["jak"]); w.save(111600.).unwrap() };
    let t = Instant::now();
    let mut world = World::open(&save).unwrap();
    eprintln!("World::open {:?}", t.elapsed());
    let t = Instant::now();
    let g = world.geometry();
    let gs = g.to_string();
    eprintln!("geometry + to_string {:?} ({} bytes)", t.elapsed(), gs.len());
    let rd = |f: String| std::fs::read(format!("{dir}/{f}")).unwrap();
    let t = Instant::now();
    let px = crate::city_surface::attach(&mut world, &String::from_utf8(rd("jak.json".into())).unwrap(), &rd("jak.bin".into()), &rd("jak.terrain".into())).unwrap();
    eprintln!("attach jak {:?} ({} px)", t.elapsed(), px.len());
    let zones = crate::demand_zones::plan(&save, std::path::Path::new(&dir)).unwrap();
    let ids: Vec<String> = zones["markets"].as_array().unwrap().iter().map(|v| v.as_str().unwrap().to_owned()).collect();
    let t = Instant::now();
    let mut n = 0;
    for id in &ids {
        if id == "jak" { continue; }
        let Ok(h) = std::fs::read_to_string(format!("{dir}/{id}.json")) else { continue };
        if crate::city_surface::attach(&mut world, &h, &rd(format!("{id}.bin")), &rd(format!("{id}.terrain"))).is_some() { n += 1; }
    }
    eprintln!("attach {n} more surfaces {:?}", t.elapsed());
    let t = Instant::now();
    let s2 = world.save(world.header["clock"].as_f64().unwrap()).unwrap();
    eprintln!("save {:?}", t.elapsed());
    let t = Instant::now();
    let mut api = trainworld_sim::track::wasm::TrackApi::new(-74., 40.7, true);
    api.copy_city_surface_from(&world.api);
    let _w2 = World::open_with(&s2, api).unwrap();
    eprintln!("CitySurface.open (checkpoint) with {} surfaces {:?}", n + 1, t.elapsed());
}

#[test]
#[ignore = "requires the city packs (WORLD_CITY_DATA)"]
fn streets_batched_equal() {
    let dir = std::env::var("WORLD_CITY_DATA").unwrap();
    let save = scenario("indo");
    let zones = crate::demand_zones::plan(&save, std::path::Path::new(&dir)).unwrap();
    let mut packs = vec![];
    for id in std::iter::once("jak").chain(zones["local"].as_array().unwrap().iter().map(|v| v.as_str().unwrap())) {
        let h: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(format!("{dir}/{id}.json")).unwrap()).unwrap();
        packs.push((h, std::fs::read(format!("{dir}/{id}.bin")).unwrap()));
    }
    let mut a = World::open(&save).unwrap();
    let t = Instant::now();
    for (h, c) in &packs { crate::city_surface::install_streets(&mut a.api, h, c); }
    eprintln!("{} packs one by one {:?}", packs.len(), t.elapsed());
    let mut b = World::open(&save).unwrap();
    let t = Instant::now();
    crate::city_surface::install_all_streets(&mut b.api, packs.iter().map(|(h, c)| (h, &c[..])));
    eprintln!("batched {:?}", t.elapsed());
    assert_eq!(a.api.lines_info(), b.api.lines_info());
    assert_eq!(a.api.save(), b.api.save());
    for l in a.api.bus_lines() { for run in 0..2 { for lv in 0..3 { assert_eq!(a.api.stop_times(l, run, lv), b.api.stop_times(l, run, lv)); } } }
    eprintln!("equal");
}

#[test]
#[ignore = "requires the city packs (WORLD_CITY_DATA)"]
fn surfaces_change_nothing_saved() {
    let dir = std::env::var("WORLD_CITY_DATA").unwrap();
    let save = scenario("indo");
    let plain = World::open(&save).unwrap();
    let mut full = World::open(&save).unwrap();
    let zones = crate::demand_zones::plan(&save, std::path::Path::new(&dir)).unwrap();
    for id in zones["markets"].as_array().unwrap().iter().map(|v| v.as_str().unwrap()) {
        let rd = |f: String| std::fs::read(format!("{dir}/{f}")).unwrap();
        crate::city_surface::attach(&mut full, &std::fs::read_to_string(format!("{dir}/{id}.json")).unwrap(), &rd(format!("{id}.bin")), &rd(format!("{id}.terrain"))).unwrap();
    }
    let up = |w: &World| w.api.infrastructure_upkeep().iter().map(|r| r.2).sum::<f64>();
    eprintln!("save equal {} edges equal {} lines equal {} upkeep {} vs {}", plain.api.save() == full.api.save(), plain.api.edges_info() == full.api.edges_info(), plain.api.lines_info() == full.api.lines_info(), up(&plain), up(&full));
}
