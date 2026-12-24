//! Duty 5 (`fleetd-bones`) slice C3: the moves of main, pushes and receipts.

use crate::clock::{Body, Ctx, Input, Mount, Outcome};
use crate::kernel::secs;
use crate::work_passes::clock_day_hm;
use crate::Bones;
use fleetd_infra::json::{decode, py_eq_int, py_float};
use fleetd_infra::time::UtcTimestamp;
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[derive(Clone)]
pub struct Checkout {
    pub repo: PathBuf,
    pub trunk_ref: String,
    /// The commit whose code runs: this release's own sha, else `trunk_ref`.
    pub present_ref: String,
    /// `<repo state>/.state/trunk-keeper`: one `<sha12>-<at>.log` per judge pass.
    pub keeper_logs: PathBuf,
    /// `<repo state>/.state/landfast/lands.jsonl`: one row per land, its `cost`.
    pub land_ledger: PathBuf,
    /// git in `repo` under `bones.read_timeout_s`: the answer (exit code, stdout, stderr), or why it could not run.
    pub git: GitRun,
}

#[derive(Clone, Debug)]
pub struct GitAnswer {
    pub code: i32,
    pub out: String,
    pub err: String,
}

/// git in a repo: its answer, or why it could not run at all.
pub type GitRun = Arc<dyn Fn(&[&str]) -> Result<GitAnswer, String> + Send + Sync>;

/// The measured checkout read at each call: Err says why it has not resolved (yet).
pub type Measured = Arc<dyn Fn() -> Result<Checkout, String> + Send + Sync>;

const DAY_S: f64 = 86_400.0;

fn valid_timestamp(v: f64) -> bool { v.is_finite() && v > 0.0 }

fn is_hex_str(s: &str, min_len: usize, max_len: usize) -> bool {
    (min_len..=max_len).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

pub(crate) fn is_sha40(s: &str) -> bool { is_hex_str(s, 40, 40) }
pub(crate) fn is_sha64(s: &str) -> bool { is_hex_str(s, 64, 64) }

fn flag_f64(args: &[String], name: &str, default: f64) -> f64 {
    args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).and_then(|s| s.parse::<f64>().ok()).unwrap_or(default)
}

fn format_compact_f64(v: f64) -> String {
    if (v - v.round()).abs() < 1e-9 { format!("{}", v.round() as i64) } else { format!("{v}") }
}

/// Extract `(?:into |branch ')((?:wt|lane)/[A-Za-z0-9._/-]+)` from a commit subject.
pub fn lane_in(subject: &str) -> Option<String> {
    for prefix in ["into ", "branch '"] {
        let mut rest = subject;
        while let Some(pos) = rest.find(prefix) {
            let after = &rest[pos + prefix.len()..];
            if after.starts_with("wt/") || after.starts_with("lane/") {
                let end = after.bytes().take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'/' | b'-')).count();
                if end > 3 { return Some(after[..end].to_string()); }
            }
            rest = &rest[pos + prefix.len()..];
        }
    }
    None
}

pub fn pct(xs: &[f64], q: f64) -> Option<f64> {
    if xs.is_empty() { return None; }
    let mut s = xs.to_vec();
    s.sort_by(f64::total_cmp);
    let idx = ((s.len() - 1) as f64 * q).round() as usize;
    s.get(idx.min(s.len() - 1)).copied()
}

pub fn median(xs: &[f64]) -> Option<f64> {
    if xs.is_empty() { return None; }
    let mut s = xs.to_vec();
    s.sort_by(f64::total_cmp);
    let n = s.len();
    Some(if n % 2 == 1 { s[n / 2] } else { (s[n / 2 - 1] + s[n / 2]) / 2.0 })
}

/// One move of main.
#[derive(Clone, Debug, PartialEq)]
pub struct LandRow { pub at: f64, pub new: String }

#[derive(Clone, Debug, PartialEq)]
pub struct ReleaseFlip { pub commit: String, pub at: f64, pub last: f64, pub action: Option<String> }

#[derive(Clone, Debug, Default, PartialEq)]
pub struct LandsState {
    pub lands: Vec<LandRow>, pub seen: BTreeMap<String, f64>, pub flip: Option<ReleaseFlip>,
    /// When each commit came to `arrived_ref`.
    pub arrived: BTreeMap<String, f64>, pub arrived_ref: Option<String>,
}

