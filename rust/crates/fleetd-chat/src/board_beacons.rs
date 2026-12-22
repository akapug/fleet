
use crate::beacons::{self, Reading, Readings};
use crate::beaconcensus::SeatsReads;
use crate::beaconcensus::SeatSide;
use crate::settings::Settings;
use crate::store::ChatStore;
use crate::wait::WakePlane;
use std::collections::BTreeMap;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

/// Each seat's beacon verdict and why (`None` when its beacon did not read), over `wake_path`.
pub type BeaconReader = Arc<dyn Fn(&[String], f64) -> BTreeMap<String, Option<(String, String)>> + Send + Sync>;

/// The board's beacon reader: each seat's wake-path verdict and why, or `None` when its beacon did not read.
pub fn reader(wake: Arc<WakePlane>, reads: Arc<SeatsReads>, store: ChatStore, global_dir: PathBuf, settings: Settings) -> BeaconReader {
    Arc::new(move |names: &[String], now: f64| {
        let mut out: BTreeMap<String, Option<(String, String)>> = BTreeMap::new();
        if names.is_empty() {
            return out;
        }
        let proc = Path::new("/proc");
        let mut pane_seats: Vec<String> = Vec::new();
        let mut registry_seats: Vec<String> = Vec::new();

        // Pass 1: partition pane-wakes seats, resolve resting/down and live-waiter seats immediately (without
        // down_verdict, busy_hook, or registry dir scan), and collect remaining seats for one shared registry scan.
        for seat in names {
            let record = reads.seat_record(seat);
            let (rest_word, rest_why) = reads.rest(seat, now);
            if rest_word == "RESTING" {
                out.insert(seat.clone(), Some((rest_word.to_owned(), rest_why)));
                continue;
            }
            if !rest_word.is_empty() {
                // Unreadable rest record (UNPROVEN): do not guess COVERED or DEAF.
                out.insert(seat.clone(), None);
                continue;
            }
            if let Some(down) = fleetd_seats::wake::rest::down_of(&record) {
                out.insert(
                    seat.clone(),
                    Some(("RESTING".to_owned(), fleetd_seats::wake::rest::describe_down(&down))),
                );
                continue;
            }
            let pane_wakes = !record.is_empty()
                && fleetd_seats::recipe::hookless(
                    record.get("harness").and_then(|h| h.as_str()).unwrap_or_default(),
                    Some(&record),
                );
            if pane_wakes {
                pane_seats.push(seat.clone());
                continue;
            }
            if let Some(pid) = wake.live_waiter(seat) {
                out.insert(
                    seat.clone(),
                    Some((beacons::COVERED.to_string(), format!("a wait is parked on this fleetd (pid {pid})"))),
                );
                continue;
            }
            registry_seats.push(seat.clone());
        }

        // Pass 2: list `.state/beacons` ONCE for all remaining non-pane seats and resolve COVERED/WAKING
        // seats before touching `down_verdicts` or `busy_hook`.
        let where_ = beacons::registry_dir(&global_dir);
        let (rows_by_key, blind) = if registry_seats.is_empty() {
            (BTreeMap::new(), false)
        } else {
            match beacons::select(&where_, None, now, proc, &settings) {
                Ok((kept, _dropped)) => {
                    let mut grouped: BTreeMap<String, Vec<beacons::RegistryRow>> = BTreeMap::new();
                    for row in kept {
                        grouped.entry(row.stem.to_lowercase()).or_default().push(row);
                    }
                    (grouped, false)
                }
                Err(_) => (BTreeMap::new(), true),
            }
        };
        let empty_rows: Vec<beacons::RegistryRow> = Vec::new();
        let mut uncovered_registry: Vec<String> = Vec::new();
        if blind {
            for seat in registry_seats {
                out.insert(seat, None);
            }
        } else {
            for seat in registry_seats {
                let key = beacons::registry_key(&seat);
                let rows = rows_by_key.get(&key).map(Vec::as_slice).unwrap_or(&empty_rows);
                if let Some(verdict) = beacons::registry_fast_verdict(&where_, rows, now, proc, &settings) {
                    out.insert(seat, Some(verdict));
                } else {
                    uncovered_registry.push(seat);
                }
            }
        }

        // Pass 3: evaluate `down_verdicts` ONCE across all seats that actually need a down check
        // (pane-wakes seats + uncovered non-pane seats), sharing at most one confirming `/proc` walk.
        let mut need_down: Vec<String> = Vec::with_capacity(pane_seats.len() + uncovered_registry.len());
        need_down.extend(pane_seats.iter().cloned());
        need_down.extend(uncovered_registry.iter().cloned());
        let downs = reads.down_verdicts(&need_down);

        for seat in pane_seats {
            let down = match downs.get(&seat).and_then(|d| d.as_ref()) {
                Some(state) => Reading::known(Some(state.clone())),
                None => Reading::Unknown,
            };
            let readings = Readings {
                pane_wakes: Reading::known(true),
                down,
                ..Readings::default()
            };
            let observed = beacons::observed_wake_path(&seat, &readings, now, proc, &settings, &global_dir);
            out.insert(seat, observed);
        }

        for seat in uncovered_registry {
            let down_opt = downs.get(&seat).and_then(|d| d.as_ref()).cloned();
            let busy = if down_opt.is_some() {
                Reading::known(false)
            } else {
                Reading::known(beacons::busy_hook(&store, &seat, now))
            };
            let down = match down_opt {
                Some(state) => Reading::known(Some(state)),
                None => Reading::Unknown,
            };
            let readings = Readings {
                pane_wakes: Reading::known(false),
                live_waiter: Reading::Unknown,
                busy,
                down,
                ..Readings::default()
            };
            let key = beacons::registry_key(&seat);
            let rows = rows_by_key.get(&key).map(Vec::as_slice).unwrap_or(&empty_rows);
            let observed = beacons::wake_path_from_rows(&where_, rows, false, &readings, now, proc, &settings);
            out.insert(seat, observed);
        }

        out
    })
}

