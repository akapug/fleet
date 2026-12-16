//! `native-lane-spawn.json`'s publisher (gen3 hotfix fd5eb1d97dca, `fleetd/bones/rulehostpub.py`'s `lane-spawn` over
//! `capacity_note.publish_native_lanes`): every `stack.look_s` the lane-end census's per-seat light rows are folded into
//! [`crate::lane_spawn::spawn_view`] and written to `<global>/.state/native-lane-spawn.json` for the native
//! `lane.spawn_lines` reader (fleetd-hooks `facts/lane_spawn.rs`). Off the call path, as gen3's was; a view that does not
//! read makes the reader skip the lane lines, counted, never a deferral.
//!
//! `lane_ledger.spawn_note` off writes nothing and the file ages out (gen3 `publish_native_lanes`'s own gate); a census
//! that does not read publishes nothing this pass.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use fleetd_bones::clock::{Body, Ctx, Mount, Outcome};
use fleetd_bones::Bones;
use serde_json::{Map, Value};

use super::laneend::LaneRead;
use super::{secs, values_arc};
use crate::lane_spawn::{self, Knobs};

pub const TICK: &str = "timer:kernel:tick:lane-spawn";

/// The file the native reader reads (`<global>/.state/native-lane-spawn.json`, gen3 `NATIVE_LANES_FILE`).
pub const FILE: &str = "native-lane-spawn.json";

/// Every seat's project, read once a pass (one register read, never one per seat pair: neon 197ecc6e P1, O(N^3)). A seat
/// absent from the map has none, and every other seat's lanes then count (gen3 `project_lanes`'s `not own` branch); a
/// register that does not read fails the pass, never reads as "no projects".
pub type SeatProjects = std::collections::BTreeMap<String, String>;
pub type Projects = Arc<dyn Fn() -> Result<SeatProjects, String> + Send + Sync>;

/// Per-seat light lane rows for one pass (`seat -> Ok(rows) | Err(why)`).
pub type SeatRows = std::collections::BTreeMap<String, Result<Vec<Value>, String>>;

/// One pass's per-seat light lane census and per-seat project map, read together from a SINGLE seat-register pass
/// (avoiding reading every `<records>/<seat>.json` twice per tick).
pub type LaneSnapshot = Arc<dyn Fn() -> Result<(SeatRows, SeatProjects), String> + Send + Sync>;

struct Tick {
    snapshot: LaneSnapshot,
    /// The fleet global root: its `settings.json` holds the `lane_ledger.*`/`stack.look_s` knobs and its `.state/` the file.
    global: PathBuf,
}

/// `stack.look_s`'s default, the cadence a look keeps when its knobs do not read.
const DEFAULT_LOOK_S: f64 = 30.0;

/// The tick's own knobs beside the view's: the look cadence (`stack.look_s`, gen3's board look) and the note's switch.
struct Pace {
    look_s: f64,
    spawn_note: bool,
}

impl Pace {
    fn of(v: &Map<String, Value>) -> Result<Pace, String> {
        use crate::settings::{number, switch};
        Ok(Pace {
            look_s: number(v, "stack.look_s", DEFAULT_LOOK_S, 1.0, 3600.0)?.max(5.0),
            spawn_note: switch(v, "lane_ledger.spawn_note", true)?,
        })
    }
}

/// `pk.write_json_if_changed`: encode, and skip the replace when the file already holds these bytes.
fn write_if_changed(path: &Path, bytes: &[u8]) -> Result<(), String> {
    if let Ok(existing) = fleetd_infra::fs::read_regular(path) {
        if existing == bytes {
            return Ok(());
        }
    }
    fleetd_infra::fs::replace_atomic(path, bytes, fleetd_infra::fs::ReplaceOptions { mode: 0o600 })
        .map_err(|e| format!("{}: {e}", path.display()))
}

