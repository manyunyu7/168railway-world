// SPDX-License-Identifier: AGPL-3.0-only
//! A copy of the world for an edit, made by cloning it in memory rather than saving it and opening
//! the save again. On Seluruh Indonesia the save and the open (decode, derive every line again)
//! took a second on a desktop, several on a phone, twice per panel edit: once for the worker's copy
//! of the live world (`Engine.forkCopy`, before: `forkSeed` + `forkFinish`) and once more inside
//! the edit (`World::edit_candidate`). A clone copies memory; the water masks and terrain grids are
//! shared, not derived again.
//!
//! A clone keeps the live world's ids. A reopened save closed up the ids of removed lines, stations
//! and track, so an edit after a removal reached another line than the panel named (or none).
use super::*;

impl World {
    /// This world as [`ForkSeed::finish`] makes it from its save, without the save: the interest
    /// to `clock` booked on the copy, the cash, fleet and mode from the header as `World::open`
    /// takes them, no operating costs (the edit may change the network), the trains looked up again.
    pub(crate) fn edit_copy(&self, clock: f64) -> Self {
        let clock = self.native_clock(clock);
        let accounted = self.header["clock"].as_f64().unwrap_or(clock);
        let mut next = self.clone();
        let header = &mut next.header;
        header["clock"] = json!(accounted);
        if let Some(fields) = header.as_object_mut() {
            fields.remove("nativeLastLine");
        }
        // as `World::save` writes them and `World::open` reads them back
        header["fleetFast"] = json!(self.api.fleet_fast());
        header["fleetBus"] = json!(self.api.fleet_bus());
        header["fleetFerry"] = json!(self.api.fleet_ferry());
        header["fleetTram"] = json!(self.api.fleet_tram());
        next.api.set_cash(header["cash"].as_f64().unwrap_or(6000.));
        next.api.set_fleet(header["fleet"].as_u64().unwrap_or(0) as u32);
        next.api.set_unlimited(header["mode"] == "sandbox");
        next.hour = i64::MIN;
        next.trips = vec![];
        next.operating = None;
        next.roads_dir = None;
        finance::tick(&mut next, clock);
        next.operating = None;
        next.header["clock"] = json!(clock);
        next
    }
}

/// A copy of world `handle` for a panel edit, to be edited on any thread and swapped in
/// (`swapWorlds`); 0 if there is no world. Taken on the thread that owns the world (the UI thread):
/// a clone of memory, milliseconds where `forkSeed` + `forkFinish` took seconds.
#[no_mangle]
pub extern "system" fn Java_world_nativegame_Engine_forkCopy(
    mut env: JNIEnv, _: JClass, handle: jlong, clock: jdouble, dir: JString,
) -> jlong {
    let Some(w) = (unsafe { (handle as *const World).as_ref() }) else { return 0 };
    let directory: Option<String> = env.get_string(&dir).ok().map(Into::into);
    let mut next = w.edit_copy(clock);
    next.roads_dir = directory.map(Into::into);
    Box::into_raw(Box::new(next)) as jlong
}

