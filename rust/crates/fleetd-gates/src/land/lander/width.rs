//! Duty 4's budget-halving width, made DURABLE: after a train is refused for budget, the width the next driver composes at is persisted here, keyed to the destination and the refusal, with its own expiry.
//!
//! The file is `<fab home>/<project>/.state/landfast/train-width.json`, this service its one writer (under the land record's
//! `.lock` flock), shaped `{"v":1,"base":"<trunk tip the refusal was composed on>","width":N,"at":<seconds>}`. It is read at
//! the top of a batch's compose.

use super::super::git::short;
use super::{now, Lander};
use crate::land::lander::state_dir_path;
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};

pub(crate) const WIDTH_NAME: &str = "train-width.json";
const WIDTH_VERSION: i64 = 1;

pub(crate) const TRAIN_LOOKBACK: usize = 200;

pub(crate) const BUDGET: &str = "refused:budget";

/// The width one destination's next train composes at, and the trunk base it was measured on.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct HeldWidth {
    pub base: String,
    pub width: usize,
    /// Seconds at which it was written (for the expiry read).
    pub at: f64,
}

fn path(dir: &Path) -> PathBuf {
    dir.join(WIDTH_NAME)
}

/// Read the held width under `dir`, if any, as the version this file writes. A missing or unreadable file is no width.
pub(crate) fn read_width(dir: &Path) -> Option<HeldWidth> {
    let raw = fleetd_infra::fs::read_regular(&path(dir)).ok()?;
    let v: Value = serde_json::from_slice(&raw).ok()?;
    let m = v.as_object()?;
    if m.get("v").and_then(Value::as_i64) != Some(WIDTH_VERSION) {
        return None;
    }
    let base = m.get("base").and_then(Value::as_str)?.to_owned();
    let width = m.get("width").and_then(Value::as_u64)? as usize;
    let at = m.get("at").and_then(Value::as_f64)?;
    if width == 0 {
        return None;
    }
    Some(HeldWidth { base, width, at })
}

/// Whether a held width still stands at `at`, given the hold seconds: it is fresh, and its base is still an ancestor of
/// (or equal to) the destination's current head, so it applies to the train about to compose and not to a different trunk.
pub(crate) fn width_stands(held: &HeldWidth, at: f64, hold_s: u64, head: &str, base_is_ancestor: impl Fn(&str, &str) -> bool) -> bool {
    if at - held.at > hold_s as f64 {
        return false;
    }
    held.base == head || base_is_ancestor(&held.base, head)
}

/// Write `width` for `base` under `dir`, replacing any prior record; -> the width written.
fn put_width(dir: &Path, base: &str, width: usize, at: f64) -> Result<usize, String> {
    let mut m = Map::new();
    m.insert("v".into(), json!(WIDTH_VERSION));
    m.insert("base".into(), json!(base));
    m.insert("width".into(), json!(width));
    m.insert("at".into(), json!(at));
    let bytes = fleetd_infra::pyjson::dumps_value(&Value::Object(m), None, true);
    std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    fleetd_infra::fs::replace_atomic(&path(dir), bytes.as_bytes(), fleetd_infra::fs::ReplaceOptions { mode: 0o600 })
        .map_err(|e| format!("{}: {e}", path(dir).display()))?;
    Ok(width)
}

pub(crate) fn write_width(dir: &Path, base: &str, n: usize, floor: u64, at: f64) -> Result<usize, String> {
    put_width(dir, base, n.div_ceil(2).max(floor.max(1) as usize), at)
}

/// Clear the held width under `dir` (a regrow of 0, or a stale record): a best-effort unlink, a missing file no error.
pub(crate) fn clear_width(dir: &Path) {
    let _ = std::fs::remove_file(path(dir));
}

/// A held width said in the train's words, short enough for one line: names the base it was measured on and how wide.
pub(crate) fn say_held(held: &HeldWidth) -> String {
    format!("composing at most {} lane(s): a land train was refused for budget on trunk {} (land.run.train_budget_width_floor, land.run.train_budget_regrow, land.run.budget_width_hold_s)", held.width, short(&held.base))
}

impl Lander {
    /// The state dir a destination's land record and this width record share.
    pub(crate) fn width_dir(&self, root: &Path) -> PathBuf {
        state_dir_path(&self.fab_home, &self.fleet_home, root)
    }

    /// The width a fresh batch composes at on `root`'s trunk `head`: the held one if it still stands, else none. Reads the
    /// durable file, so a brand-new `Lander` (a fresh driver) sees what the budget-refused one wrote.
    pub(crate) fn held_width(&self, root: &Path, head: &str, base_is_ancestor: impl Fn(&str, &str) -> bool) -> Option<HeldWidth> {
        let dir = self.width_dir(root);
        let held = read_width(&dir)?;
        let hold = self.settings().budget_width_hold_s;
        if width_stands(&held, now(), hold, head, base_is_ancestor) {
            Some(held)
        } else {
            // Stale: it no longer applies, so drop it so it never reapplies to a later trunk.
            clear_width(&dir);
            None
        }
    }

