//! How a pass cuts its suite into parts (gen3 land/parts.py, shared there with the push rung, and land/keeper.py's
//! parts_for, part_slots, tier_slots and tier_exclusion): longest first onto the soonest finishing part, each part sized for
//! the free slot it is expected to take, so the slowest node no longer finishes the pass last.

use super::conf::Conf;
use super::plan::width_asked;
use serde_json::{Map, Value};
use std::collections::BTreeMap;

/// {module: seconds} a verdict's walls census keeps (at core speed 1.0 under `tasks.trunk_keeper.walls_by_core_speed`).
pub type Walls = BTreeMap<String, f64>;
/// {node: speed} in the walls' unit.
pub type Speeds = BTreeMap<String, f64>;
/// One part's slot: the node it is sized for (None: whichever frees) and that node's speed.
pub type Slot = (Option<String>, f64);

/// gen3 land/parts.py weights: {module: its wall}, an unmeasured one the median of those that ran (1 when none did).
pub fn weights(mods: &[String], walls: &Walls) -> BTreeMap<String, f64> {
    let mut known: Vec<f64> = mods.iter().filter_map(|m| walls.get(m).copied()).collect();
    known.sort_by(f64::total_cmp);
    let guess = known.get(known.len() / 2).copied().unwrap_or(1.0);
    mods.iter().map(|m| (m.clone(), walls.get(m).copied().unwrap_or(guess))).collect()
}

/// gen3 land/parts.py lpt: `mods` onto one list per speed, longest first, each onto the list it finishes soonest on
/// ((load + wall) / speed), each list longest first; an empty list is kept so a caller's list still names its slot.
/// `parallel` (the modules a list runs at once): a list then finishes at its longest module or its load over
/// `parallel`, whichever is longer, over its speed.
pub fn lpt(mods: &[String], walls: &Walls, speeds: &[f64], parallel: Option<f64>) -> Vec<Vec<String>> {
    if speeds.is_empty() {
        return Vec::new();
    }
    let weight = weights(mods, walls);
    // [load, index, modules, speed, longest]
    let mut bins: Vec<(f64, usize, Vec<String>, f64, f64)> =
        speeds.iter().enumerate().map(|(i, s)| (0.0, i, Vec::new(), *s, 0.0)).collect();
    let mut order: Vec<&String> = mods.iter().collect();
    order.sort_by(|a, b| weight[*b].total_cmp(&weight[*a]).then_with(|| a.cmp(b)));
    for module in order {
        let wall = weight[module];
        let finish = |b: &(f64, usize, Vec<String>, f64, f64)| -> (f64, f64, usize) {
            match parallel.filter(|p| *p > 0.0) {
                None => ((b.0 + wall) / b.3, 0.0, b.1),
                Some(p) => (b.4.max(wall).max((b.0 + wall) / p) / b.3, (b.0 + wall) / b.3, b.1),
            }
        };
        let soonest = (0..bins.len())
            .min_by(|&x, &y| {
                let (a, b) = (finish(&bins[x]), finish(&bins[y]));
                a.0.total_cmp(&b.0).then(a.1.total_cmp(&b.1)).then(a.2.cmp(&b.2))
            })
            .expect("lpt needs at least one speed");
        let bin = &mut bins[soonest];
        bin.0 += wall;
        bin.4 = bin.4.max(wall);
        bin.2.push(module.clone());
    }
    bins.into_iter().map(|b| b.2).collect()
}

/// gen3 land/parts.py pack: `mods` in at most `parts` lists (LPT at equal speeds), no empty list.
pub fn pack(mods: &[String], walls: &Walls, parts: i64) -> Vec<Vec<String>> {
    let n = (parts.max(0) as usize).min(mods.len()).max(1);
    lpt(mods, walls, &vec![1.0; n], None).into_iter().filter(|b| !b.is_empty()).collect()
}

/// Maximum slots materialized per host from untrusted `fab capacity --json` input.
const MAX_SLOTS_PER_HOST: usize = 4096;

/// gen3 land/parts.py free_slots: one [node, speed] per whole ask of `per` cores a node's free cores hold in a
/// `fab capacity --json` reading, fastest first; the speed is `speeds`' keeper speed for the node, else its catalog's.
pub fn free_slots(load: &Map<String, Value>, per: i64, speeds: &Speeds) -> Vec<(String, f64)> {
    let per = per.max(1) as f64;
    let mut out = Vec::new();
    for (host, row) in load {
        let Some(row) = row.as_object() else { continue };
        let catalog = row.get("core_speed").and_then(Value::as_f64).filter(|s| s.is_finite() && *s > 0.0).unwrap_or(0.0);
        let speed = speeds.get(host).copied().filter(|s| s.is_finite() && *s != 0.0).unwrap_or(catalog);
        let free = row.get("free_cores").and_then(Value::as_f64).filter(|f| f.is_finite() && *f > 0.0).unwrap_or(0.0);
        let count = (free / per).floor().clamp(0.0, MAX_SLOTS_PER_HOST as f64) as usize;
        for _ in 0..count {
            out.push((host.clone(), speed));
        }
    }
    out.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    out
}

