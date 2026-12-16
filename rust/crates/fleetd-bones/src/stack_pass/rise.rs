//! A RISE over the trailing hour (gap-hub-load-pages-fork-rate.json, meta row 0b04cbe9, 12-03): the hub's task births
//! per second and the CPU of its short-lived children, each a minute bucket against the mean of the buckets before it,
//! paged when they stay over a multiple of that mean, whatever load5 says.
//!
//! Ported from what the hub box already computed (example-project fab/bin/runaway-reaper `hub_fork_compare` and `hub_fork_tick`,
//! 9a7387736d "page on a fork storm, not only on load5"): the first valid reading of each minute is that minute's bucket;
//! a bucket is over when it exceeds `stack.hub.births_rise_x` times the mean of the buckets of the
//! `stack.hub.births_rise_trailing_min` minutes before the run it would end; `stack.hub.births_rise_minutes` adjacent
//! minutes over pages ONCE, and as many adjacent minutes at or under re-arm it. One change from the reaper: its mean took
//! the hour before each minute, so a run's own first minute raised the second's baseline; here the run's minutes are
//! left out, and the page names the hour before the rise (12-05 teeth 6843b7b46f: "700/s" against "250/s"). On the gen3 hub the 12-03 11:23am PT storm (500-958 births/s,
//! short-lived children 5-8 cores, against 125-365/s and 1-2 cores the hour before) paged on load5 only, at 11:33; this
//! pages it at its second minute and names its parent.
//!
//! What gen5 adds: the reaper paged only births. Short-lived cores page the same way, from the births slice's fork stream
//! (births.rs: each root spawner's reaped children's CPU over the slice, cutime+cstime as the reaper read it), under a
//! floor (`stack.hub.births_rise_cores_floor`) so a quiet hub's 0.1 to 0.3 cores is never a rise. A comparison needs
//! half the trailing minutes in hand: a restart, which empties the buckets, neither pages from one bucket nor pages a
//! storm twice. A minute with no reading (a counter that did not read, a slice that read no stream) is no bucket.

use super::fmt_g;
use std::collections::{BTreeMap, VecDeque};

/// The two things that rise.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum RiseKind {
    /// Task births per second (/proc/stat `processes`, threads included).
    Births,
    /// Cores of reaped short-lived children (the fork stream's spawners' cutime+cstime over the slice).
    ShortLivedCores,
}

impl RiseKind {
    pub fn as_str(self) -> &'static str {
        match self {
            RiseKind::Births => "births",
            RiseKind::ShortLivedCores => "short-lived-cores",
        }
    }
}

/// The rise keys (settings.rs specs, shipped_fleet.json), read with the births keys at each look.
#[derive(Clone, Debug, PartialEq)]
pub struct RiseSettings {
    /// `stack.hub.births_rise_x` (2): a minute is over above this many times the trailing mean; 0 turns the rise off.
    pub x: f64,
    /// `stack.hub.births_rise_minutes` (2): adjacent minutes over before the page, and at or under before it re-arms.
    pub minutes: usize,
    /// `stack.hub.births_rise_trailing_min` (60): the minutes before a bucket its mean is taken over.
    pub trailing_min: usize,
    /// `stack.hub.births_rise_cores_floor` (1): short-lived cores under this are never over.
    pub cores_floor: f64,
}

impl RiseSettings {
    pub fn on(&self) -> bool {
        self.x > 0.0 && self.minutes > 0 && self.trailing_min > 0
    }
}

/// One minute's reading: the births rate, the short-lived cores (None: unread this minute) and who they came from.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct MinuteSample {
    pub at: f64,
    pub births_per_s: Option<f64>,
    pub short_lived_cores: Option<f64>,
    /// The top spawners by births, each named with its count in the slice.
    pub births_parents: Vec<(String, u64)>,
    /// The top spawners by their reaped children's CPU, each with its cores.
    pub short_lived_parents: Vec<(String, f64)>,
}

/// One page owed: what rose, the minute it qualified (its id) and the text.
#[derive(Clone, Debug, PartialEq)]
pub struct RisePage {
    pub kind: RiseKind,
    pub minute: i64,
    pub text: String,
}