#[cfg(test)]
thread_local! {
    /// Tests: `edit_candidate` saves and opens the world, as before copies were clones.
    pub(crate) static REOPEN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    fn reopening<T>(on: bool, f: impl FnOnce() -> T) -> T {
        REOPEN.with(|r| r.set(on));
        let out = f();
        REOPEN.with(|r| r.set(false));
        out
    }

    /// No removed node, track, line or building: a save numbers the world as it is.
    fn dense(w: &World) -> bool {
        let net = &w.api.world().net;
        (0..net.node_count() as u32).all(|n| net.node_ok(n))
            && (0..net.edge_count() as u32).all(|e| net.edge_ok(e))
            && (0..net.line_count() as u32).all(|l| net.line_ok(l))
            && net.buildings.iter().all(Option::is_some)
    }

    /// The service form as the panel sends it: counts 6 / 3 / 1 for line `id`.
    fn form(w: &World, id: u32, t: f64) -> Value {
        let name = w.inspect_service(id, t).unwrap()["name"].clone();
        json!({"name":name,"mode":"count","peak":6,"day":3,"night":1,"weekend":60,"cars":4,"dwell":30,"turn":120})
    }

    fn two_lines() -> (World, f64) {
        let mut w = World::workshop();
        let t = 111600.;
        w.build_service([0., 0.], [3500., 600.], "Hudson", t).unwrap();
        w.build_service([0., 2000.], [3500., 2600.], "Harlem", t).unwrap();
        (w, t)
    }

    /// A copy by clone is the copy a save and open made: same header, save and map.
    #[test]
    fn a_clone_copy_is_the_reopened_copy() {
        let (w, t) = two_lines();
        assert!(dense(&w));
        for clock in [t, t + 3600.] {
            let old = w.fork_seed(clock).unwrap().finish().unwrap();
            let new = w.edit_copy(clock);
            assert_eq!(old.header, new.header);
            assert_eq!(old.save(clock), new.save(clock));
            assert_eq!(old.geometry(), new.geometry());
            assert!(new.operating.is_none());
        }
    }

    /// Panel edits give the same world whether their copy is a clone or a reopened save.
    #[test]
    fn edits_on_clones_match_edits_on_reopened_copies() {
        let (w, t) = two_lines();
        let edit = |w: &mut World| {
            w.schedule(0, t, &form(w, 0, t)).unwrap();
            w.rename_line(1, "Harlem Baru", t + 60.).unwrap();
            w.schedule(1, t + 90., &form(w, 1, t + 90.)).unwrap();
        };
        let mut a = w.clone();
        edit(&mut a);
        let mut b = w.clone();
        reopening(true, || edit(&mut b));
        assert_eq!(a.save(t + 200.), b.save(t + 200.));
        assert_eq!(a.header, b.header);
        assert_eq!(a.geometry(), b.geometry());
    }

    /// After a line is removed the next edit reaches the line the panel names: the reopened copy
    /// had renumbered it (line 1 became 0, and "line 1" no longer existed).
    #[test]
    fn an_edit_after_a_removal_keeps_the_panels_ids() {
        let (mut w, t) = two_lines();
        w.api.set_now(t);
        assert_eq!(w.api.remove_line(0), 0);
        assert!(!dense(&w));
        assert!(reopening(true, || w.clone().rename_line(1, "Harlem Baru", t)).is_err());
        w.rename_line(1, "Harlem Baru", t).unwrap();
        assert_eq!(w.api.line_name(1), "Harlem Baru");
        let back = World::open(&w.save(t).unwrap()).unwrap();
        assert_eq!(back.api.line_name(0), "Harlem Baru");
    }

    /// cargo test --release --lib edit_cost_on_seluruh_indonesia -- --ignored --nocapture
    #[test]
    #[ignore = "timing on the Seluruh Indonesia scenario (release build)"]
    fn edit_cost_on_seluruh_indonesia() {
        let bytes = include_bytes!("../android-lib/src/main/assets/world-native/scenarios/indo.save");
        let w = World::open(bytes).unwrap();
        let t = w.native_clock(w.header["clock"].as_f64().unwrap());
        let net = &w.api.world().net;
        println!("{} nodes, {} edges, {} lines", net.node_count(), net.edge_count(), net.line_count());
        let at = Instant::now();
        let save = w.save(t).unwrap();
        println!("undo snapshot (save, UI thread): {:.1} ms, {} KB", at.elapsed().as_secs_f64() * 1e3, save.len() / 1024);
        let lines: Vec<u32> = (0..net.line_count() as u32).collect();
        let longest = *lines.iter().max_by_key(|&&l| w.api.line_stops(l).len()).unwrap();
        let shortest = *lines.iter().filter(|&&l| !w.api.is_bus(l)).min_by_key(|&&l| w.api.line_stops(l).len()).unwrap();
        // a panel edit as `NativeWorldActivity.editPanelOff` runs it: copy, edit, map, save
        let panel = |label: &str, reopen: bool, edit: &dyn Fn(&mut World)| {
            reopening(reopen, || {
                let ms = |at: Instant| at.elapsed().as_secs_f64() * 1e3;
                let at = Instant::now();
                let mut copy = if reopen {
                    ForkSeed { save: save.clone(), clock: t, surface: w.api.city_surface() }.finish().unwrap()
                } else {
                    w.edit_copy(t)
                };
                let copied = ms(at);
                edit(&mut copy);
                let edited = ms(at);
                let geometry = copy.geometry().to_string();
                let drawn = ms(at);
                let saved = copy.save(t).unwrap();
                let total = ms(at);
                println!(
                    "{label:<34} {}: copy {copied:6.0} ms, edit {:6.0} ms, map {:4.0} ms, save {:3.0} ms = {total:6.0} ms",
                    if reopen { "before" } else { "after " }, edited - copied, drawn - edited, total - drawn,
                );
                (geometry, saved)
            })
        };
        let edits: [(&str, Box<dyn Fn(&mut World)>); 3] = [
            ("rename the longest line", Box::new(move |c: &mut World| { c.rename_line(longest, "Lintas Uji", t).unwrap(); })),
            ("schedule the shortest rail line", Box::new(move |c: &mut World| { let v = form(c, shortest, t); c.schedule(shortest, t, &v).unwrap(); })),
            ("schedule the longest line", Box::new(move |c: &mut World| { let v = form(c, longest, t); c.schedule(longest, t, &v).unwrap(); })),
        ];
        for (label, edit) in &edits {
            let before = panel(label, true, edit.as_ref());
            let after = panel(label, false, edit.as_ref());
            assert!(before.0 == after.0, "{label}: same map after the edit");
            assert!(before.1 == after.1, "{label}: same save after the edit");
        }
    }
}

