use crate::clock::{Body, Ctx, Mount, Outcome};
use crate::kernel::secs;
use crate::work_passes::{checks::{collect_waits, serve_waits, SeatLaneRows}, flag_str};
use crate::Bones;
use fleetd_infra::{fs::{read_no_follow, read_no_follow_meta}, json::decode};
use serde_json::Value;
use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

const MIN_S: f64 = 600.0;
const GATE_HOURS: f64 = 24.0;

pub type Lands = Box<dyn Fn(f64) -> Result<Vec<Value>, String> + Send>;
pub type Lanes = Arc<dyn Fn(Option<&str>, f64) -> Result<Vec<SeatLaneRows>, String> + Send + Sync>;
pub type Setting = Box<dyn Fn(&str) -> Value + Send>;

struct View {
    meter: PathBuf,
    gates: PathBuf,
    live: crate::settings::Live,
    setting: Setting,
    lands: Lands,
    lanes: Lanes,
}

fn meter_jobs(path: &Path, max_bytes: u64, stale_after_s: u64) -> Result<BTreeMap<String, Value>, String> {
    // Reject stale regular checkpoints via symlink_metadata before reading a multi-MiB snapshot from disk.
    let pre = std::fs::symlink_metadata(path)
        .map_err(|e| format!("the land meter's kept job record did not read ({e})"))?;
    if pre.file_type().is_file() {
        let saved = pre.modified().map_err(|e| format!("the land meter's checkpoint time did not read ({e})"))?;
        let age = saved.elapsed().map_err(|_| "the land meter's checkpoint time is in the future")?;
        if age > std::time::Duration::from_secs(stale_after_s) {
            return Err(format!("the land meter's checkpoint is stale ({}s old, bound {stale_after_s}s)", age.as_secs()));
        }
    }
    let (bytes, _, meta) = read_no_follow_meta(path, max_bytes, false)
        .map_err(|e| format!("the land meter's kept job record did not read ({e})"))?;
    // A recent checkpoint is not a live Fab read. An old checkpoint cannot prove a wait is still active.
    let saved = meta.modified().map_err(|e| format!("the land meter's checkpoint time did not read ({e})"))?;
    let age = saved.elapsed().map_err(|_| "the land meter's checkpoint time is in the future")?;
    if age > std::time::Duration::from_secs(stale_after_s) {
        return Err(format!("the land meter's checkpoint is stale ({}s old, bound {stale_after_s}s)", age.as_secs()));
    }
    let mut doc: Value = decode(&bytes).map_err(|e| format!("the land meter's kept job record did not parse ({e})"))?;
    if !fleetd_infra::json::py_eq_int(doc.get("v"), 1) {
        return Err("the land meter's kept record is not version 1".into());
    }
    if doc.get("errors").and_then(|v| v.get("jobs")).is_some_and(|v| !v.is_null()) {
        return Err("the land meter recorded a failed job read".into());
    }
    let Some(Value::Object(jobs)) = doc.as_object_mut().and_then(|obj| obj.remove("jobs")) else {
        return Err("the land meter's kept record has no jobs map".into());
    };
    Ok(jobs.into_iter().collect())
}

fn gate_rows(path: &Path, max_bytes: u64) -> Result<Vec<Value>, String> {
    let (bytes, _) = match read_no_follow(path, max_bytes, false) {
        Ok(read) => read,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("UNKNOWN: {} did not read ({e})", path.display())),
    };
    let text = std::str::from_utf8(&bytes).map_err(|e| format!("the gate record is not UTF-8 ({e})"))?;
    text.lines().filter(|line| !line.trim().is_empty())
        .map(|line| decode(line.as_bytes()).map_err(|e| format!("the gate record did not parse ({e})")))
        .collect()
}

fn read<T>(result: Result<T, String>, class: &str, why: &mut BTreeMap<String, String>) -> Option<T> {
    result.map_err(|err| why.insert(class.to_owned(), err)).ok()
}

impl Body for View {
    fn run(&mut self, _: &mut Ctx) -> Outcome {
        Outcome::Unchanged
    }

