//! Incremental landing-speed samples folded inside `heads::CachedHeads` for `land-watch`:
//! ask-to-main minutes (last 30 landings vs 7 days), behind-round minutes (last 10 rounds vs 7 days),
//! first-red-to-out minutes (last 10 take-outs vs 7 days), and engine version transitions (`begins, built from <sha>`).

use crate::behind;
use crate::kinds::Because;
use crate::log::{Entry, Event};
use crate::watch;
use std::collections::VecDeque;

/// Baseline window for landing-speed regressions: seven days.
pub const WEEK_MS: u64 = 7 * 86_400_000;
/// Recent window for ask-to-main (middle and nine of ten).
pub const LAND_WINDOW: usize = 30;
/// Recent window for completed behind rounds.
pub const ROUND_WINDOW: usize = 10;
/// Recent window for first-red-to-out episodes.
pub const OUT_WINDOW: usize = 10;

/// Retention horizon slightly beyond 7 days so boundary comparisons never lose samples while staying O(7d) bounded.
const PRUNE_MS: u64 = 8 * 86_400_000;
const VERSIONS_CAP: usize = 256;
const BUILT_FROM: &str = "begins, built from ";

/// Bounded snapshot of one project's 7-day speed samples and engine version transitions.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SpeedSamples {
    /// `(landed_at_ms, took_min)` for asked landings (`undoes.is_none()`).
    pub ask_to_main: Vec<(u64, f64)>,
    /// `(ended_at_ms, round_min, round_core_s)` for completed behind rounds (`ended.answered > 0`). `round_core_s` is
    /// the work the round cost, read from the round's end beat (`in N core s`); 0 when the beat did not say it.
    pub rounds: Vec<(u64, f64, u64)>,
    /// `(taken_out_at_ms, red_to_out_min)` for test-triggered take-outs (`Because::Test`).
    pub red_to_out: Vec<(u64, f64)>,
    /// Deduplicated `(at_ms, version)` transitions from `begins, built from <version>` beats.
    pub versions: Vec<(u64, String)>,
}

impl SpeedSamples {
    /// Shortens 40-hex commit SHAs to 12 chars while keeping short labels (e.g. test tags) verbatim.
    fn short_ver(v: &str) -> String {
        if v.len() == 40 && v.bytes().all(|b| b.is_ascii_hexdigit()) {
            v[..12].to_owned()
        } else {
            v.to_owned()
        }
    }

    /// The engine version that ran before the slowdown and the version running since `since_ms`.
    pub fn version_before_and_since(&self, since_ms: u64, end_ms: u64, week_start_ms: u64) -> (String, String) {
        let cur = self.versions.iter().rfind(|(at, _)| *at <= end_ms);
        let Some((cur_at, cur_v)) = cur else {
            return ("unknown".to_owned(), "unknown".to_owned());
        };
        let at_since = self.versions.iter().rfind(|(at, _)| *at <= since_ms);
        let before_v = if let Some((_, s_v)) = at_since.filter(|(_, v)| v != cur_v) {
            s_v.as_str()
        } else if *cur_at > week_start_ms {
            self.versions
                .iter()
                .rfind(|(at, v)| *at < *cur_at && v != cur_v)
                .map_or(cur_v.as_str(), |(_, v)| v.as_str())
        } else {
            cur_v.as_str()
        };
        (Self::short_ver(before_v), Self::short_ver(cur_v))
    }
}

/// Compact incremental accumulator folded once per log entry inside `heads::CachedHeads`.
#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
pub(crate) struct SpeedState {
    ask_to_main: VecDeque<(u64, f64)>,
    rounds: VecDeque<(u64, f64, u64)>,
    red_to_out: VecDeque<(u64, f64)>,
    versions: Vec<(u64, String)>,
    /// `(round, at_ms)` of the last non-`still` beat of `behind`, used to measure consecutive round durations.
    prev_behind: Option<(u64, u64)>,
}

