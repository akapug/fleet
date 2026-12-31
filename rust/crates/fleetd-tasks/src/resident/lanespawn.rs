//! `bones.snapshot_publish.enabled` off writes nothing and the file ages out; a census
//! that does not read publishes nothing this pass.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use fleetd_bones::clock::{Body, Ctx, Mount, Outcome};
use fleetd_bones::Bones;
use serde_json::{Map, Value};

use super::{secs, values_arc};
use crate::lane_spawn::{self, Knobs};

pub const TICK: &str = "timer:kernel:tick:lane-spawn";

pub const FILE: &str = "native-lane-spawn.json";

pub type SeatProjects = std::collections::BTreeMap<String, String>;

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

struct Pace {
    look_s: f64,
    publish_enabled: bool,
}

impl Pace {
    fn of(v: &Map<String, Value>) -> Result<Pace, String> {
        use crate::settings::{number, switch};
        Ok(Pace {
            look_s: number(v, "stack.look_s", DEFAULT_LOOK_S, 1.0, 3600.0)?.max(5.0),
            publish_enabled: switch(v, "bones.snapshot_publish.enabled", true)?,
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
    fleetd_infra::fs::replace_unsynced(path, bytes, fleetd_infra::fs::ReplaceOptions { mode: 0o600 })
        .map_err(|e| format!("{}: {e}", path.display()))
}

impl Body for Tick {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        let now = secs(ctx.now);
        let settings = values_arc(&self.global);
        let pace = match Pace::of(&settings) {
            Ok(p) => p,
            Err(why) => {
                ctx.wake_in(Duration::from_secs_f64(DEFAULT_LOOK_S)); // duration-secs-f64-allow: compile-time constant DEFAULT_LOOK_S
                return Outcome::Failed(why);
            }
        };
        ctx.wake_in(fleetd_infra::time::safe_duration_secs(pace.look_s));
        if !pace.publish_enabled {
            return Outcome::Unchanged;
        }
        let k = match Knobs::of(&settings) {
            Ok(k) => k,
            Err(why) => return Outcome::Failed(why),
        };
        let (seats, projects) = match fleetd_bones::clock::note_spent("lane_snapshot", || (self.snapshot)()) {
            Ok(got) => got,
            Err(why) => return Outcome::Failed(why),
        };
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