pub enum LandEvent {
    ReleaseFlipped { commit: String, at: f64, action: Option<String> },
    /// `commits`: what the move brought beside `new`.
    Pushed { key: String, at: f64, observed_at: f64, new: String, ref_name: Option<String>, commits: Vec<String> },
}

pub fn lands_apply(state: &mut LandsState, ev: LandEvent) -> bool {
    match ev {
        LandEvent::ReleaseFlipped { commit, at, action } => {
            if state.flip.as_ref().is_some_and(|f| at < f.last) { return false; }
            let first_at = state.flip.as_ref().filter(|p| p.commit == commit).map_or(at, |p| p.at);
            state.flip = Some(ReleaseFlip { commit, at: first_at, last: at, action });
            true
        }
        LandEvent::Pushed { key, at, observed_at, new, ref_name, commits } => {
            if state.seen.contains_key(&key) { return false; }
            state.seen.insert(key, at);
            state.lands.push(LandRow { at, new: new.clone() });
            if ref_name != state.arrived_ref { state.arrived.clear(); state.arrived_ref = ref_name; }
            state.arrived.extend(commits.into_iter().chain([new]).map(|sha| (sha, at)));
            if valid_timestamp(at) {
                let cut = at.min(observed_at) - 30.0 * DAY_S;
                state.lands.retain(|r| r.at >= cut);
                state.seen.retain(|_, v| *v >= cut);
                state.arrived.retain(|_, v| *v >= cut);
            }
            true
        }
    }
}

pub const PUSH_CLOCK_WRITER: &str = "goal-steps";

#[derive(Clone, Debug)]
pub struct PushRecord {
    pub id: String, pub first: f64, pub at: f64, pub kind: Option<String>, pub source: Option<String>,
    pub ref_id: Option<String>, pub title: Option<String>, pub why: Option<String>, pub rule: Option<String>,
    pub phase: Option<String>, pub accepted: Option<bool>,
}

#[derive(Clone, Debug, Default)]
pub struct PushesState {
    pub pushes: BTreeMap<String, PushRecord>, pub verdicts: BTreeMap<String, Vec<f64>>,
}

/// Whether the task or goal row `id` was written by anyone but the clock (`PUSH_CLOCK_WRITER`) between two instants, from
/// duty 8's record: `(id, since, until)`. None: no such row, or its history did not read (UNKNOWN, never "not acted").
pub type RowActed = std::sync::Arc<dyn Fn(&str, f64, f64) -> Option<bool> + Send + Sync>;

pub fn apply_push_line(state: &mut PushesState, line: &str, now: f64, horizon_s: f64) -> bool {
    let Ok(row) = decode::<Value>(line.as_bytes()) else { return false };
    let Some(obj) = row.as_object() else { return false };
    // pushes.py push_decoder: `row.get("v") != 1` and `float(row["at"])`, Python's equality and float().
    if !py_eq_int(obj.get("v"), 1) { return false; }
    let (Some(id), Some(at)) = (
        obj.get("id").and_then(Value::as_str).filter(|s| !s.is_empty()),
        py_float(obj.get("at")).filter(|t| t.is_finite()),
    ) else { return false };
    if at < now - horizon_s { return false; }
    let phase = obj.get("phase").and_then(Value::as_str).map(str::to_owned);
    if let Some(existing) = state.pushes.get(id) {
        if phase.as_deref() == Some("intent") && matches!(existing.phase.as_deref(), Some("outcome" | "suppressed")) { return false; }
    }
    let first = state.pushes.get(id).map_or(at, |p| p.first.min(at));
    let str_f = |k: &str| obj.get(k).and_then(Value::as_str).map(str::to_owned);
    state.pushes.insert(id.to_string(), PushRecord {
        id: id.to_string(), first, at, kind: str_f("kind"), source: str_f("source"), ref_id: str_f("ref"),
        title: str_f("title"), why: str_f("why"), rule: str_f("rule"), phase, accepted: obj.get("accepted").and_then(Value::as_bool),
    });
    if state.pushes.len() > 5000 { let cut = at - horizon_s; state.pushes.retain(|_, p| p.at >= cut); }
    true
}