#[cfg(test)]
mod rchar_tests {
    use super::*;
    use serde_json::json;
    use std::fs;
    use std::os::unix::fs::symlink;

    fn proc_stat_line(pid: i32, comm: &str, ppid: i32, sid: i32, starttime: u64) -> String {
        let mut fields = vec!["S".to_owned(), ppid.to_string(), pid.to_string(), sid.to_string()];
        fields.resize(19, "0".to_owned());
        fields.push(starttime.to_string());
        format!("{pid} ({comm}) {}\n", fields.join(" "))
    }

    #[test]
    fn board_beacons_skips_covered_and_batches_down_census_walks() {
        let root = std::env::temp_dir().join(format!("t14093-board-beacons-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let global = root.join("global");
        let chat = root.join("chat");
        let proc_dir = root.join("proc");
        fs::create_dir_all(global.join("seats")).unwrap();
        fs::create_dir_all(&chat).unwrap();
        fs::create_dir_all(&proc_dir).unwrap();

        // Populate fake /proc with 400 processes (~1.5 MiB total stat/cmdline/environ) so each full walk_now() is unmistakable.
        let pad = "P".repeat(2500);
        for pid in 10_000..10_400 {
            let pdir = proc_dir.join(pid.to_string());
            fs::create_dir_all(pdir.join("fd")).unwrap();
            fs::write(pdir.join("stat"), proc_stat_line(pid, "claude", 1, pid, 1000 + pid as u64)).unwrap();
            fs::write(pdir.join("cmdline"), format!("/opt/claude/bin/claude\0--pad={pad}\0")).unwrap();
            fs::write(pdir.join("environ"), format!("HOME={}\0PAD={pad}\0", root.display())).unwrap();
            symlink("/opt/claude/bin/claude", pdir.join("exe")).unwrap();
            symlink(&root, pdir.join("cwd")).unwrap();
        }

        let reg = fleetd_seats::record::Register::new(global.join("seats"), global.join("seats"))
            .with_global_dir(global.clone());
        let mut names = Vec::new();
        for idx in 0..8 {
            let seat = format!("gone-{idx}");
            let serde_json::Value::Object(mut rec) = json!({
                "seat": seat,
                "harness": "claude",
                "session": format!("11111111-1111-1111-1111-11111111111{idx}"),
                "ts": "2023-11-14T22:13:20Z",
            }) else { unreachable!() };
            fleetd_seats::record::put_map(&reg, &seat, &mut rec).unwrap();
            names.push(seat);
        }

        let seats_duty = Arc::new(fleetd_seats::SeatsDuty::new(&global, &global, Some(chat.clone())));
        let reads = Arc::new(SeatsReads::new(seats_duty, &global, &global, &proc_dir));
        let wake = Arc::new(WakePlane::new());
        let store = ChatStore::new(&chat, &global);
        let settings = Settings::new(&global);
        let rdr = reader(wake, reads, store, global.clone(), settings);

        // One board call over 8 down seats should do AT MOST 1-2 census walks (cached + 1 batch confirm), NOT 8+ separate walks!
        let mark = fleetd_infra::proc::thread_read_mark();
        let ans = rdr(&names, 1_796_504_400.0);
        let delta = fleetd_infra::proc::thread_read_delta(mark);
        let _ = fs::remove_dir_all(&root);

        assert_eq!(ans.len(), 8);
        for seat in &names {
            let (verdict, why) = ans.get(seat).and_then(|v| v.as_ref()).expect("verdict");
            assert_eq!(verdict, beacons::DEAF, "{seat}: {why}");
            assert!(why.contains("program down"), "{seat}: {why}");
        }
        if let Some(rchar) = delta {
            // Each full walk of 400 fake procs reads ~2.2 MiB. 1-2 walks <= 5 MiB; 8+ walks reads > 16 MiB!
            assert!(
                rchar < 6 * 1024 * 1024,
                "board_beacons over 8 down seats must batch census walks (< 6 MiB), read {rchar} B"
            );
        }
    }

    #[test]
    fn board_beacons_blind_registry_returns_none_for_registry_seats_only() {
        let root = std::env::temp_dir().join(format!("t14188-board-beacons-blind-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let global = root.join("global");
        let chat = root.join("chat");
        let proc_dir = root.join("proc");
        fs::create_dir_all(global.join("seats")).unwrap();
        fs::create_dir_all(global.join(".state")).unwrap();
        fs::create_dir_all(&chat).unwrap();
        fs::create_dir_all(&proc_dir).unwrap();
        // Make `.state/beacons` a regular file so `beacons::select` fails and sets `blind == true`.
        fs::write(global.join(".state").join("beacons"), b"not a dir").unwrap();

        let reg = fleetd_seats::record::Register::new(global.join("seats"), global.join("seats"))
            .with_global_dir(global.clone());
        for (seat, harness) in [
            ("blind-seat", "claude"),
            ("waiter-seat", "claude"),
            ("pane-seat", "vendor-cli"),
        ] {
            let serde_json::Value::Object(mut rec) = json!({
                "seat": seat,
                "harness": harness,
                "ts": "2023-11-14T22:13:20Z",
            }) else { unreachable!() };
            fleetd_seats::record::put_map(&reg, seat, &mut rec).unwrap();
        }

        let seats_duty = Arc::new(fleetd_seats::SeatsDuty::new(&global, &global, Some(chat.clone())));
        let reads = Arc::new(SeatsReads::new(seats_duty, &global, &global, &proc_dir));
        let wake = Arc::new(WakePlane::new());
        let store = ChatStore::new(&chat, &global);
        store.ensure_dirs().unwrap();
        crate::roster::join(&store, "waiter-seat", "main").unwrap();
        let settings = Settings::new(&global);

        // Park one live one-shot waiter on `WakePlane` for `waiter-seat`.
        let (armed_tx, armed_rx) = std::sync::mpsc::channel();
        wake.on_wait(Arc::new(move |seat, pid, _| {
            if seat.eq_ignore_ascii_case("waiter-seat") {
                let _ = armed_tx.send(pid);
            }
        }));
        let wake_bg = Arc::clone(&wake);
        let store_bg = store.clone();
        let handle = std::thread::spawn(move || {
            let req = crate::wait::WaitRequest {
                seat: "waiter-seat".into(),
                session: None,
                primary: "main".into(),
                ambient: false,
                follow: false,
                kind: None,
                token: None,
                release: None,
                hold_ms: 5_000,
                pid: Some(4242),
                start: Some(99),
                rings_max: 64,
            };
            let _ = wake_bg.wait(&store_bg, &req, std::time::Instant::now() + std::time::Duration::from_secs(5), None);
        });
        assert_eq!(armed_rx.recv_timeout(std::time::Duration::from_secs(2)).unwrap(), 4242);

        let rdr = reader(Arc::clone(&wake), reads, store, global.clone(), settings);
        let names = vec!["blind-seat".to_string(), "waiter-seat".to_string(), "pane-seat".to_string()];
        let ans = rdr(&names, 1_796_504_400.0);

        wake.wait_down("waiter-seat", None);
        let _ = handle.join();
        let _ = fs::remove_dir_all(&root);

        assert_eq!(
            ans.get("blind-seat"),
            Some(&None),
            "blind registry must yield None (never COVERED) for non-pane non-live-waiter seats: {ans:?}"
        );
        let (waiter_verdict, waiter_why) = ans.get("waiter-seat").and_then(|v| v.as_ref()).expect("live waiter resolved");
        assert_eq!(waiter_verdict, beacons::COVERED, "{waiter_why}");
        assert!(waiter_why.contains("4242"), "{waiter_why}");
        let (pane_verdict, pane_why) = ans.get("pane-seat").and_then(|v| v.as_ref()).expect("pane seat resolved");
        assert_eq!(pane_verdict, beacons::PANE, "{pane_why}");
    }

    #[test]
    fn board_beacons_reports_resting_for_rested_and_desired_down_seats() {
        let root = std::env::temp_dir().join(format!(
            "t14188-board-beacons-resting-{}-{}",
            std::process::id(),
            crate::cursor::now_ns()
        ));
        let _ = fs::remove_dir_all(&root);
        let global = root.join("global");
        let chat = root.join("chat");
        let proc_dir = root.join("proc");
        fs::create_dir_all(global.join("seats")).unwrap();
        fs::create_dir_all(&chat).unwrap();
        fs::create_dir_all(&proc_dir).unwrap();

        let now = 1_796_504_400.0;
        let reg = fleetd_seats::record::Register::new(global.join("seats"), global.join("seats"))
            .with_global_dir(global.clone());
        for (seat, desired_down) in [
            ("rested-seat", None),
            ("down-seat", Some(json!({"by": "owner", "at": "2026-12-20T00:00:00Z", "reason": "paused"}))),
            ("deaf-seat", None),
        ] {
            let mut rec = json!({
                "seat": seat,
                "harness": "claude",
                "ts": "2023-11-14T22:13:20Z",
            });
            if let Some(dd) = desired_down {
                rec["desired_down"] = dd;
            }
            let serde_json::Value::Object(mut map) = rec else { unreachable!() };
            fleetd_seats::record::put_map(&reg, seat, &mut map).unwrap();
        }
        fleetd_seats::wake::rest::mark(
            &global,
            "rested-seat",
            "owner paused",
            "owner",
            "owner",
            Some(now + 3600.0),
            now,
        )
        .unwrap();

        let seats_duty = Arc::new(fleetd_seats::SeatsDuty::new(&global, &global, Some(chat.clone())));
        let reads = Arc::new(SeatsReads::new(seats_duty, &global, &global, &proc_dir));
        let wake = Arc::new(WakePlane::new());
        let store = ChatStore::new(&chat, &global);
        let settings = Settings::new(&global);
        let rdr = reader(wake, reads, store, global.clone(), settings);

        let names = vec!["rested-seat".to_string(), "down-seat".to_string(), "deaf-seat".to_string()];
        let ans = rdr(&names, now);
        let _ = fs::remove_dir_all(&root);

        let (rested_v, rested_w) = ans.get("rested-seat").and_then(|v| v.as_ref()).expect("rested verdict");
        assert_eq!(rested_v, "RESTING", "rested seat must read RESTING, not DEAF: {rested_w}");
        let (down_v, down_w) = ans.get("down-seat").and_then(|v| v.as_ref()).expect("desired_down verdict");
        assert_eq!(down_v, "RESTING", "desired_down seat must read RESTING, not DEAF: {down_w}");
        let (deaf_v, deaf_w) = ans.get("deaf-seat").and_then(|v| v.as_ref()).expect("deaf verdict");
        assert_eq!(deaf_v, beacons::DEAF, "non-resting down seat must stay DEAF: {deaf_w}");
    }
}