#[cfg(test)]
mod settle_threads_tests {
    use super::*;
    use std::time::Instant;
    use trainworld_sim::track::service::set_profile_threads;

    /// The service form as the panel sends it.
    fn form(name: &str, counts: [u32; 3], weekend: u32, cars: u32, dwell: u32, turn: u32) -> Value {
        json!({"name":name,"mode":"count","peak":counts[0],"day":counts[1],"night":counts[2],"weekend":weekend,"cars":cars,"dwell":dwell,"turn":turn})
    }

    /// A schedule edit on `w` with the settle's profiles on `threads` threads; the world after it.
    fn scheduled(w: &World, id: u32, t: f64, f: &Value, threads: usize) -> (World, Result<Value, String>, f64) {
        set_profile_threads(threads);
        let mut w = w.clone();
        let at = Instant::now();
        let r = w.schedule(id, t, f);
        let ms = at.elapsed().as_secs_f64() * 1e3;
        set_profile_threads(0);
        (w, r, ms)
    }

    fn same(a: &(World, Result<Value, String>, f64), b: &(World, Result<Value, String>, f64), t: f64, what: &str) {
        assert_eq!(a.1, b.1, "{what}: answer");
        assert_eq!(a.0.header, b.0.header, "{what}: header");
        assert!(a.0.save(t) == b.0.save(t), "{what}: save");
        assert!(a.0.geometry() == b.0.geometry(), "{what}: map");
    }

    /// On the New York fixture (dozens of lines on shared track: settles with profiles on threads),
    /// schedule edits leave the same world on one thread as on eight.
    #[test]
    fn a_settle_on_threads_is_the_settle_on_one() {
        let w = World::open(include_bytes!("../../T-007-real-nyc.save")).unwrap();
        let t = w.native_clock(w.header["clock"].as_f64().unwrap());
        for id in [0, 5] {
            let v = w.inspect_service(id, t).unwrap();
            let name = v["name"].as_str().unwrap().to_owned();
            for f in [form(&name, [9, 5, 2], 80, 6, 40, 200), form(&name, [2, 1, 1], 100, 0, 30, 120)] {
                let one = scheduled(&w, id, t, &f, 1);
                let many = scheduled(&w, id, t, &f, 8);
                same(&one, &many, t, &format!("line {id}"));
            }
        }
    }

    /// cargo test --release --lib schedule_cost_on_seluruh_indonesia -- --ignored --nocapture
    /// A schedule edit on the shortest and the longest line: the settle on one thread (before) and
    /// on threads (after), the same world either way.
    #[test]
    #[ignore = "timing on the Seluruh Indonesia scenario (release build)"]
    fn schedule_cost_on_seluruh_indonesia() {
        let bytes = include_bytes!("../android-lib/src/main/assets/world-native/scenarios/indo.save");
        let w = World::open(bytes).unwrap();
        let t = w.native_clock(w.header["clock"].as_f64().unwrap());
        let net = &w.api.world().net;
        let lines: Vec<u32> = (0..net.line_count() as u32).filter(|&l| !w.api.is_bus(l)).collect();
        let longest = *lines.iter().max_by_key(|&&l| w.api.line_stops(l).len()).unwrap();
        let shortest = *lines.iter().min_by_key(|&&l| w.api.line_stops(l).len()).unwrap();
        for (label, id) in [("shortest", shortest), ("longest", longest)] {
            let v = w.inspect_service(id, t).unwrap();
            let name = v["name"].as_str().unwrap().to_owned();
            let n = |k: &str| v[k].as_f64().unwrap() as u32;
            let c = |i: usize| v["count"][i].as_f64().unwrap() as u32;
            for (what, f) in [
                ("peak +1", form(&name, [c(0) + 1, c(1), c(2)], n("weekend"), n("cars"), n("dwell"), n("turn"))),
                ("every field", form(&name, [6, 3, 1], 60, 4, 30, 120)),
            ] {
                let one = scheduled(&w, id, t, &f, 1);
                let many = scheduled(&w, id, t, &f, 8);
                println!("{label} line ({} stops), {what}: 1 thread {:6.0} ms, 8 threads {:6.0} ms", w.api.line_stops(id).len(), one.2, many.2);
                same(&one, &many, t, &format!("{label} {what}"));
            }
        }
    }
}

