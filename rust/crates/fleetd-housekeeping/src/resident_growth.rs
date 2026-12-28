
use crate::doctor::{Check, FAULT};
use crate::py_g;
use crate::settings::Settings;
use fleetd_bones::stack_pass::{floor_slope, LayerState, StackItem};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub const DEFAULT_BOUNDED: &str = "fleetd.queue_pull._READ.__self__.git_watch._roles=work.git_watch_max";

#[derive(Clone, Debug)]
pub struct GrowthSettings {
    pub window_s: f64, pub min_s: f64, pub mb_h: f64, pub floor_s: f64, pub warmup_s: f64,
    pub bounded: Vec<String>, pub caps: BTreeMap<String, i64>,
}

impl Default for GrowthSettings {
    fn default() -> Self {
        Self {
            window_s: 3600.0, min_s: 900.0, mb_h: 200.0, floor_s: 300.0, warmup_s: 1800.0,
            bounded: vec![DEFAULT_BOUNDED.to_string()], caps: BTreeMap::new(),
        }
    }
}

impl GrowthSettings {
    pub fn from_settings(settings: &Settings) -> Self {
        let def = Self::default();
        let num = |k: &str, d: f64| { let v = settings.number(k); if v.is_finite() && v > 0.0 { v } else { d } };
        let raw = settings.words("stack.hub.resident_growth_bounded");
        let bounded = if raw.is_empty() { def.bounded.clone() } else { raw };
        let mut caps = BTreeMap::new();
        for word in &bounded {
            if let Some((_, cap_key)) = word.split_once('=') {
                let v = settings.int(cap_key);
                if v > 0 { caps.insert(cap_key.to_string(), v); }
            }
        }
        /// Minimum span in seconds before resident memory growth is judged.
        const RESIDENT_GROWTH_MIN_S: f64 = 900.0;
        Self {
            window_s: num("stack.hub.resident_growth_window_s", def.window_s),
            min_s: RESIDENT_GROWTH_MIN_S,
            mb_h: num("stack.hub.resident_growth_mb_h", def.mb_h),
            floor_s: num("stack.hub.resident_growth_floor_s", def.floor_s),
            warmup_s: num("stack.hub.resident_growth_warmup_s", def.warmup_s),
            bounded, caps,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HeapCensusWalk { pub pid: u32, pub at: i64, pub holders: Vec<(String, u64)>, pub since_prev: Vec<(String, i64)> }

#[derive(Clone, Debug, PartialEq)]
pub struct GrowthSample { pub pid: u32, pub start_ticks: u64, pub uptime_s: Option<f64>, pub rss_kb: Option<u64>, pub smaps_rss_kb: Option<u64> }

#[derive(Clone, Debug, PartialEq)]
pub struct UnitGrowth { pub mb_h: Option<f64>, pub smaps_mb_h: Option<f64>, pub span_s: f64, pub pid: u32, pub floors: usize, pub peak_mb: f64 }

pub fn filling(settings: &GrowthSettings, census: Option<&HeapCensusWalk>, pid: u32, since: f64) -> Option<(String, u64, i64, i64)> {
    let c = census?;
    if c.pid != pid || c.since_prev.is_empty() || !since.is_finite() || (c.at as f64) < since { return None; }
    let (holder, grew) = c.since_prev.iter().max_by_key(|(_, d)| *d)?;
    if *grew <= 0 || c.since_prev.iter().any(|(h, d)| *d == *grew && h != holder) { return None; }
    let cap_key = settings.bounded.iter().filter_map(|w| w.split_once('=')).find_map(|(h, k)| (h == holder).then_some(k))?;
    let cap = *settings.caps.get(cap_key)?;
    if cap <= 0 { return None; }
    let size = c.holders.iter().find_map(|(h, sz)| (h == holder).then_some(*sz))?;
    if size >= cap as u64 { return None; }
    Some((holder.clone(), size, cap, *grew))
}

pub fn derive_growth(ring: &[(f64, BTreeMap<String, GrowthSample>)], now: f64, settings: &GrowthSettings) -> BTreeMap<String, UnitGrowth> {
    let mut out = BTreeMap::new();
    let Some((_, latest)) = ring.last() else { return out; };
    let since = now - settings.window_s;
    for (unit, cur) in latest {
        let (mut pts_rss, mut pts_smaps) = (Vec::new(), Vec::new());
        for (at, map) in ring {
            if !at.is_finite() || !since.is_finite() || *at < since { continue; }
            match map.get(unit) {
                Some(s) if s.pid == cur.pid && s.start_ticks == cur.start_ticks && s.uptime_s.is_none_or(|u| u.is_finite() && u >= settings.warmup_s) && s.rss_kb.is_some() && s.smaps_rss_kb.is_some() => {
                    pts_rss.push((*at, s.rss_kb.unwrap() as f64));
                    pts_smaps.push((*at, s.smaps_rss_kb.unwrap() as f64));
                }
                _ => { pts_rss.clear(); pts_smaps.clear(); }
            }
        }
        let span_s = if pts_rss.len() >= 2 { pts_rss.last().unwrap().0 - pts_rss[0].0 } else { 0.0 };
        let (rss_s, floors, peak_kb) = floor_slope(&pts_rss, settings.floor_s);
        let (smaps_s, _, _) = floor_slope(&pts_smaps, settings.floor_s);
        out.insert(unit.clone(), UnitGrowth {
            mb_h: rss_s.map(|v| v * 3600.0 / 1024.0), smaps_mb_h: smaps_s.map(|v| v * 3600.0 / 1024.0),
            span_s, pid: cur.pid, floors, peak_mb: peak_kb.unwrap_or(0.0) / 1024.0,
        });
    }
    out
}

pub fn items(settings: &GrowthSettings, growth: Option<&BTreeMap<String, UnitGrowth>>, now: f64, census: Option<&HeapCensusWalk>) -> Vec<StackItem> {
    let Some(growth) = growth else { return Vec::new(); };
    let bar = format!("< {} MB/h", py_g(settings.mb_h));
    let measured: BTreeMap<&String, &UnitGrowth> = growth.iter()
        .filter(|(_, g)| g.mb_h.is_some_and(f64::is_finite) && g.smaps_mb_h.is_some_and(f64::is_finite) && g.span_s.is_finite() && g.span_s >= settings.min_s).collect();
    let short: Vec<&str> = growth.keys().filter(|u| !measured.contains_key(*u)).map(String::as_str).collect();
    let (mut fills, mut leaks) = (BTreeMap::new(), BTreeMap::new());
    for (&u, &g) in &measured {
        if g.mb_h.unwrap_or(0.0) >= settings.mb_h {
            let f = filling(settings, census, g.pid, now - g.span_s);
            if f.is_none() { leaks.insert(u, g); }
            fills.insert(u, f);
        }
    }
    let pool = if leaks.is_empty() { &measured } else { &leaks };
    let Some((&unit, &g)) = pool.iter().max_by(|a, b| a.1.mb_h.unwrap_or(0.0).total_cmp(&b.1.mb_h.unwrap_or(0.0))) else {
        return vec![StackItem::new("resident memory growth", LayerState::Unmeasured, format!("{} resident(s), under {}s of samples past a {}s warm-up", growth.len(), settings.min_s as i64, settings.warmup_s as i64), bar)];
    };
    let fill = if leaks.is_empty() { fills.get(unit).and_then(Clone::clone) } else { None };
    let state = if !leaks.is_empty() { LayerState::Broken } else if !short.is_empty() || fill.is_some() { LayerState::Unmeasured } else { LayerState::Ok };
    let coverage = if !short.is_empty() {
        format!("{} of {} residents measured; under {}s past warm-up: {}", measured.len(), growth.len(), settings.min_s as i64, short.join(", "))
    } else { format!("worst of {}", growth.len()) };
    let named = fill.map_or_else(String::new, |(h, sz, cap, gr)| format!("filling: {h} {sz}/{cap} (+{gr} since the walk before); "));
    vec![StackItem::new("resident memory growth", state, format!("{named}{unit} pid {} floor {:+.0} MB/h RSS over {}m ({} sub-windows of {}s, peaks to {:.0} MB; {coverage})", g.pid, g.mb_h.unwrap_or(0.0), (g.span_s / 60.0) as i64, g.floors, settings.floor_s as i64, g.peak_mb), bar)]
}

pub(crate) fn doctor_checks(settings: &Settings, ring: &[(f64, BTreeMap<String, GrowthSample>)], now: f64, census: Option<&HeapCensusWalk>) -> Vec<Check> {
    let cfg = GrowthSettings::from_settings(settings);
    let growth = derive_growth(ring, now, &cfg);
    let feed = (!growth.is_empty()).then_some(&growth);
    items(&cfg, feed, now, census)
        .into_iter().filter(|row| row.state == LayerState::Broken)
        .map(|row| Check::new("resident memory growth", FAULT, row.reading, "inspect resident heap census and memory growth", None))
        .collect()
}

// The resident's bounded-cache heap holders live in the front's own heap census (fleetd-front/src/heap.rs `pass`, appended
// every `fleetd.heap_census_s` to the file `fleetd.heap_census_file` names beneath the state root): one JSON line per pass,
// each a `pid`, a `ts`, and a `structures` array of `Reading { owner, bytes, bound_kind, .. }`. The census's registered
// structures ARE the holder walk the bounded-fill gate reads: each `owner` is the holder name, each `bytes` its size. This
// producer walks that file's newest two lines into a [`HeapCensusWalk`]: `holders` from the newest line, `since_prev` as the
// holder byte change between the two (each holder's delta, ranked by magnitude), `pid` and `at` from the newest line.
//
// FAIL OPEN: a census file that does not read, a line that does not parse, or fewer than two lines each yield `None` — the
// doctor pass then runs with no census, as it did before this producer existed. Nothing here panics and nothing here blocks
// the doctor pass.

/// The resident's heap census file under `state_root`: `<state root>/<fleetd.heap_census_file>`. The name is read from the
/// same shipped fleet catalog the front reads it from (`fleetd_store::settings::catalog::Catalog::shipped_fleet`), under
/// the host override at `<global>/settings.json`; the catalog's own default stands when no override names it.
pub fn census_file(state_root: &Path, settings: &Settings) -> PathBuf {
    let name = settings.text("fleetd.heap_census_file");
    let name = if name.is_empty() {
        fleetd_store::settings::catalog::Catalog::shipped_fleet_arc()
            .default_of("fleetd.heap_census_file")
            .and_then(fleetd_store::settings::val::Value::as_str)
            .unwrap_or_default()
            .to_string()
    } else {
        name
    };
    state_root.join(name)
}

/// The holder byte change between two census lines: each holder's delta, ranked by magnitude, the top `DELTA_TOP` of them,
/// as `(holder, delta)`. A holder in only one line counts against zero.
fn holder_delta(new: &BTreeMap<String, u64>, old: &BTreeMap<String, u64>) -> Vec<(String, i64)> {
    const DELTA_TOP: usize = 10;
    let mut change: BTreeMap<String, i64> = BTreeMap::new();
    for (h, &bytes) in new.iter() {
        *change.entry(h.clone()).or_default() += bytes as i64;
    }
    for (h, &bytes) in old.iter() {
        *change.entry(h.clone()).or_default() -= bytes as i64;
    }
    let mut ranked: Vec<(String, i64)> = change.into_iter().filter(|(_, d)| *d != 0).collect();
    ranked.sort_by(|a, b| b.1.abs().cmp(&a.1.abs()).then_with(|| a.0.cmp(&b.0)));
    ranked.truncate(DELTA_TOP);
    ranked
}

/// One census line's holders and stamp: `(pid, at_seconds, holders)` where `holders` is each owner's heap bytes. None when
/// the line does not parse, names no pid, or holds no readable structure bytes.
fn census_line(raw: &str) -> Option<(u32, i64, BTreeMap<String, u64>)> {
    let v: Value = serde_json::from_str(raw).ok()?;
    let pid = v.get("pid")?.as_u64()?;
    let pid = u32::try_from(pid).ok()?;
    let at = v.get("ts")?.as_f64()?;
    let at = if at.is_finite() { at as i64 } else { return None };
    let structures = v.get("structures")?.as_array()?;
    let mut holders = BTreeMap::new();
    for s in structures {
        let Some(owner) = s.get("owner").and_then(Value::as_str) else { continue };
        let Some(bytes) = s.get("bytes").and_then(Value::as_u64) else { continue };
        holders.insert(owner.to_string(), bytes);
    }
    (!holders.is_empty()).then_some((pid, at, holders))
}

/// The resident's heap census walk from the front's heap census file (`census_file`): the newest two lines' holders and
/// their delta. `None` (fail open) when the file does not read, holds no parsable line, or holds fewer than two lines —
/// the doctor pass then runs with no census, as it did before this producer existed. Never panics.
pub fn heap_census_walk(state_root: &Path, settings: &Settings) -> Option<HeapCensusWalk> {
    let path = census_file(state_root, settings);
    let (bytes, _cut) = fleetd_infra::fs::read_no_follow(&path, 4 << 20, true).ok()?;
    let text = String::from_utf8_lossy(&bytes);
    let mut lines = text.lines().rev().filter(|l| !l.trim().is_empty());
    let (pid, at, holders) = census_line(lines.next()?)?;
    let (_, _, old) = lines.find_map(census_line)?;
    let since_prev = holder_delta(&holders, &old);
    Some(HeapCensusWalk { pid, at, holders: holders.into_iter().collect(), since_prev })
}

pub(crate) fn doctor_checks_live(
    settings: &Settings,
    state_root: &Path,
    ring: &[(f64, BTreeMap<String, GrowthSample>)],
    now: f64,
) -> Vec<Check> {
    let census = heap_census_walk(state_root, settings);
    doctor_checks(settings, ring, now, census.as_ref())
}

#[cfg(test)]
mod tests {
    use super::*;

    const GIT_WATCH: &str = "fleetd.queue_pull._READ.__self__.git_watch._roles";

    fn bounded_settings() -> GrowthSettings {
        let mut s = GrowthSettings::default();
        s.caps.insert("work.git_watch_max".to_owned(), 262_144);
        s
    }

    fn walk(size: u64, since_prev: Vec<(String, i64)>, at: i64) -> HeapCensusWalk {
        HeapCensusWalk {
            pid: 42,
            at,
            holders: vec![(GIT_WATCH.to_owned(), size)],
            since_prev,
        }
    }

    #[test]
    fn filling_rejects_u64_size_wrapping_negative_as_i64() {
        let s = bounded_settings();
        let c_hi = walk((i64::MAX as u64) + 1, vec![(GIT_WATCH.to_owned(), 1000)], 2000);
        let c_max = walk(u64::MAX, vec![(GIT_WATCH.to_owned(), 1000)], 2000);
        assert!(filling(&s, Some(&c_hi), 42, 1000.0).is_none());
        assert!(filling(&s, Some(&c_max), 42, 1000.0).is_none());
    }

    #[test]
    fn filling_fails_closed_on_non_finite_since() {
        let s = bounded_settings();
        let stale = walk(100, vec![(GIT_WATCH.to_owned(), 1000)], 0);
        assert!(filling(&s, Some(&stale), 42, f64::NAN).is_none());
        assert!(filling(&s, Some(&stale), 42, f64::NEG_INFINITY).is_none());
    }

    #[test]
    fn filling_fails_closed_when_unbounded_holder_ties_top_growth() {
        let s = bounded_settings();
        let tied = walk(
            100,
            vec![
                ("unbounded.leak".to_owned(), 50_000),
                (GIT_WATCH.to_owned(), 50_000),
            ],
            2000,
        );
        assert!(filling(&s, Some(&tied), 42, 1000.0).is_none());
    }

    #[test]
    fn items_and_derive_growth_do_not_fail_open_on_nan() {
        let s = bounded_settings();
        let mut growth = BTreeMap::new();
        growth.insert(
            "alpha.service".to_owned(),
            UnitGrowth {
                mb_h: Some(f64::NAN),
                smaps_mb_h: Some(0.0),
                span_s: 1200.0,
                pid: 10,
                floors: 4,
                peak_mb: 100.0,
            },
        );
        growth.insert(
            "beta.service".to_owned(),
            UnitGrowth {
                mb_h: Some(100.0),
                smaps_mb_h: Some(100.0),
                span_s: 1200.0,
                pid: 11,
                floors: 4,
                peak_mb: 200.0,
            },
        );
        let out = items(&s, Some(&growth), 2000.0, None);
        assert_eq!(out.len(), 1);
        let row = &out[0];
        assert_eq!(row.state, LayerState::Unmeasured, "{row:?}");
        assert!(row.reading.contains("beta.service"), "{}", row.reading);
        assert!(!row.reading.contains("NaN"), "{}", row.reading);

        let mut ring = Vec::new();
        let sample = GrowthSample {
            pid: 11,
            start_ticks: 1,
            uptime_s: Some(3600.0),
            rss_kb: Some(1024),
            smaps_rss_kb: Some(1024),
        };
        let mut m0 = BTreeMap::new();
        m0.insert("beta.service".to_owned(), sample.clone());
        ring.push((f64::NAN, m0));
        for i in 0..4 {
            let mut m = BTreeMap::new();
            m.insert("beta.service".to_owned(), sample.clone());
            ring.push((1000.0 + (i as f64) * 300.0, m));
        }
        let derived = derive_growth(&ring, 1900.0, &s);
        let span = derived["beta.service"].span_s;
        assert!(span.is_finite() && (span - 900.0).abs() < 1e-6, "span_s was {span}");
    }
}
