#![forbid(unsafe_code)]

use super::git::Expired;
use std::collections::{BTreeMap, BTreeSet};

/// Lander push-timeout reason line: whether the push ended waiting for a node or on its own wall.
pub fn push_timeout_line(expired: Expired, queue_s: u64, wall_s: u64) -> String {
    match expired {
        Expired::Queue => format!(
            "git push timed out after {queue_s} s waiting for its gate job to reach a node (land.run.push_queue_s); the tests never ran: fabd's queue is the blocker, not the push's budget"
        ),
        Expired::Wall => format!("git push timed out after {wall_s} s (land.run.push_timeout_s)"),
    }
}

/// Minimum cores a module job may ask: 1 when `push.tests_cores_follow_seconds` is on, else `cores_min`.
pub fn rung_least(cores_min: u32, follow_seconds: bool) -> u32 {
    if follow_seconds { 1 } else { cores_min }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct SplitStats { pub pieces: usize, pub longest: f64, pub total: f64 }

#[derive(Clone, Debug, Default, PartialEq)]
pub struct RungMemoRow { pub s: Option<f64>, pub at: f64, pub split: Option<SplitStats> }

#[derive(Clone, Debug, PartialEq)]
pub struct RungSeconds { pub longest: f64, pub total: f64, pub measured: usize, pub unmeasured: usize, pub unknown: bool }

#[derive(Clone, Debug, PartialEq)]
pub struct RungPart { pub modules: Vec<String>, pub slot: Option<(String, f64)>, pub avoid: Vec<String> }

pub const QUIET_CORES: u32 = 4;

#[derive(Clone, Debug, PartialEq)]
pub struct PlannedRungPart {
    pub part: RungPart,
    pub cores: u32,
    pub quiet: bool,
}

pub fn rung_seconds(order: &[String], split: &BTreeSet<String>, memo: &BTreeMap<String, RungMemoRow>, max_age: f64, now: f64) -> RungSeconds {
    let fresh_split = |key: &str| memo.get(key).filter(|r| max_age <= 0.0 || now - r.at <= max_age).and_then(|r| r.split.as_ref());
    let (mut longest, mut total, mut measured, mut unmeasured, mut unknown) = (0.0f64, 0.0f64, 0usize, 0usize, false);
    for name in order {
        let seen = memo.get(name);
        let fresh = seen.is_some_and(|r| max_age <= 0.0 || now - r.at <= max_age);
        if split.contains(name) {
            if let Some(st) = if fresh { seen.and_then(|r| r.split.as_ref()) } else { None } {
                let prefix = format!("{name}.");
                if split.iter().any(|sub| sub.starts_with(&prefix) && fresh_split(sub).is_none()) { unknown = true; }
                longest = longest.max(st.longest);
                total += st.total;
                measured += 1;
                continue;
            }
            unknown = true;
        }
        if let Some(s) = if fresh { seen.and_then(|r| r.s).filter(|v| v.is_finite() && *v > 0.0) } else { None } {
            longest = longest.max(s);
            total += s;
            measured += 1;
        } else {
            unmeasured += 1;
        }
    }
    RungSeconds { longest, total, measured, unmeasured, unknown }
}

pub fn expected_wall(longest: f64, total: f64, measured: usize, unmeasured: usize, cores: u32) -> Option<f64> {
    if measured == 0 { return None; }
    let work = total + (unmeasured as f64) * total / (measured as f64);
    Some(longest.max(work / (cores.max(1) as f64)))
}

pub fn rung_expect(order: &[String], split: &BTreeSet<String>, memo: &BTreeMap<String, RungMemoRow>, max_age: f64, cores: u32, now: f64) -> Option<f64> {
    let sec = rung_seconds(order, split, memo, max_age, now);
    expected_wall(sec.longest, sec.total, sec.measured, sec.unmeasured, cores)
}

#[allow(clippy::too_many_arguments)]
pub fn rung_cores_with_split(cores_max: u32, cores_min: u32, follow_seconds: bool, order: &[String], split: &BTreeSet<String>, memo: &BTreeMap<String, RungMemoRow>, max_age: f64, now: f64) -> u32 {
    let cap = cores_max.max(1);
    let sec = rung_seconds(order, split, memo, max_age, now);
    if sec.unknown { return cap; }
    let busy = if sec.longest > 0.0 { ((sec.total / sec.longest).ceil() as u32).saturating_add(sec.unmeasured as u32) } else { sec.unmeasured as u32 };
    let least = rung_least(cores_min, follow_seconds).max(1).min(cap);
    busy.min(cap).max(least).max(1)
}

#[allow(clippy::too_many_arguments)]
pub fn rung_parts<F>(order: &[String], split: &BTreeSet<String>, memo: &BTreeMap<String, RungMemoRow>, max_age: f64, cores: u32, budget: f64, most: usize, now: f64, mut read_slots: F) -> Vec<RungPart>
where
    F: FnMut() -> (Vec<(String, f64)>, BTreeMap<String, f64>),
{
    let one = || vec![RungPart { modules: order.to_vec(), slot: None, avoid: Vec::new() }];
    if order.len() < 2 || !budget.is_finite() || budget <= 0.0 { return one(); }
    let sec = rung_seconds(order, split, memo, max_age, now);
    if sec.measured == 0 { return one(); }
    let work = sec.total + (sec.unmeasured as f64) * sec.total / (sec.measured as f64);
    let cap = if most == 0 { order.len() } else { most.min(order.len()) };
    let want = ((work / (budget * (cores.max(1) as f64))).ceil() as usize).min(cap);
    if want < 2 { return one(); }
    let (mut free, speeds) = read_slots();
    free.retain(|(_, sp)| sp.is_finite() && *sp > 0.0);
    free.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    free.truncate(want);
    if free.len() < 2 { return one(); }
    let mut walls = BTreeMap::new();
    for name in order {
        let g = rung_seconds(std::slice::from_ref(name), split, memo, max_age, now);
        if g.measured > 0 { walls.insert(name.clone(), g.total); }
    }
    let slot_speeds: Vec<f64> = free.iter().map(|(_, s)| *s).collect();
    let bins = lpt(order, &walls, &slot_speeds, Some(cores.max(1) as f64));
    let mut place = BTreeMap::new();
    for (i, mine) in bins.iter().enumerate() { for m in mine { place.insert(m.as_str(), i); } }
    let mut out = Vec::new();
    for (i, (node, speed)) in free.into_iter().enumerate() {
        let mine: Vec<String> = order.iter().filter(|m| place.get(m.as_str()) == Some(&i)).cloned().collect();
        if !mine.is_empty() {
            let avoid: Vec<String> = speeds.iter().filter(|(h, &sp)| sp.is_finite() && sp > 0.0 && sp < speed && h.as_str() != node.as_str()).map(|(h, _)| h.clone()).collect();
            out.push(RungPart { modules: mine, slot: Some((node, speed)), avoid });
        }
    }
    if out.len() > 1 { out } else { one() }
}

pub fn quiet_parts<F>(
    order: &[String],
    split: &BTreeSet<String>,
    memo: &BTreeMap<String, RungMemoRow>,
    max_age: f64,
    most: usize,
    now: f64,
    read_slots: F,
) -> Vec<RungPart>
where
    F: FnMut() -> (Vec<(String, f64)>, BTreeMap<String, f64>),
{
    let longest = rung_seconds(order, split, memo, max_age, now).longest;
    rung_parts(order, split, memo, max_age, 1, longest, most, now, read_slots)
}

pub fn quiet_avoid(speeds: &BTreeMap<String, f64>, share: f64) -> Vec<String> {
    if !share.is_finite() || share <= 0.0 {
        return Vec::new();
    }
    let known: BTreeMap<&str, f64> = speeds
        .iter()
        .filter(|(_, &sp)| sp.is_finite() && sp > 0.0)
        .map(|(h, &sp)| (h.as_str(), sp))
        .collect();
    let Some(&top) = known.values().max_by(|a, b| a.total_cmp(b)) else {
        return Vec::new();
    };
    known
        .into_iter()
        .filter(|(_, sp)| *sp < share * top)
        .map(|(h, _)| h.to_owned())
        .collect()
}

pub fn quiet_part_cores(mine_cores: u32, cores: u32) -> u32 {
    mine_cores.max(cores.min(QUIET_CORES))
}

#[allow(clippy::too_many_arguments)]
pub fn plan_rung_parts<FP, FQ>(
    order: &[String],
    quiet_modules: &BTreeSet<String>,
    split: &BTreeSet<String>,
    memo: &BTreeMap<String, RungMemoRow>,
    max_age: f64,
    cores: u32,
    cores_min: u32,
    follow_seconds: bool,
    budget: f64,
    most: usize,
    quiet_speed_share: f64,
    now: f64,
    read_packed_slots: FP,
    mut read_quiet_slots: FQ,
) -> Vec<PlannedRungPart>
where
    FP: FnMut() -> (Vec<(String, f64)>, BTreeMap<String, f64>),
    FQ: FnMut() -> (Vec<(String, f64)>, BTreeMap<String, f64>),
{
    let timing: Vec<String> = order.iter().filter(|m| quiet_modules.contains(*m)).cloned().collect();
    let packed: Vec<String> = order.iter().filter(|m| !quiet_modules.contains(*m)).cloned().collect();
    let job_cores = rung_cores_with_split(cores, cores_min, follow_seconds, order, split, memo, max_age, now);

    let mut cut: Vec<(RungPart, bool)> = Vec::new();
    if !packed.is_empty() {
        for part in rung_parts(&packed, split, memo, max_age, job_cores, budget, most, now, read_packed_slots) {
            cut.push((part, false));
        }
    }
    if !timing.is_empty() {
        let mut cached_quiet = None;
        let mut qparts = quiet_parts(&timing, split, memo, max_age, most, now, || {
            let (slots, speeds) = cached_quiet.get_or_insert_with(&mut read_quiet_slots);
            let capped = if most == 1 {
                Vec::new()
            } else {
                let cap = if most == 0 { order.len() } else { most };
                slots.iter().take(cap).cloned().collect()
            };
            (capped, speeds.clone())
        });
        if quiet_speed_share.is_finite() && quiet_speed_share > 0.0 {
            let (_, speeds) = cached_quiet.get_or_insert_with(&mut read_quiet_slots);
            let slow = quiet_avoid(speeds, quiet_speed_share);
            if !slow.is_empty() {
                for p in &mut qparts {
                    let mut merged: BTreeSet<String> = p.avoid.iter().cloned().collect();
                    merged.extend(slow.iter().cloned());
                    p.avoid = merged.into_iter().collect();
                }
            }
        }
        for part in qparts {
            cut.push((part, true));
        }
    }
    let total_parts = cut.len();
    let has_quiet = !timing.is_empty();
    cut.into_iter()
        .map(|(part, quiet)| {
            let mut mine_cores = if total_parts == 1 || (!has_quiet && !quiet) {
                job_cores
            } else {
                rung_cores_with_split(cores, cores_min, follow_seconds, &part.modules, split, memo, max_age, now)
            };
            if quiet {
                mine_cores = quiet_part_cores(mine_cores, cores);
            }
            PlannedRungPart { part, cores: mine_cores, quiet }
        })
        .collect()
}

pub fn declare_rung_env(base_env: &BTreeMap<String, String>, setting_exclude: &[String], avoid: &[String], expect_s: Option<f64>, replace_x: f64) -> BTreeMap<String, String> {
    let mut env: BTreeMap<String, String> = base_env.iter().filter(|(k, _)| k.as_str() != "FAB_EXPECT_S" && k.as_str() != "FAB_REPLACE_X").map(|(k, v)| (k.clone(), v.clone())).collect();
    if let Some(secs) = expect_s.filter(|s| s.is_finite() && *s > 0.0) {
        if replace_x.is_finite() && replace_x > 0.0 {
            env.insert("FAB_EXPECT_S".to_owned(), format!("{}", (secs.round() as i64).max(1)));
            env.insert("FAB_REPLACE_X".to_owned(), format!("{replace_x}"));
        }
    }
    env.insert("FAB_CANCEL_ON_EXIT".to_owned(), "1".to_owned());
    // The caller's exclusions and the setting's bind; the slower nodes a part would rather not start on are a wish, which
    // fabd relaxes once no other node fits.
    for (name, more) in [("FAB_EXCLUDE_HOSTS", setting_exclude), ("FAB_AVOID_HOSTS", avoid)] {
        let mut hosts: BTreeSet<String> = env.get(name).into_iter().flat_map(|raw| raw.split(|c: char| c == ',' || c.is_whitespace()))
            .filter(|s| !s.is_empty()).map(str::to_owned).collect();
        hosts.extend(more.iter().filter(|s| !s.is_empty()).cloned());
        if !hosts.is_empty() {
            env.insert(name.to_owned(), hosts.into_iter().collect::<Vec<_>>().join(","));
        }
    }
    env
}

fn weights(mods: &[String], walls: &BTreeMap<String, f64>) -> BTreeMap<String, f64> {
    let mut known: Vec<f64> = mods.iter().filter_map(|m| walls.get(m).copied()).collect();
    known.sort_by(f64::total_cmp);
    let guess = known.get(known.len() / 2).copied().unwrap_or(1.0);
    mods.iter().map(|m| (m.clone(), walls.get(m).copied().unwrap_or(guess))).collect()
}

fn lpt(mods: &[String], walls: &BTreeMap<String, f64>, speeds: &[f64], parallel: Option<f64>) -> Vec<Vec<String>> {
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
