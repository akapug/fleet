//! Measure the idle-seat wake's headroom read: `Room::load` + `reading::headroom` (the shared read, `seat_headroom` and the API-credit gate) — the exact path
//! `fleetd-front` binds for the wake. One look = one call, so the per-look cost IS this number.
//!
//! FIXTURE, NOT THE LIVE ESTATE: the probe writes its own slots memos in the real shape (`stopguard-slots-<seat>.json`,
//! v1, `at`, `free`, `running`, `seed`, `project`) because a fab node cannot read the hub owner's home directory. The file COUNT
//! and byte size are set to the live estate's measured shape (75 memos, ~4 KB each); the numbers are synthetic, the
//! code path is the product's.
//!
//! Run: cargo run --release -p fleetd-planner --example headroom_cost [seats]
use std::time::Instant;

fn main() {
    let n_seats: usize = fleetd_infra::argv::process_args().get(1).and_then(|a| a.parse().ok()).unwrap_or(75);
    let root = std::env::temp_dir().join(format!("hrcost-{}", std::process::id()));
    let dir = root.join(".state");
    std::fs::create_dir_all(&dir).unwrap();
    let now = fleetd_infra::time::UtcTimestamp::now().map(|t| t.as_unix_f64()).unwrap_or(0.0);
    for i in 0..n_seats {
        let memo = serde_json::json!({
            "v": 1, "at": now, "seat": format!("probe-seat-{i:03}"), "family": "anthropic",
            "project": "fleet", "free": (i % 4) as i64, "running": (i % 3) as i64,
            "effective": 4, "seed": "x".repeat(3000),
        });
        std::fs::write(dir.join(format!("stopguard-slots-probe-seat-{i:03}.json")), memo.to_string()).unwrap();
    }
    let inputs = fleetd_planner::capacity::Inputs::load(&root, now);
    let mut total = 0f64;
    let mut worst = 0f64;
    let n = 20;
    let mut seen = (0usize, 0usize);
    for i in 0..n {
        let t0 = Instant::now();
        let room = fleetd_planner::reading::Room::load(&root, &inputs.settings, now);
        let out = fleetd_planner::reading::headroom(&inputs, &room, &root, now);
        let dt = t0.elapsed().as_secs_f64() * 1000.0;
        if i == 0 {
            match &out {
                Ok(m) => { seen = (m.len(), m.values().filter(|v| v.free_lanes.is_some()).count()); }
                Err(why) => println!("ERR {why}"),
            }
        }
        total += dt;
        worst = worst.max(dt);
    }
    let bytes: u64 = std::fs::read_dir(&dir).unwrap().filter_map(|e| e.ok()).filter_map(|e| e.metadata().ok()).map(|m| m.len()).sum();
    println!("fixture: {n_seats} memos, {bytes} bytes; read {} seats ({} with a room)", seen.0, seen.1);
    println!("look: mean {:.2} ms, worst {:.2} ms over {n} looks", total / n as f64, worst);
    let _ = std::fs::remove_dir_all(&root);
}