/// gen3 land/parts.py node_throughput: {node: keeper speed}, each node's median of its newest `window` part samples
/// ({node, expect_s, wall_s, at}: expected wall at speed 1.0 over the wall the body took) no older than `max_age_s`; a
/// node with fewer than `least` is left out. {} when `window` is 0.
pub(crate) fn node_throughput(samples: &[Value], window: i64, least: i64, max_age_s: f64, now: f64) -> Speeds {
    let least = least.max(1) as usize;
    if window <= 0 || !now.is_finite() || !max_age_s.is_finite() {
        return Speeds::new();
    }
    let mut kept: BTreeMap<String, Vec<(f64, f64)>> = BTreeMap::new();
    for row in samples {
        let Some(node) = row.get("node").and_then(Value::as_str) else { continue };
        let num = |k: &str| row.get(k).and_then(Value::as_f64).filter(|v| *v > 0.0 && v.is_finite());
        let (Some(expect), Some(wall), Some(at)) = (num("expect_s"), num("wall_s"), num("at")) else { continue };
        if max_age_s > 0.0 && now - at > max_age_s {
            continue;
        }
        let ratio = expect / wall;
        if !ratio.is_finite() {
            continue;
        }
        kept.entry(node.to_owned()).or_default().push((at, ratio));
    }
    let mut out = Speeds::new();
    for (node, mut rows) in kept {
        rows.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.total_cmp(&b.1)));
        let from = rows.len().saturating_sub(window as usize);
        let mut recent: Vec<f64> = rows[from..].iter().map(|r| r.1).collect();
        if recent.len() >= least {
            recent.sort_by(f64::total_cmp);
            let mid = recent.len() / 2;
            let median = if recent.len() % 2 == 1 { recent[mid] } else { (recent[mid - 1] + recent[mid]) / 2.0 };
            out.insert(node, (median * 1e4).round() / 1e4);
        }
    }
    out
}

/// gen3 land/keeper.py parts_for: how many parts one need group splits into. Under `parts_by_work` the fewest whose work,
/// run `parallel_asked` at once, fills no more than one longest module's wall a part, at most `parts`; else `parts`.
pub fn parts_for(mods: &[String], walls: &Walls, conf: &Conf) -> i64 {
    let most = conf.parts.max(1);
    if !conf.parts_by_work || mods.is_empty() {
        return most;
    }
    let weight = weights(mods, walls);
    let longest = weight.values().copied().fold(f64::MIN, f64::max);
    let slots = super::plan::parallel_asked(conf, mods.len(), false, false).max(1) as f64;
    if longest <= 0.0 {
        return 1;
    }
    let work: f64 = weight.values().sum();
    ((work / (slots * longest)).ceil() as i64).clamp(1, most)
}

/// A pass's recorded read of the free slots (gen3 land/keeper.py part_slots' snapshot).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Fabric {
    pub fast: Vec<String>,
    pub slow: Vec<String>,
    /// [[node, speed]] fastest first.
    pub slots: Vec<(String, f64)>,
    /// Every node's speed in the walls' unit, each part declares (FAB_EXPECT_SPEEDS).
    pub speeds: Speeds,
    /// The quiet nodes' slots, fastest first, when the reading names a node's timing quiet.
    pub quiet_slots: Option<Vec<(String, f64)>>,
}

/// gen3 land/keeper.py part_slots: the free slots a pass sizes its parts for from one `fab capacity --json` reading
/// (`load`: {node: {core_speed, free_cores, timing_quiet}}). None when the tier speed and quiet parts are both off, or the
/// nodes are one tier and no node says whether it is quiet: the parts are then sized equal.
pub fn part_slots(conf: &Conf, load: &Map<String, Value>, speeds: &Speeds) -> Option<Fabric> {
    let least = conf.part_min_core_speed;
    if least == 0.0 && !conf.quiet_part {
        return None;
    }
    let rows: BTreeMap<&String, &Map<String, Value>> = load
        .iter()
        .filter_map(|(h, r)| r.as_object().map(|r| (h, r)))
        .filter(|(_, r)| r.get("core_speed").and_then(Value::as_f64).is_some_and(|s| s > 0.0))
        .collect();
    let own = |host: &String, row: &Map<String, Value>| {
        speeds.get(host).copied().filter(|s| *s != 0.0).unwrap_or_else(|| row["core_speed"].as_f64().unwrap_or(0.0))
    };
    let fast: Vec<String> = rows.iter().filter(|(h, r)| own(h, r) >= least).map(|(h, _)| (*h).clone()).collect();
    let slow: Vec<String> = rows.keys().filter(|h| !fast.contains(h)).map(|h| (*h).clone()).collect();
    let width = match width_asked(conf) {
        0 => conf.cores,
        w => w,
    };
    let tiered: Map<String, Value> = rows.iter().map(|(h, r)| ((*h).clone(), Value::Object((*r).clone()))).collect();
    let slots = if least != 0.0 && !fast.is_empty() && !slow.is_empty() { free_slots(&tiered, width, speeds) } else { Vec::new() };
    let unrounded: Speeds = rows.iter().map(|(h, r)| ((*h).clone(), own(h, r))).collect();
    let mut fabric = Fabric {
        fast,
        slow,
        slots,
        speeds: unrounded.iter().map(|(h, s)| (h.clone(), (s * 1e4).round() / 1e4)).collect(),
        quiet_slots: None,
    };
    if conf.quiet_part && load.values().any(|r| r.get("timing_quiet").is_some_and(Value::is_boolean)) {
        let floor = if conf.cores_min != 0 { conf.cores_min } else { width } as f64;
        let mut quiet: Vec<(String, f64)> = load
            .iter()
            .filter(|(_, r)| r.get("timing_quiet") == Some(&Value::Bool(true)))
            .filter(|(_, r)| r.get("free_cores").and_then(Value::as_f64).unwrap_or(0.0) >= floor)
            .map(|(h, _)| (h.clone(), unrounded.get(h).copied().unwrap_or(1.0)))
            .collect();
        quiet.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        fabric.quiet_slots = Some(quiet);
    }
    (!fabric.slots.is_empty() || fabric.quiet_slots.is_some()).then_some(fabric)
}