impl SpeedState {
    #[allow(clippy::cast_precision_loss, reason = "durations fit f64 milliseconds")]
    pub(crate) fn take(&mut self, entry: &Entry, asked_at_ms: Option<u64>, first_red_ms: Option<u64>) {
        let at_ms = entry.at_ms;
        match &entry.event {
            Event::Landed(l) if l.undoes.is_none() => {
                if let Some(asked) = asked_at_ms {
                    let min = at_ms.saturating_sub(asked) as f64 / 60_000.0;
                    self.ask_to_main.push_back((at_ms, min));
                    prune(&mut self.ask_to_main, at_ms, LAND_WINDOW, |s| s.0);
                }
            }
            Event::Beat { part, round, did, ended } => {
                if let Some(ver) = did.strip_prefix(BUILT_FROM).map(str::trim).filter(|v| !v.is_empty()) {
                    if self.versions.last().is_none_or(|(_, last)| last != ver) {
                        if self.versions.len() >= VERSIONS_CAP {
                            self.versions.remove(0);
                        }
                        self.versions.push((at_ms, ver.to_owned()));
                    }
                }
                if part == behind::PART {
                    if let Some(ended) = ended {
                        if ended.answered > 0 {
                            if let Some((prev_r, prev_ms)) = self.prev_behind {
                                if *round == prev_r.saturating_add(1) {
                                    let min = at_ms.saturating_sub(prev_ms) as f64 / 60_000.0;
                                    let core_s = did.split_once(" not answered in ")
                                        .and_then(|(_, rest)| rest.split_once(';'))
                                        .and_then(|(head, _)| head.strip_suffix(" core s"))
                                        .and_then(|n| n.trim().parse().ok())
                                        .unwrap_or(0);
                                    self.rounds.push_back((at_ms, min, core_s));
                                    prune(&mut self.rounds, at_ms, ROUND_WINDOW, |s| s.0);
                                }
                            }
                        }
                        self.prev_behind = Some((*round, at_ms));
                    } else if did.starts_with(watch::BEGINS) {
                        self.prev_behind = Some((0, at_ms));
                    } else if did.starts_with(behind::NO_ROUND) || did.starts_with(watch::OFF) || did.starts_with(behind::WAIT) {
                        self.prev_behind = None;
                    } else if !did.starts_with("still ") {
                        self.prev_behind = Some((*round, at_ms));
                    }
                }
            }
            Event::TakenOut { because: Because::Test(_), .. } => {
                if let Some(first_red) = first_red_ms {
                    let min = at_ms.saturating_sub(first_red) as f64 / 60_000.0;
                    self.red_to_out.push_back((at_ms, min));
                    prune(&mut self.red_to_out, at_ms, OUT_WINDOW, |s| s.0);
                }
            }
            _ => {}
        }
    }

    pub(crate) fn snapshot(&self) -> SpeedSamples {
        SpeedSamples {
            ask_to_main: self.ask_to_main.iter().copied().collect(),
            rounds: self.rounds.iter().copied().collect(),
            red_to_out: self.red_to_out.iter().copied().collect(),
            versions: self.versions.clone(),
        }
    }

    pub(crate) fn approx_bytes(&self) -> u64 {
        (std::mem::size_of::<Self>()
            + self.ask_to_main.capacity() * std::mem::size_of::<(u64, f64)>()
            + self.rounds.capacity() * std::mem::size_of::<(u64, f64, u64)>()
            + self.red_to_out.capacity() * std::mem::size_of::<(u64, f64)>()
            + self.versions.capacity() * std::mem::size_of::<(u64, String)>()
            + self.versions.iter().map(|(_, v)| v.capacity()).sum::<usize>()) as u64
    }
}

fn prune<T>(samples: &mut VecDeque<T>, now_ms: u64, keep_min: usize, at: fn(&T) -> u64) {
    while samples.len() > keep_min && samples.front().is_some_and(|s| now_ms.saturating_sub(at(s)) > PRUNE_MS) {
        samples.pop_front();
    }
}