    /// Persist the halved width after a budget refusal of an `n`-member train composed on `base`; -> the width written
    /// (never under `land.run.train_budget_width_floor`).
    pub(crate) fn hold_width(&self, root: &Path, base: &str, n: usize) -> usize {
        let dir = self.width_dir(root);
        let floor = self.settings().train_budget_width_floor;
        match write_width(&dir, base, n, floor, now()) {
            Ok(w) => w,
            Err(e) => {
                eprintln!("fleet land: the halved train width did not write: {e}");
                n.div_ceil(2).max(floor.max(1) as usize)
            }
        }
    }

    pub(crate) fn release_width(&self, root: &Path, held: &HeldWidth, composed: usize) {
        if composed < held.width {
            return;
        }
        let dir = self.width_dir(root);
        let regrow = self.settings().train_budget_regrow;
        if regrow == 0 {
            clear_width(&dir);
            return;
        }
        if let Err(e) = put_width(&dir, &held.base, held.width.saturating_mul(regrow as usize), now()) {
            eprintln!("fleet land: the regrown train width did not write: {e}");
        }
    }
}

pub(crate) fn budget_caps(rides: &[(usize, &str)], floor: u64, regrow: u64) -> (Vec<Option<u64>>, Option<u64>) {
    let mut cap: Option<u64> = None;
    let mut out = Vec::with_capacity(rides.len());
    for &(width, outcome) in rides {
        out.push(cap);
        let w = width as u64;
        if outcome == BUDGET && w > 0 {
            cap = Some(w.div_ceil(2).max(floor.max(1)));
        } else if outcome == "landed" && cap.is_some_and(|c| w >= c) {
            cap = if regrow == 0 { None } else { cap.map(|c| c.saturating_mul(regrow)) };
        }
    }
    (out, cap)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmpdir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("land-width-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn a_held_width_round_trips_as_ceil_half() {
        let d = tmpdir("roundtrip");
        write_width(&d, "abc123", 5, 1, 1000.0).unwrap();
        let got = read_width(&d).expect("a width was written");
        assert_eq!(got.width, 3, "ceil(5/2) = 3");
        assert_eq!(got.base, "abc123");
        assert_eq!(got.at, 1000.0);
        write_width(&d, "abc123", 4, 3, 1000.0).unwrap();
        assert_eq!(read_width(&d).unwrap().width, 3, "ceil(4/2) = 2 floored to 3");
        clear_width(&d);
        assert!(read_width(&d).is_none(), "clear removes the record");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn budget_caps_replays_the_ledger_as_priors_width_caps_does() {
        use super::BUDGET;
        let rides: Vec<(usize, &str)> = vec![
            (27, "refused:push"),
            (8, "refused:push"),
            (4, BUDGET),
            (39, BUDGET),
            (20, BUDGET),
            (3, "landed"),
            (10, "refused:tests"),
            (10, "landed"),
        ];
        let (caps, cap) = budget_caps(&rides, 1, 2);
        assert_eq!(caps, vec![None, None, None, Some(2), Some(20), Some(10), Some(10), Some(10)]);
        assert_eq!(cap, Some(20), "a train as wide as the cap fit the hold: it grows by the regrow");
        // The floor: ceil(9/2) = 5 never under 6.
        assert_eq!(budget_caps(&[(9, BUDGET)], 6, 2).1, Some(6));
        // A regrow of 0 lifts the cap at the first landing at its width.
        assert_eq!(budget_caps(&[(9, BUDGET), (5, "landed")], 1, 0).1, None);
        // A narrower landing proves nothing of the cap and leaves it.
        assert_eq!(budget_caps(&[(9, BUDGET), (3, "landed")], 1, 2).1, Some(5));
    }

    #[test]
    fn a_width_stale_past_the_hold_does_not_stand() {
        let d = tmpdir("stale");
        write_width(&d, "abc123", 4, 0, 0.0).unwrap();
        let got = read_width(&d).unwrap();
        // Fresh within the hold, on the same head.
        assert!(width_stands(&got, 100.0, 3600, "abc123", |_, _| false));
        // Past the hold: no longer stands.
        assert!(!width_stands(&got, 3601.0, 3600, "abc123", |_, _| false));
        // Different trunk that does not descend from the base: no longer stands.
        assert!(!width_stands(&got, 100.0, 3600, "other", |_, _| false));
        // Different head, but the base IS its ancestor: stands (same trunk moved ahead).
        assert!(width_stands(&got, 100.0, 3600, "moved", |b, h| b == "abc123" && h == "moved"));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn an_unknown_version_or_zero_width_reads_none() {
        let d = tmpdir("junk");
        std::fs::write(path(&d), b"{\"v\":2,\"base\":\"x\",\"width\":2,\"at\":0}").unwrap();
        assert!(read_width(&d).is_none(), "wrong version is no width");
        std::fs::write(path(&d), b"{\"v\":1,\"base\":\"x\",\"width\":0,\"at\":0}").unwrap();
        assert!(read_width(&d).is_none(), "zero width is no width");
        let _ = std::fs::remove_dir_all(&d);
    }
}