/// gen3 land/keeper.py tier_slots: the slot each part of each share ([(modules, parts)]) is sized for: the fastest free
/// slots first, each to the share whose work has the least speed yet; a part past the free slots takes the slowest slot's
/// speed and no node. [None] a share when `fabric` names no slots.
pub fn tier_slots(shares: &[(&[String], i64)], walls: &Walls, fabric: Option<&Fabric>) -> Vec<Option<Vec<Slot>>> {
    let Some(fabric) = fabric.filter(|f| !f.slots.is_empty()) else {
        return vec![None; shares.len()];
    };
    let work: Vec<f64> = shares.iter().map(|(mods, _)| weights(mods, walls).values().sum()).collect();
    let want: Vec<usize> = shares.iter().map(|(mods, n)| (*n).min(mods.len() as i64).max(1) as usize).collect();
    let mut got: Vec<Vec<Slot>> = vec![Vec::new(); shares.len()];
    for (node, speed) in &fabric.slots {
        let open: Vec<usize> = (0..shares.len()).filter(|&i| got[i].len() < want[i]).collect();
        if open.is_empty() {
            break;
        }
        let rank = |i: usize| {
            let sum: f64 = got[i].iter().map(|s| s.1).sum();
            (if got[i].is_empty() { f64::INFINITY } else { work[i] / sum }, work[i], -(i as i64))
        };
        let mine = *open
            .iter()
            .max_by(|&&a, &&b| {
                let (x, y) = (rank(a), rank(b));
                x.0.total_cmp(&y.0).then(x.1.total_cmp(&y.1)).then(x.2.cmp(&y.2))
            })
            .expect("open is not empty");
        got[mine].push((Some(node.clone()), *speed));
    }
    let slowest = fabric.slots.last().map(|s| s.1).unwrap_or(1.0);
    got.into_iter()
        .zip(want)
        .map(|(mut mine, n)| {
            while mine.len() < n {
                mine.push((None, slowest));
            }
            Some(mine)
        })
        .collect()
}

/// gen3 land/keeper.py tier_exclusion: the nodes a part sized for `slot` asks not to run on, the other tier's; none for a
/// part sized for no node. A preference fabd lets go of past node.pin_patience_s, never host evidence.
pub fn tier_exclusion(fabric: Option<&Fabric>, slot: Option<&Slot>) -> Vec<String> {
    match (fabric, slot) {
        (Some(f), Some((Some(node), _))) => {
            if f.fast.contains(node) {
                f.slow.clone()
            } else {
                f.fast.clone()
            }
        }
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod hardening_w3_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn lpt_empty_speeds_returns_empty_without_panicking() {
        let mods = vec!["tests.test_a".to_owned()];
        let out = lpt(&mods, &BTreeMap::new(), &[], None);
        assert!(out.is_empty(), "expected empty bins for empty speeds, got {out:?}");
    }

    #[test]
    fn free_slots_caps_pathological_free_cores_to_prevent_oom() {
        let mut load = Map::new();
        load.insert("n1".into(), json!({"free_cores": 100_000.0, "core_speed": 1.0}));
        let slots = free_slots(&load, 1, &BTreeMap::new());
        assert!(
            slots.len() <= 4096,
            "free_slots allocated unbounded {} slots from untrusted free_cores",
            slots.len()
        );
    }

    #[test]
    fn node_throughput_fails_closed_on_nan_now_and_skips_infinite_ratio() {
        let stale = vec![json!({"node": "n1", "expect_s": 10.0, "wall_s": 5.0, "at": 100.0})];
        let got_nan = node_throughput(&stale, 10, 1, 60.0, f64::NAN);
        assert!(got_nan.is_empty(), "node_throughput accepted stale sample on NaN now: {got_nan:?}");

        let huge = vec![json!({"node": "n1", "expect_s": 1e308, "wall_s": 1e-10, "at": 1000.0})];
        let got_inf = node_throughput(&huge, 10, 1, 60.0, 1000.0);
        assert!(got_inf.is_empty(), "node_throughput emitted non-finite speed: {got_inf:?}");
    }
}