    fn query(&self, args: &[String]) -> Option<Vec<String>> {
        let now = secs(SystemTime::now());
        let hours = flag_str(args, "--hours").and_then(|s| s.parse().ok()).unwrap_or(GATE_HOURS);
        let seat = flag_str(args, "--seat").filter(|s| !s.is_empty());
        let floor = (self.setting)("bones.waits.min_s").as_f64().unwrap_or(MIN_S);
        let max_bytes = self.live.now().ledger_read_max_bytes;
        let mut why = BTreeMap::new();
        let jobs = if (self.setting)("land.meter.enabled") == Value::Bool(false) {
            None
        } else {
            let stale_after_s = (self.setting)("landproj.stale_after_s").as_u64().unwrap_or(600);
            read(meter_jobs(&self.meter, max_bytes, stale_after_s), "fab-job", &mut why)
        };
        let lands = read((self.lands)(now), "land", &mut why);
        let gates = read(gate_rows(&self.gates, max_bytes), "gate", &mut why);
        let lanes = read((self.lanes)(seat, now), "lane", &mut why);
        let rows = collect_waits(now, jobs.as_ref(), lands.as_deref(), gates.as_deref(), lanes.as_deref(), &why, hours);
        Some(serve_waits(&rows, args, now, floor).0)
    }
}

/// Mount the existing ranker as a projection with no inputs or schedule. Duty 4 supplies its measured checkout's
/// markers and duty 8 its light seat census; the two file sources keep their own global roots.
pub fn mount(bones: &Bones, global: &Path, fab_global: &Path, setting: Setting, lands: Lands, lanes: Lanes) -> Result<(), String> {
    let body = View {
        meter: global.join(".state/land-meter.json"),
        gates: fab_global.join("gate-jobs.jsonl"),
        live: bones.live(),
        setting, lands, lanes,
    };
    bones.project("waits", 5, Mount {
        inputs: Vec::new(), due_in: None, at_start: false,
        doc: "blocking waits, longest first [--min SECONDS] [--hours H] [--seat S] [--json]".into(),
        body: Box::new(body),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gate_rows_over_cap_answers_unknown_naming_file_and_size() {
        let dir = std::env::temp_dir().join(format!("g5-waits-overcap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("gate-jobs.jsonl");
        std::fs::write(&path, vec![b'x'; 2048]).unwrap();
        let err = gate_rows(&path, 1024).unwrap_err();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(err.contains("UNKNOWN"), "error must say UNKNOWN: {err}");
        assert!(
            err.contains(&path.display().to_string()),
            "error must name file path {}: {err}",
            path.display()
        );
        assert!(err.contains("2048"), "error must name actual byte size: {err}");
    }

    #[test]
    fn meter_jobs_rejects_stale_snapshot_before_reading_file_bytes() {
        /// Upper bound on thread read bytes when rejecting a stale checkpoint via metadata alone.
        const STALE_META_READ_BOUND_BYTES: u64 = 16 * 1024;
        /// Snapshot payload size large enough that reading the file clearly exceeds `STALE_META_READ_BOUND_BYTES`.
        const SNAPSHOT_PAD_BYTES: usize = 256 * 1024;
        /// Checkpoint staleness age in seconds used to force rejection.
        const STALE_AGE_SECS: u64 = 3600;
        /// Staleness bound in seconds passed to `meter_jobs`.
        const STALE_BOUND_SECS: u64 = 600;
        /// Read cap in bytes passed to `meter_jobs`.
        const SNAPSHOT_MAX_BYTES: u64 = 2 * 1024 * 1024;

        let dir = std::env::temp_dir().join(format!("waits-stale-meter-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("land-meter.json");
        let pad = "x".repeat(SNAPSHOT_PAD_BYTES);
        std::fs::write(&path, serde_json::json!({"v": 1, "jobs": {}, "pad": pad}).to_string()).unwrap();
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_times(
                std::fs::FileTimes::new()
                    .set_modified(SystemTime::now() - std::time::Duration::from_secs(STALE_AGE_SECS)),
            )
            .unwrap();

        let b0 = fleetd_infra::proc::thread_read_bytes().unwrap_or(0);
        let err = meter_jobs(&path, SNAPSHOT_MAX_BYTES, STALE_BOUND_SECS).unwrap_err();
        let b1 = fleetd_infra::proc::thread_read_bytes().unwrap_or(0);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(err.contains("stale"), "expected stale rejection: {err}");
        assert!(
            b1.saturating_sub(b0) < STALE_META_READ_BOUND_BYTES,
            "stale snapshot must be rejected without reading its body: delta={}",
            b1.saturating_sub(b0)
        );
    }
}