pub fn apply_card_line(state: &mut PushesState, line: &str, now: f64, horizon_s: f64) -> bool {
    if !line.contains("\"verdict\"") { return false; }
    let Ok(row) = decode::<Value>(line.as_bytes()) else { return false };
    let (Some(id), Some(verdict)) = (
        row.get("id").and_then(Value::as_str).filter(|s| !s.is_empty()),
        row.get("verdict").and_then(Value::as_object),
    ) else { return false };
    let at = match verdict.get("ts") {
        Some(Value::Number(n)) => n.as_f64(),
        Some(Value::String(s)) => UtcTimestamp::parse_iso_utc(s).map(UtcTimestamp::as_unix_f64),
        _ => None,
    };
    let Some(ts) = at.filter(|&ts| ts >= now - horizon_s) else { return false };
    state.verdicts.entry(id.to_string()).or_default().push(ts);
    true
}

/// Whether a push was acted on within `within_s`: a decision by a verdict on one of its cards, a row's push by a write to
/// that row. None (UNKNOWN) for a push nothing joins.
pub fn push_acted(state: &PushesState, row_acted: &RowActed, push: &PushRecord, within_s: f64) -> Option<bool> {
    let ref_str = push.ref_id.as_deref().filter(|r| !r.is_empty())?;
    let (since, until) = (push.first, push.first + within_s);
    if push.kind.as_deref() == Some("decision") {
        let mut verdicts = ref_str.split(',').filter_map(|cid| state.verdicts.get(cid)).flatten();
        return Some(verdicts.any(|&t| t >= since && t <= until));
    }
    if !ref_str.contains('/') { return None; }
    row_acted(ref_str, since, until)
}

fn push_status(p: &PushRecord) -> &'static str {
    match p.phase.as_deref() {
        Some("suppressed") => "held",
        Some("intent") => "no outcome",
        _ => if p.accepted == Some(true) { "sent" } else { "unsent" },
    }
}

pub fn query_pushes(state: &PushesState, row_acted: &RowActed, args: &[String], now: f64, default_window_h: f64, default_within_h: f64) -> Vec<String> {
    let (hours, within_h, list_all) = (flag_f64(args, "--hours", default_window_h), flag_f64(args, "--within", default_within_h), args.iter().any(|a| a == "--list"));
    let since = now - hours * 3600.0;
    let mut rows: Vec<&PushRecord> = state.pushes.values().filter(|p| p.first >= since).collect();
    rows.sort_by(|a, b| b.first.total_cmp(&a.first));
    if rows.is_empty() {
        return vec![format!(
            "owner pushes, last {}h: none recorded (the record starts when owner notifications first write it; before that, see the review in the journal)",
            format_compact_f64(hours)
        )];
    }
    let mut by: BTreeMap<(String, String), (usize, [usize; 6])> = BTreeMap::new();
    for (idx, p) in rows.iter().enumerate() {
        let key = (p.kind.clone().unwrap_or_else(|| "?".into()), p.source.clone().unwrap_or_else(|| "?".into()));
        let c = &mut by.entry(key).or_insert((idx, [0; 6])).1;
        match push_status(p) { "sent" => c[0] += 1, "unsent" => c[1] += 1, "held" => c[2] += 1, _ => c[3] += 1 }
        if let Some(a) = push_acted(state, row_acted, p, within_h * 3600.0) { c[5] += 1; if a { c[4] += 1; } }
    }
    let sum_col = |i: usize| -> usize { by.values().map(|(_, c)| c[i]).sum() };
    let (sent, unsent, held, no_out) = (sum_col(0), sum_col(1), sum_col(2), sum_col(3));
    let no_out_tail = if no_out > 0 { format!(", {no_out} with no outcome row") } else { String::new() };
    let mut out = vec![
        format!("owner pushes, last {}h: {} recorded; {sent} reached the phone, {unsent} no transport took, {held} held for the digest{no_out_tail}", format_compact_f64(hours), rows.len()),
        format!("  {:<10} {:<22} {:>5} {:>7} {:>5}  {}", "kind", "source", "sent", "unsent", "held", format!("acted on within {}h", format_compact_f64(within_h))),
    ];
    let mut grouped: Vec<_> = by.into_iter().collect();
    grouped.sort_by(|a, b| (b.1 .1[0] + b.1 .1[1] + b.1 .1[2]).cmp(&(a.1 .1[0] + a.1 .1[1] + a.1 .1[2])).then_with(|| a.1 .0.cmp(&b.1 .0)));
    for ((kind, source), (_, c)) in grouped {
        let src_clip: String = source.chars().take(22).collect();
        let act_col = if c[5] > 0 { format!("{} of {}", c[4], c[5]) } else { "UNKNOWN".into() };
        out.push(format!("  {:<10} {:<22} {:>5} {:>7} {:>5}  {act_col}", kind, src_clip, c[0], c[1], c[2]));
    }
    let shown: Vec<&PushRecord> = if list_all { rows } else { rows.into_iter().filter(|p| push_status(p) == "held").collect() };
    if !shown.is_empty() {
        out.push(if list_all { "every push, newest first:" } else { "held for the digest, newest first:" }.into());
        for p in shown.into_iter().take(80) {
            let act_tag = match push_acted(state, row_acted, p, within_h * 3600.0) { Some(true) => "  acted", Some(false) => "  not acted", None => "" };
            let ref_tag = p.ref_id.as_deref().filter(|r| !r.is_empty())
                .map_or(String::new(), |r| format!("  [{}]", r.chars().take(40).collect::<String>()));
            let src: String = p.source.as_deref().unwrap_or("?").chars().take(16).collect();
            let title: String = p.title.as_deref().unwrap_or("").chars().take(70).collect();
            out.push(format!("  {} {:<6} {:<9} {:<16} {title}{ref_tag}{act_tag}", clock_day_hm(Some(p.first)), push_status(p), p.kind.as_deref().unwrap_or("None"), src));
        }
    }
    out
}

