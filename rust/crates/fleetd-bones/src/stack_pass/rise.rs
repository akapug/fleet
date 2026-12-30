//! A RISE over the trailing hour: the hub's task births per second and the CPU of its short-lived children, each a minute bucket against the mean of the buckets before it, paged when they stay over a multiple of that mean, whatever load5 says.

use super::fmt_g;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, VecDeque};

/// The two things that rise.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum RiseKind {
    /// Task births per second (/proc/stat `processes`, threads included).
    Births,
    /// Cores of reaped short-lived children (the fork stream's spawners' cutime+cstime over the slice).
    ShortLivedCores,
    /// The median births rate of the last [`SUSTAINED_MIN`] minutes over the births bar, load or not. A rise compares
    /// with the hour before, so a hub that stays high stops rising and told nobody.
    Sustained,
}

/// The minutes the median is taken over, and how many of them must have read (a restart empties the buckets).
const SUSTAINED_MIN: i64 = 30;
const SUSTAINED_READ: usize = 25;

impl RiseKind {
    pub fn as_str(self) -> &'static str {
        match self {
            RiseKind::Births => "births",
            RiseKind::ShortLivedCores => "short-lived-cores",
            RiseKind::Sustained => "births-sustained",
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
    /// `stack.hub.births_per_s_bar`: the line the 30-minute median is held against; 0 turns that page off.
    pub sustained_bar: f64,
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
    /// For [`RiseKind::Sustained`], the unit of the top spawner: who is told follows from whose it is.
    pub unit: Option<String>,
}

/// One kind's run of adjacent minutes and whether it has emitted a page request, independent of delivery.
#[derive(Clone, Debug, Default, PartialEq)]
struct Episode {
    levels: VecDeque<(i64, bool)>,
    emitted: bool,
}

/// What the onset file keeps of the median, so a release restart (many a day) neither blanks its 30 minutes nor
/// sends its page again: the births rate of each minute, and whether the page went and the median has not fallen since.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Median {
    pub minutes: BTreeMap<i64, f64>,
    pub told: bool,
}

/// The minute buckets and both episodes, handed look to look on the births reading.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Rise {
    buckets: BTreeMap<RiseKind, BTreeMap<i64, f64>>,
    episodes: BTreeMap<RiseKind, Episode>,
    /// The median's own minutes, apart from the rise's buckets: a restart restores these and no rise baseline.
    median: BTreeMap<i64, f64>,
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
                pages.push(RisePage { kind, minute: m, text: text(kind, value, mean, s, sample), unit: None });
            } else if !over && ep.emitted {
                ep.emitted = false;
            }
        }
        pages.extend(self.sustained(m, sample, s));
        pages
    }

    /// The median as it stands, `told` while its page is out and it has not fallen.
    pub fn median(&self) -> Median {
        Median { minutes: self.median.clone(), told: self.episodes.get(&RiseKind::Sustained).is_some_and(|e| e.emitted) }
    }

    /// Whether every kept minute still inside the window is here (false right after a restart).
    pub fn holds(&self, kept: &Median) -> bool {
        let newest = kept.minutes.keys().chain(self.median.keys()).max().copied().unwrap_or_default();
        kept.minutes.range(newest - SUSTAINED_MIN + 1..).all(|(m, _)| self.median.contains_key(m))
    }

    /// Take back what a process before this one kept. A minute has one reading, its first: a kept one stands over
    /// what this process read in it before the file was taken.
    pub fn restore(&mut self, kept: &Median) {
        self.median.extend(kept.minutes.iter().map(|(&m, &v)| (m, v)));
        if kept.told {
            self.episodes.entry(RiseKind::Sustained).or_default().emitted = true;
        }
    }

    /// One page when the median of the last [`SUSTAINED_MIN`] minutes goes over the bar, and none again until it
    /// is back at or under it.
    fn sustained(&mut self, m: i64, sample: &MinuteSample, s: &RiseSettings) -> Option<RisePage> {
        if s.sustained_bar <= 0.0 {
            return None;
        }
        if let Some(v) = sample.births_per_s.filter(|v| v.is_finite() && *v >= 0.0) {
            self.median.entry(m).or_insert(v);
        }
        self.median.retain(|&b, _| b > m - SUSTAINED_MIN);
        let mut read: Vec<f64> = self.median.values().copied().collect();
        if read.len() < SUSTAINED_READ {
            return None;
        }
        read.sort_by(f64::total_cmp);
        let median = read[read.len() / 2];
        let ep = self.episodes.entry(RiseKind::Sustained).or_default();
        if median <= s.sustained_bar {
            ep.emitted = false;
            return None;
        }
        if std::mem::replace(&mut ep.emitted, true) {
            return None;
        }
        let top = sample.births_parents.first();
        let unit = top.and_then(|(who, _)| who.rsplit_once(" in ")).map(|(_, unit)| unit.to_owned());
        let who = top.map_or_else(|| "UNKNOWN (no slice named one this minute)".to_owned(), |(who, n)| format!("{who} ({n} births)"));
        let text = format!(
            "task births median {median:.0}/s (threads incl.) over the last {SUSTAINED_MIN} minutes, bar {:.0}/s, whatever load5 reads; top spawner now: {who}",
            s.sustained_bar
        );
        Some(RisePage { kind: RiseKind::Sustained, minute: m, text, unit })
    }
}

fn text(kind: RiseKind, value: f64, mean: f64, s: &RiseSettings, sample: &MinuteSample) -> String {
    let run = format!("over {}x the trailing {}-minute mean for {} minute(s)", fmt_g(s.x), s.trailing_min, s.minutes);
    match kind {
        // Worded by `sustained`, which has the median.
        RiseKind::Sustained => String::new(),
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
