use crate::clock::{Body, Ctx, Mount, Outcome};
use crate::kernel::secs;
use crate::work_passes::{checks::{collect_waits, serve_waits, SeatLaneRows}, flag_str};
use crate::Bones;
use fleetd_infra::{fs::read_no_follow, json::decode};
use serde_json::Value;
use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

const GATE_HOURS: f64 = 24.0;

pub type Lands = Box<dyn Fn(f64) -> Result<Vec<Value>, String> + Send>;
pub type Lanes = Arc<dyn Fn(Option<&str>, f64) -> Result<Vec<SeatLaneRows>, String> + Send + Sync>;
pub type Setting = Box<dyn Fn(&str) -> Value + Send>;

struct View {
    gates: PathBuf,
    live: crate::settings::Live,
    setting: Setting,
    lands: Lands,
    lanes: Lanes,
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
        let floor = (self.setting)("bones.waits.min_s")
            .as_f64()
            .unwrap_or_else(|| fleetd_infra::settings_read::fleet_default_f64("bones.waits.min_s"));
        let max_bytes = self.live.now().ledger_read_max_bytes;
        let mut why = BTreeMap::new();
        let lands = read((self.lands)(now), "land", &mut why);
        let gates = read(gate_rows(&self.gates, max_bytes), "gate", &mut why);
        let lanes = read((self.lanes)(seat, now), "lane", &mut why);
        let rows = collect_waits(now, None, lands.as_deref(), gates.as_deref(), lanes.as_deref(), &why, hours);
        Some(serve_waits(&rows, args, now, floor).0)
    }
}

/// Mount the existing ranker as a projection with no inputs or schedule. Duty 4 supplies its measured checkout's
/// markers and duty 8 its light seat census; the two file sources keep their own global roots.
pub fn mount(bones: &Bones, fab_global: &Path, setting: Setting, lands: Lands, lanes: Lanes) -> Result<(), String> {
    let body = View {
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
}