impl Body for Tick {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        let now = secs(ctx.now);
        let settings = values_arc(&self.global);
        let pace = match Pace::of(&settings) {
            Ok(p) => p,
            Err(why) => {
                // A bad knob fails this look, never the timer: look again at the default cadence (neon 197ecc6e P1).
                ctx.wake_in(Duration::from_secs_f64(DEFAULT_LOOK_S)); // duration-secs-f64-allow: compile-time constant DEFAULT_LOOK_S
                return Outcome::Failed(why);
            }
        };
        ctx.wake_in(fleetd_infra::time::safe_duration_secs(pace.look_s));
        if !pace.spawn_note {
            return Outcome::Unchanged;
        }
        let k = match Knobs::of(&settings) {
            Ok(k) => k,
            Err(why) => return Outcome::Failed(why),
        };
        let (seats, projects) = match (self.snapshot)() {
            Ok(got) => got,
            Err(why) => return Outcome::Failed(why),
        };
        // gen3 `_board_max_age_s`: stale past `at + 4 * stack.look_s`, then the reader skips the lane lines.
        let doc = lane_spawn::document(&seats, &|seat: &str| projects.get(seat).cloned(), &k, now, 4.0 * pace.look_s);
        let bytes = match fleetd_infra::json::encode(&doc) {
            Ok(b) => b,
            Err(e) => return Outcome::Failed(format!("the lane-spawn view did not encode ({e})")),
        };
        let dir = self.global.join(".state");
        if let Err(why) = std::fs::create_dir_all(&dir) {
            return Outcome::Failed(format!("{}: {why}", dir.display()));
        }
        match write_if_changed(&dir.join(FILE), &bytes) {
            Ok(()) => Outcome::Changed,
            Err(why) => Outcome::Failed(why),
        }
    }
}

/// Mount the lane-spawn publisher over a combined single-register-pass reader (`LaneSnapshot`).
pub fn mount_snapshot(bones: &Bones, snapshot: LaneSnapshot, global: &Path) -> Result<(), String> {
    let tick = Tick { snapshot, global: global.to_path_buf() };
    bones.mount(
        TICK,
        Mount {
            inputs: Vec::new(),
            due_in: None,
            at_start: true,
            doc: "each seat's spawn-note view (exception line and live lanes' heads and subjects) as native-lane-spawn.json".into(),
            body: Box::new(tick),
        },
    )
}

/// Mount the lane-spawn publisher: at start and every `stack.look_s`, the lane census's per-seat rows become
/// `native-lane-spawn.json` under `<global>/.state/`.
pub fn mount(bones: &Bones, read: LaneRead, project: Projects, global: &Path) -> Result<(), String> {
    let snapshot: LaneSnapshot = Arc::new(move || {
        let seats = read().map_err(|why| format!("the lane census did not read ({why})"))?;
        let projects = project().map_err(|why| format!("the seat register did not read ({why})"))?;
        Ok((seats, projects))
    });
    mount_snapshot(bones, snapshot, global)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Instant;

    #[test]
    fn mount_snapshot_reads_once_per_tick_and_publishes_native_lane_spawn_json() {
        let dir = std::env::temp_dir().join(format!("gen5-lanespawn-snap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_ref = Arc::clone(&calls);
        let snapshot: LaneSnapshot = Arc::new(move || {
            calls_ref.fetch_add(1, Ordering::SeqCst);
            let mut seats = BTreeMap::new();
            seats.insert(
                "seat-a".into(),
                Ok(vec![json!({
                    "label": "audit lane",
                    "running": true,
                    "state": "working",
                    "worktree": "/srv/repo-wt/alpha",
                    "branch": "lane/alpha",
                    "class": Value::Null,
                    "age_min": 5.0,
                    "commits": 1,
                    "ended_at": Value::Null,
                    "ahead": 0,
                    "dirty": 0,
                    "git_unknown": false,
                })]),
            );
            let mut projects = BTreeMap::new();
            projects.insert("seat-a".into(), "proj-a".into());
            Ok((seats, projects))
        });
        let bones = Bones::start(&dir).unwrap();
        mount_snapshot(&bones, snapshot, &dir).unwrap();
        let out_path = dir.join(".state").join(FILE);
        let began = Instant::now();
        while !out_path.is_file() {
            assert!(began.elapsed() < Duration::from_secs(10), "native-lane-spawn.json was not written");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1, "snapshot must be called once per tick");
        let published: Value = serde_json::from_slice(&std::fs::read(&out_path).unwrap()).unwrap();
        assert_eq!(published["v"], json!(1));
        let lanes = published["seats"]["seat-a"]["lanes"].as_array().unwrap();
        assert_eq!(lanes.len(), 1, "{published}");
        drop(bones);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
