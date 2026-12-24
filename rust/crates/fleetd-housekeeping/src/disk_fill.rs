//! What fills a disk, measured, so the trash reap's alarm bar is the room the disk's own fill needs, not a percent.
//!
//! THE READING. Each trash-reap pass the gc loop runs appends one sample (when, available bytes, size) of the filesystem
//! holding each trash root to `disk-fill.json` in the trash reap's record dir (`trash.manifest_dir`, beside its pass
//! manifests; default `<global>/.state/trash-reap/`), keyed by the root, keeping the samples inside
//! `disk.fill.window_h` (at most `disk.fill.max_samples`). Over the kept span:
//! - filled: the sum of every drop in available bytes between two samples in a row. A rise (something freed it) is not
//!   subtracted: the reading is what the writers wrote, the rate the disk fills at when nothing is reaped.
//! - burst: the largest single drop, the biggest write the disk took between two passes.
//! - rate: filled over the span, per hour. A span under `disk.fill.min_span_h` is UNMEASURED.
//!
//! THE BAR. need = max(rate x `disk.fill.runway_h`, burst): free space must absorb that many hours of the measured
//! fill, and never less than the biggest burst seen. An unmeasured fill (no history, a span too short, a state that will
//! not read or write) falls back to the percent, said so in the report, so a fresh host is never judged blind.

use std::path::Path;

use serde_json::{json, Map, Value};

use crate::settings::Settings;

/// The history file, in the trash reap's record dir beside its pass manifests (`crate::gc_trash::manifest_dir`).
pub const STATE_NAME: &str = "disk-fill.json";
pub const HOUR: f64 = 3600.0;

/// One filesystem's measured fill over the kept span.
#[derive(Clone, Debug, PartialEq)]
pub struct Fill {
    pub span_s: f64,
    pub filled: u64,
    pub burst: u64,
    pub samples: usize,
}

impl Fill {
    /// Bytes per hour the writers filled at over the span.
    pub fn rate_per_h(&self) -> f64 {
        if self.span_s > 0.0 { self.filled as f64 / (self.span_s / HOUR) } else { 0.0 }
    }

    /// The free bytes the disk needs: `runway_h` hours of the measured rate, never less than the largest burst.
    pub fn need(&self, runway_h: f64) -> u64 {
        let by_rate = (self.rate_per_h() * runway_h.max(0.0)).ceil();
        let by_rate = if by_rate.is_finite() && by_rate < u64::MAX as f64 { by_rate as u64 } else { u64::MAX };
        by_rate.max(self.burst)
    }

    pub fn json(&self, runway_h: f64) -> Value {
        json!({"span_s": self.span_s, "filled": self.filled, "rate_per_h": self.rate_per_h(), "burst": self.burst,
               "samples": self.samples, "runway_h": runway_h, "need": self.need(runway_h)})
    }
}

/// The fill over `samples` ((at, avail) oldest first), or None when the span is under `min_span_s`.
pub fn measure(samples: &[(f64, u64)], min_span_s: f64) -> Option<Fill> {
    let (first, last) = (samples.first()?, samples.last()?);
    let span_s = last.0 - first.0;
    if samples.len() < 2 || span_s.is_nan() || span_s < min_span_s.max(f64::MIN_POSITIVE) {
        return None;
    }
    let (mut filled, mut burst) = (0u64, 0u64);
    for pair in samples.windows(2) {
        let drop = pair[0].1.saturating_sub(pair[1].1);
        filled = filled.saturating_add(drop);
        burst = burst.max(drop);
    }
    Some(Fill { span_s, filled, burst, samples: samples.len() })
}

fn read_state(path: &Path) -> Result<Map<String, Value>, String> {
    match fleetd_infra::fs::read_regular(path) {
        Ok(bytes) => serde_json::from_slice::<Value>(&bytes).ok().and_then(|v| v.as_object().cloned())
            .ok_or_else(|| format!("{} is not a JSON object", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Map::new()),
        Err(e) => Err(format!("{} unreadable ({})", path.display(), crate::py_exc_name(&e))),
    }
}

fn samples_of(state: &Map<String, Value>, key: &str, total: u64) -> Vec<(f64, u64)> {
    // A sample of another size is another filesystem (a remount, a resize): it never measures this one.
    state.get(key).and_then(Value::as_array).map(|rows| rows.iter().filter_map(|r| {
        let r = r.as_array()?;
        let (at, avail, size) = (r.first()?.as_f64()?, r.get(1)?.as_u64()?, r.get(2)?.as_u64()?);
        (at.is_finite() && size == total).then_some((at, avail))
    }).collect()).unwrap_or_default()
}

/// Append this pass's sample of the filesystem under `key` to the history at `state` and measure the kept span.
/// -> (the fill, or None when unmeasured; why it is unmeasured, or the write that failed).
pub fn record(settings: &Settings, state: &Path, key: &str, now: f64, avail: u64, total: u64) -> (Option<Fill>, Option<String>) {
    let window_s = settings.number("disk.fill.window_h") * HOUR;
    let min_span_s = settings.number("disk.fill.min_span_h") * HOUR;
    let max_samples = usize::try_from(settings.int("disk.fill.max_samples")).unwrap_or(2).max(2);
    let mut doc = match read_state(state) {
        Ok(doc) => doc,
        Err(e) => return (None, Some(format!("the fill history {e}"))),
    };
    let mut kept: Vec<(f64, u64)> = samples_of(&doc, key, total).into_iter().filter(|(at, _)| *at < now && now - at <= window_s).collect();
    kept.sort_by(|a, b| a.0.total_cmp(&b.0));
    kept.push((now, avail));
    if kept.len() > max_samples {
        kept.drain(..kept.len() - max_samples);
    }
    doc.insert(key.to_string(), Value::Array(kept.iter().map(|(at, av)| json!([at, av, total])).collect()));
    let written = state.parent().map_or(Ok(()), std::fs::create_dir_all).map_err(|e| crate::py_exc_name(&e)).and_then(|()| {
        fleetd_infra::fs::replace_atomic(state, Value::Object(doc).to_string().as_bytes(), fleetd_infra::fs::ReplaceOptions { mode: 0o600 })
            .map_err(|e| format!("{e:?}"))
    });
    let fill = measure(&kept, min_span_s);
    let why = match (&fill, written) {
        (_, Err(e)) => Some(format!("the fill history {} cannot be written ({e})", state.display())),
        (None, Ok(())) => Some(format!("{} sample(s) over {:.2} h, under disk.fill.min_span_h {}", kept.len(),
                                       (kept.last().map_or(0.0, |l| l.0) - kept[0].0) / HOUR, settings.number("disk.fill.min_span_h"))),
        (Some(_), Ok(())) => None,
    };
    (fill, why)
}