/// One kind's run of adjacent minutes and whether it has emitted a page request, independent of delivery.
#[derive(Clone, Debug, Default, PartialEq)]
struct Episode {
    levels: VecDeque<(i64, bool)>,
    emitted: bool,
}

/// The minute buckets and both episodes, handed look to look on the births reading.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Rise {
    buckets: BTreeMap<RiseKind, BTreeMap<i64, f64>>,
    episodes: BTreeMap<RiseKind, Episode>,
    last: Option<i64>,
}

fn minute(at: f64) -> i64 {
    (at / 60.0).floor() as i64
}

impl Rise {
    /// Whether a reading at `at` is the first of a new minute: the look takes its slice then, so the minute has its
    /// short-lived cores and its parents named.
    pub fn due(&self, at: f64) -> bool {
        self.last.is_none_or(|m| minute(at) > m)
    }

    /// Fold one reading. Only the first reading of a minute counts (the reaper's "first valid rate per ledger minute");
    /// a later one in the same minute, or one from before it, changes nothing.
    pub fn observe(&mut self, sample: &MinuteSample, s: &RiseSettings) -> Vec<RisePage> {
        let m = minute(sample.at);
        if !s.on() || !self.due(sample.at) {
            return Vec::new();
        }
        self.last = Some(m);
        let mut pages = Vec::new();
        for (kind, value) in [(RiseKind::Births, sample.births_per_s), (RiseKind::ShortLivedCores, sample.short_lived_cores)] {
            let Some(value) = value.filter(|v| v.is_finite() && *v >= 0.0) else { continue };
            let buckets = self.buckets.entry(kind).or_default();
            // The trailing minutes before the run that would end at this minute: a rise never raises its own baseline.
            let hi = m - (s.minutes as i64 - 1);
            let lo = hi - s.trailing_min as i64;
            buckets.retain(|&b, _| b >= lo);
            let prior: Vec<f64> = buckets.range(lo..hi).map(|(_, v)| *v).collect();
            buckets.insert(m, value);
            let ep = self.episodes.entry(kind).or_default();
            // Under half the trailing minutes in hand there is no comparison, and no run carries across it.
            if prior.len() * 2 < s.trailing_min {
                ep.levels.clear();
                continue;
            }
            let mean = prior.iter().sum::<f64>() / prior.len() as f64;
            let floor = if kind == RiseKind::ShortLivedCores { s.cores_floor } else { 0.0 };
            let over = value > s.x * mean && value >= floor;
            if ep.levels.back().is_some_and(|&(b, _)| b != m - 1) {
                ep.levels.clear();
            }
            ep.levels.push_back((m, over));
            while ep.levels.len() > s.minutes {
                ep.levels.pop_front();
            }
            if ep.levels.len() < s.minutes || ep.levels.iter().any(|&(_, o)| o != over) {
                continue;
            }
            if over && !ep.emitted {
                ep.emitted = true;
                pages.push(RisePage { kind, minute: m, text: text(kind, value, mean, s, sample) });
            } else if !over && ep.emitted {
                ep.emitted = false;
            }
        }
        pages
    }
}

fn text(kind: RiseKind, value: f64, mean: f64, s: &RiseSettings, sample: &MinuteSample) -> String {
    let run = format!("over {}x the trailing {}-minute mean for {} minute(s)", fmt_g(s.x), s.trailing_min, s.minutes);
    match kind {
        RiseKind::Births => {
            let parents: Vec<String> = sample.births_parents.iter().map(|(who, n)| format!("{who} ({n} births)")).collect();
            format!(
                "task births {value:.0}/s (threads incl.) {run} ({mean:.0}/s), whatever load5 reads; top forking parent: {}",
                if parents.is_empty() { "UNKNOWN (no slice named one this minute)".to_owned() } else { parents.join(", ") }
            )
        }
        RiseKind::ShortLivedCores => {
            let parents: Vec<String> =
                sample.short_lived_parents.iter().map(|(who, cores)| format!("{who} {cores:.1} cores")).collect();
            format!(
                "short-lived children's CPU {value:.1} cores {run} ({mean:.1} cores); their parents, by reaped children's CPU: {}",
                if parents.is_empty() { "UNKNOWN".to_owned() } else { parents.join(", ") }
            )
        }
    }
}