/// `kept_h` is the review window the start read: the fold drops what is older, so a wider one waits for the next start.
pub struct PushesProjection { pub state: PushesState, pub row_acted: RowActed, pub kept_h: f64, pub live: crate::settings::Live }

/// The review window and the act-attribution window in hours (`notify.review_window_h` 168, `notify.acted_within_h` 24).
pub fn review_windows(s: &crate::settings::Settings) -> (f64, f64) {
    let num = |key: &str, default: f64| s.raw(key).and_then(Value::as_f64).unwrap_or(default);
    (num("notify.review_window_h", 168.0), num("notify.acted_within_h", 24.0))
}

impl Body for PushesProjection {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        let (now, horizon_s, mut changed) = (secs(ctx.now), self.kept_h * 3600.0 + DAY_S, false);
        for (_, delta) in &ctx.deltas {
            for raw in delta.bytes.split(|b| *b == b'\n') {
                if let Ok(line) = std::str::from_utf8(raw) {
                    if apply_push_line(&mut self.state, line, now, horizon_s) || apply_card_line(&mut self.state, line, now, horizon_s) {
                        changed = true;
                    }
                }
            }
        }
        if changed { Outcome::Changed } else { Outcome::Unchanged }
    }

    fn query(&self, args: &[String]) -> Option<Vec<String>> {
        let (window_h, within_h) = review_windows(&self.live.now());
        Some(query_pushes(&self.state, &self.row_acted, args, secs(std::time::SystemTime::now()), window_h.min(self.kept_h), within_h))
    }
}

pub fn mount_pushes(bones: &Bones, owner_pushes: &Path, owner_decisions: &Path, row_acted: RowActed) -> Result<(), String> {
    let inputs = vec![Input::Ledger(owner_pushes.to_path_buf()), Input::Ledger(owner_decisions.to_path_buf())];
    let doc = "what reached the owner's phone, what was held for his digest, and whether it was acted on [--hours N] [--within H] [--list]".to_string();
    let body = Box::new(PushesProjection { state: PushesState::default(), row_acted, kept_h: review_windows(bones.settings()).0, live: bones.live() });
    bones.project("pushes", 5, Mount { inputs, due_in: None, at_start: true, doc, body })
}

pub mod receipts;
pub use receipts::*;
