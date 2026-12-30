
pub mod acceptq;
pub mod births;
pub mod deadlines;
pub mod framecard;
pub mod hook_bar;
pub mod hub;
pub mod layers;
pub mod look;
pub mod needs;
pub mod rise;
pub mod runway;
pub mod stall;
pub mod toolcall;
pub mod view;
pub mod wake;
pub mod watch;
pub use hook_bar::*;
pub use needs::*;
pub use watch::*;

use fleetd_infra::time::ago_words;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

// -- Shared stack types & helpers -----------------------------------------------------------------------------------

/// The stack, bottom up: each layer rests on every one below it, and the lowest broken one below `work` holds spawns
/// that do not name it (`stack.hold_spawns`). Maslow hierarchy: `hub`, `fab`, `land`, `live`, `routes`, `tokens`,
/// `comms`, `memory`, `esteem`, `work` (craft: project and feature work).
pub const LAYERS: [(&str, &str); 10] = [
    ("hub", "hub env"),
    ("fab", "fab"),
    ("land", "land"),
    ("live", "release live"),
    ("routes", "old code unreachable"),
    ("tokens", "tokens: creds, account switching, account pools"),
    ("comms", "comms: a2a answered, beacons armed"),
    ("memory", "memory: compaction carry and handoff"),
    ("esteem", "esteem: trusted claims"),
    ("work", "work: craft, project and feature work"),
];

/// A layer's place in [`LAYERS`], 0 for `hub`, or None for a name the stack does not hold.
pub fn layer_index(name: &str) -> Option<usize> {
    LAYERS.iter().position(|(n, _)| *n == name)
}

/// The lowest broken layer below `work`, in [`LAYERS`] order whatever order `rows` hold.
/// `work` never holds a spawn: it is what the spawns are.
pub fn lowest_broken(rows: &[LayerRow]) -> Option<&LayerRow> {
    rows.iter()
        .filter(|r| r.layer != "work" && r.state == LayerState::Broken)
        .filter_map(|r| layer_index(&r.layer).map(|i| (i, r)))
        .min_by_key(|(i, _)| *i)
        .map(|(_, r)| r)
}

/// The stack read a spawn's hold reads (`stack.current`): `{lowest}`, the lowest broken layer with its owner of
/// record and items, or null for none, with `at` and `max_age_s` freshness bounds.
pub fn stack_read(rows: &[LayerRow], at: f64, max_age_s: f64) -> Value {
    let lowest = lowest_broken(rows).map(|r| {
        serde_json::json!({
            "layer": r.layer,
            "title": r.title,
            "state": r.state.as_str(),
            "owner": r.owner,
            "read_at": r.read_at,
            "items": r.items,
        })
    });
    serde_json::json!({ "lowest": lowest, "at": at, "max_age_s": max_age_s })
}

pub const PANE_BAR: &str = "each pane slice at its box_weight.pane_slices weight";
pub const TOOL_BAR: &str = "each tool call scope at its box_weight.tool_memory_high_mb and box_weight.tool_io_weight line";
pub const P99_MIN_SAMPLES: usize = 100;
pub const RESIDENTS_RING_MAX: usize = 512;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LayerState { Ok, Amber, Broken, Unmeasured }

impl LayerState {
    pub fn as_str(self) -> &'static str {
        match self {
            LayerState::Ok => "ok",
            LayerState::Amber => "amber",
            LayerState::Broken => "broken",
            LayerState::Unmeasured => "unmeasured",
        }
    }
}

/// One item of a layer. `reading` is what a person reads (the page, the quality card, the release board), so it names a
/// record by what it is, never by its path; `source` is where a reader digs: the files and commands it was read from
/// (a state path, a repo, a git command), printed on its own line under the item, empty when the reading names none.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StackItem {
    pub item: String,
    pub state: LayerState,
    pub reading: String,
    pub bar: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owes: Option<(String, i64, String)>,
}

impl StackItem {
    pub fn new(item: impl Into<String>, state: LayerState, reading: impl Into<String>, bar: impl Into<String>) -> Self {
        Self { item: item.into(), state, reading: reading.into(), bar: bar.into(), source: String::new(), owes: None }
    }

    /// The same item, read from `source` (kept out of the reading).
    pub fn from_source(mut self, source: impl Into<String>) -> Self {
        self.source = source.into();
        self
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LayerRow {
    pub layer: String,
    pub title: String,
    pub state: LayerState,
    pub items: Vec<StackItem>,
    pub read_at: Option<i64>,
    /// The seat answerable for the layer (its `stack.<layer>.owner` setting); empty where none is set.
    pub owner: String,
}

/// A layer's own state from its items: broken beats amber (a leg over a soft bar, not a breach: the layer holds no
/// spawns and wakes nobody), amber beats unmeasured, else ok.
pub fn layer_state(items: &[StackItem]) -> LayerState {
    if items.iter().any(|i| i.state == LayerState::Broken) { LayerState::Broken }
    else if items.iter().any(|i| i.state == LayerState::Amber) { LayerState::Amber }
    else if items.iter().any(|i| i.state == LayerState::Unmeasured) { LayerState::Unmeasured }
    else { LayerState::Ok }
}

/// A layer's legs in `state` and how many legs it has: `1 of 33 legs, console page weight`, each by its item name.
pub fn legs_phrase(row: &LayerRow, state: LayerState) -> String {
    let named: Vec<&str> = row.items.iter().filter(|i| i.state == state).map(|i| i.item.as_str()).collect();
    let legs = if row.items.len() == 1 { "leg" } else { "legs" };
    let unread = if state == LayerState::Unmeasured { " unread" } else { "" };
    format!("{} of {} {legs}{unread}, {}", named.len(), row.items.len(), named.join(", "))
}

/// A layer's verdict as its line reads it: `OK`, `AMBER: 1 of 2 legs, ...`, `BROKEN: 1 of 33 legs, console page weight`, or
/// `UNMEASURED: 3 of 9 legs unread, fab capacity, ...`; an unmeasured layer names its unread legs, never "broken".
pub fn layer_verdict(row: &LayerRow) -> String {
    match row.state {
        LayerState::Ok => "OK".into(),
        state => format!("{}: {}", state.as_str().to_uppercase(), legs_phrase(row, state)),
    }
}

pub(crate) fn fmt_g(x: f64) -> String {
    if x.fract() == 0.0 && x.abs() < 1e15 { format!("{}", x as i64) } else { format!("{x}") }
}

pub fn broken_reading(row: &LayerRow, now: Option<f64>) -> String {
    let joined = row.items.iter().filter(|i| i.state == LayerState::Broken).map(|i| {
        if i.reading.starts_with(&i.item) { format!("{} (bar {})", i.reading, i.bar) }
        else { format!("{} {} (bar {})", i.item, i.reading, i.bar) }
    }).collect::<Vec<_>>().join("; ");
    match (row.read_at, now) {
        (Some(at), Some(n)) => format!("{joined} [read {} ago]", ago_words(n - at as f64)),
        _ => joined,
    }
}

pub fn lowest_phrase(lowest: Option<&LayerRow>, now: Option<f64>) -> Option<String> {
    lowest.map(|r| format!("lowest broken: {}: {}", r.layer, broken_reading(r, now)))
}


#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PropValue {
    Num(u64), Max, Unread,
    /// Controller not delegated (cgroup file absent): nothing to judge.
    Absent,
}

impl PropValue {
    pub fn show(&self) -> String {
        match self {
            PropValue::Num(v) => v.to_string(),
            PropValue::Max => "max".into(),
            PropValue::Unread => "unread".into(),
            PropValue::Absent => "-".into(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PropJudge { Ok, Off, Unknown }

impl PropJudge {
    pub fn as_str(self) -> &'static str {
        match self { PropJudge::Ok => "ok", PropJudge::Off => "off", PropJudge::Unknown => "unknown" }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JudgedProp { pub property: &'static str, pub want: Option<u64>, pub now: PropValue }

pub fn prop_file(property: &str) -> &'static str {
    match property { "CPUWeight" => "cpu.weight", "IOWeight" => "io.weight", "MemoryHigh" => "memory.high", _ => "unknown" }
}

pub fn boxweight_judge(want: Option<u64>, now: &PropValue) -> PropJudge {
    let Some(w) = want else { return PropJudge::Ok };
    match now {
        PropValue::Absent => PropJudge::Ok,
        PropValue::Unread => PropJudge::Unknown,
        PropValue::Num(v) if *v == w => PropJudge::Ok,
        PropValue::Num(_) | PropValue::Max => PropJudge::Off,
    }
}

pub fn boxweight_line_state(judged: &[JudgedProp]) -> PropJudge {
    let mut has_unknown = false;
    for j in judged {
        match boxweight_judge(j.want, &j.now) {
            PropJudge::Off => return PropJudge::Off,
            PropJudge::Unknown => has_unknown = true,
            PropJudge::Ok => {}
        }
    }
    if has_unknown { PropJudge::Unknown } else { PropJudge::Ok }
}

/// `[Property=value]` ONLY for properties that read and differ, never unread ones (`boxweight.off_assignments`).
pub fn boxweight_off_assignments(judged: &[JudgedProp]) -> Vec<String> {
    judged.iter().filter_map(|j| {
        let w = j.want?;
        (boxweight_judge(j.want, &j.now) == PropJudge::Off).then(|| format!("{}={w}", j.property))
    }).collect()
}

pub fn pane_judged(want: (u64, Option<u64>), now: (PropValue, PropValue, PropValue)) -> Vec<JudgedProp> {
    let ((weight, want_high), (cpu, io, high)) = (want, now);
    let cpu_val = match cpu { PropValue::Absent => PropValue::Unread, other => other };
    vec![
        JudgedProp { property: "CPUWeight", want: Some(weight), now: cpu_val },
        JudgedProp { property: "IOWeight", want: Some(weight), now: io },
        JudgedProp { property: "MemoryHigh", want: want_high, now: high },
    ]
}

pub fn tool_judged(want_high: Option<u64>, want_io: Option<u64>, high: PropValue, io: PropValue) -> Vec<JudgedProp> {
    vec![
        JudgedProp { property: "MemoryHigh", want: want_high, now: high },
        JudgedProp { property: "IOWeight", want: want_io, now: io },
    ]
}

pub fn tool_state(want_high: Option<u64>, want_io: Option<u64>, high: &PropValue, io: &PropValue) -> PropJudge {
    boxweight_line_state(&tool_judged(want_high, want_io, high.clone(), io.clone()))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PaneSliceReading {
    pub name: String, pub want: u64, pub cpu: PropValue, pub io: PropValue,
    pub memory_high: PropValue, pub want_high: Option<u64>,
}

pub(crate) fn judged_rows(name: &str, judged: &[JudgedProp], state: PropJudge) -> Vec<String> {
    judged.iter().filter(|j| boxweight_judge(j.want, &j.now) == state)
        .map(|j| format!("{name} {} {} (wants {})", prop_file(j.property), j.now.show(), j.want.map_or_else(|| "-".into(), |w| w.to_string())))
        .collect()
}

pub fn pane_slice_items(look_s: f64, read_at: f64, slices: &[PaneSliceReading], now: f64) -> Vec<StackItem> {
    if slices.is_empty() { return Vec::new(); }
    if now - read_at > 4.0 * look_s {
        return vec![StackItem::new("pane slice weight", LayerState::Unmeasured, format!("last read {} ago", ago_words(now - read_at)), PANE_BAR)];
    }
    let (mut off_rows, mut unk_rows) = (Vec::new(), Vec::new());
    for s in slices {
        let j = pane_judged((s.want, s.want_high), (s.cpu.clone(), s.io.clone(), s.memory_high.clone()));
        off_rows.extend(judged_rows(&s.name, &j, PropJudge::Off));
        unk_rows.extend(judged_rows(&s.name, &j, PropJudge::Unknown));
    }
    if !off_rows.is_empty() || !unk_rows.is_empty() {
        let state = if !off_rows.is_empty() { LayerState::Broken } else { LayerState::Unmeasured };
        off_rows.extend(unk_rows);
        return vec![StackItem::new(
            "pane slice weight", state,
            format!("{}: pane seats compete with the desktop at its weight and its page cache and memory are not held inside the slice; cure: remedy pane-weigh sets it at runtime", off_rows.join("; ")),
            PANE_BAR,
        )];
    }
    let ok_text = slices.iter().map(|s| {
        let io_part = match s.io { PropValue::Num(v) => format!(" io.weight {v}"), _ => String::new() };
        let high_part = match (&s.want_high, &s.memory_high) {
            (None, _) | (_, PropValue::Absent) => String::new(),
            (Some(_), high) => format!(" memory.high {}", high.show()),
        };
        format!("{} cpu.weight {}{io_part}{high_part}", s.name, s.cpu.show())
    }).collect::<Vec<_>>().join(", ");
    let io_unread = if slices.iter().all(|s| s.io == PropValue::Absent) {
        "; io.weight UNKNOWN: the user manager has no io controller delegated, so the io weight binds nothing here"
    } else { "" };
    vec![StackItem::new("pane slice weight", LayerState::Ok, format!("{ok_text}{io_unread}"), PANE_BAR)]
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolScopeReading { pub name: String, pub path: String, pub high: PropValue, pub io: PropValue }

fn tool_show(high: &PropValue, io: &PropValue) -> String { format!("memory.high {} io.weight {}", high.show(), io.show()) }

fn tool_want_show(want_high: Option<u64>, want_io: Option<u64>) -> String {
    let h = want_high.map_or_else(|| "-".into(), |v| v.to_string());
    let i = want_io.map_or_else(|| "-".into(), |v| v.to_string());
    format!("memory.high {h} io.weight {i}")
}

fn few(rows: &[String]) -> String {
    let head = rows.iter().take(5).cloned().collect::<Vec<_>>().join("; ");
    if rows.len() > 5 { format!("{head} and {} more", rows.len() - 5) } else { head }
}

pub fn tool_scope_items(look_s: f64, read_at: f64, want_high: Option<u64>, want_io: Option<u64>, scopes: &[ToolScopeReading], now: f64) -> Vec<StackItem> {
    if scopes.is_empty() { return Vec::new(); }
    if now - read_at > 4.0 * look_s {
        return vec![StackItem::new("tool scope line", LayerState::Unmeasured, format!("last read {} ago", ago_words(now - read_at)), TOOL_BAR)];
    }
    let want_str = tool_want_show(want_high, want_io);
    let (mut off_rows, mut unk_rows) = (Vec::new(), Vec::new());
    for s in scopes {
        match tool_state(want_high, want_io, &s.high, &s.io) {
            PropJudge::Off => off_rows.push(format!("{} {} (wants {want_str})", s.name, tool_show(&s.high, &s.io))),
            PropJudge::Unknown => unk_rows.push(format!("{} {} (wants {want_str})", s.name, tool_show(&s.high, &s.io))),
            PropJudge::Ok => {}
        }
    }
    if !off_rows.is_empty() {
        return vec![StackItem::new(
            "tool scope line", LayerState::Broken,
            format!("{}: a tool's reads evict every seat's file cache; cure: remedy tool-weigh sets it at runtime", few(&off_rows)),
            TOOL_BAR,
        )];
    }
    if !unk_rows.is_empty() {
        return vec![StackItem::new("tool scope line", LayerState::Unmeasured, format!("{}: the line does not read; re-read at the next look", few(&unk_rows)), TOOL_BAR)];
    }
    let suffix = if want_io.is_some() && scopes.iter().all(|s| s.io == PropValue::Absent) {
        "; io.weight unread: the user manager has no io controller delegated, so the io weight binds nothing here"
    } else { "" };
    vec![StackItem::new("tool scope line", LayerState::Ok, format!("{} tool scopes at {want_str}{suffix}", scopes.len()), TOOL_BAR)]
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WeighDecision { Ok, RetryUnknown(String), WriteOff(Vec<String>) }

pub fn evaluate_weigh(name: &str, judged: &[JudgedProp]) -> WeighDecision {
    match boxweight_line_state(judged) {
        PropJudge::Ok => WeighDecision::Ok,
        PropJudge::Unknown => WeighDecision::RetryUnknown(format!("{name}: {}, UNKNOWN, so nothing is written blind", unread_files(judged))),
        PropJudge::Off => WeighDecision::WriteOff(boxweight_off_assignments(judged)),
    }
}

pub(crate) fn unread_files(judged: &[JudgedProp]) -> String {
    let files: Vec<&str> = judged.iter().filter(|j| boxweight_judge(j.want, &j.now) == PropJudge::Unknown).map(|j| prop_file(j.property)).collect();
    format!("{} {} not read", files.join(" and "), if files.len() > 1 { "do" } else { "does" })
}

// -- Stack math: p99, both_fronts, named_layers, fab ----------------------------------

pub fn p99(samples: &[f64]) -> Option<f64> {
    if samples.is_empty() { return None; }
    let mut ranked = samples.to_vec();
    ranked.sort_by(f64::total_cmp);
    let idx = ((ranked.len() as f64 * 0.99 + 0.999) as usize).saturating_sub(1);
    ranked.get(idx.min(ranked.len() - 1)).copied()
}

pub fn upper_p99(hist: &BTreeMap<u64, f64>, count: u64, bin_ms: u64) -> Option<u64> {
    let (rank, mut total) = ((count as f64 * 0.99).ceil(), 0.0);
    for (&index, &n) in hist {
        total += n;
        if total >= rank - 1e-9 { return Some(index * bin_ms); }
    }
    None
}

#[derive(Clone, Debug, Default)]
pub struct HistGroup { pub count: u64, pub hist: BTreeMap<u64, f64>, pub p99_ms: Option<u64>, pub p99_censored: bool }

#[derive(Clone, Debug, Default)]
pub struct HistWindow { pub window_s: f64, pub answered: HistGroup, pub handed_back: HistGroup }

#[derive(Clone, Debug, Default)]
pub struct NativeFronts {
    pub sole: bool, pub absent: Option<String>, pub error: Option<String>,
    pub bin_ms: u64, pub max_ms: u64, pub age_s: Option<f64>, pub start_window_s: Option<f64>,
    pub startup_answered: u64, pub startup_handed_back: u64, pub answered: HistGroup, pub handed_back: HistGroup,
    /// The last `stack.hook_recent_window_s` of steady calls; None on a fleetd-rs older than the window group.
    pub window: Option<HistWindow>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BothFrontsResult { pub count: u64, pub p99_ms: Option<u64>, pub p99_censored: bool, pub line: String }

pub fn both_fronts(python_steady: Option<&HistGroup>, python_bin_ms: Option<u64>, native: &NativeFronts) -> Result<BothFrontsResult, String> {
    if let Some(err) = &native.error { return Err(format!("native front unread: {err}")); }
    if let (Some(age), Some(win)) = (native.age_s, native.start_window_s) {
        if age < win {
            return Err(format!(
                "native front restarted {} ago, inside its {} start window: served {}, handed back {}",
                ago_words(age), ago_words(win), native.startup_answered, native.startup_handed_back
            ));
        }
    }
    if native.sole {
        let mut hist = native.answered.hist.clone();
        for (&j, &n) in &native.handed_back.hist { *hist.entry(j).or_insert(0.0) += n; }
        let count = native.answered.count + native.handed_back.count;
        let value = (count > 0).then(|| upper_p99(&hist, count, native.bin_ms)).flatten();
        return Ok(BothFrontsResult {
            count, p99_ms: value, p99_censored: value.is_some_and(|v| v > native.max_ms),
            line: format!("sole front answered {}, handed back {} (no python front)", native.answered.count, native.handed_back.count),
        });
    }
    if let Some(absent) = &native.absent {
        let Some(py) = python_steady else { return Err("python front unread and no native front serving".into()) };
        let value = (py.count > 0).then(|| upper_p99(&py.hist, py.count, python_bin_ms.unwrap_or(native.bin_ms))).flatten();
        return Ok(BothFrontsResult { count: py.count, p99_ms: value, p99_censored: py.p99_censored, line: format!("python front only ({absent})") });
    }
    let (bin_ms, max_ms) = (native.bin_ms, native.max_ms);
    if native.handed_back.count > 0 && python_steady.is_none_or(|p| p.count == 0) {
        return Err(format!("python front {} with {} calls handed back to it", if python_steady.is_none() { "unread" } else { "unmeasured" }, native.handed_back.count));
    }
    if let (Some(_), Some(py_bin)) = (python_steady, python_bin_ms) {
        if py_bin != bin_ms { return Err(format!("the fronts bin walls differently ({bin_ms}ms native, {py_bin}ms python)")); }
    }
    let over = max_ms / bin_ms.max(1) + 1;
    let (mut hist, mut count) = (native.answered.hist.clone(), native.answered.count);
    let mut line = format!("native answered {}", native.answered.count);
    let fmt_p99 = |v: Option<u64>| v.map_or_else(|| "unmeasured".to_string(), |ms| format!("~{ms}ms"));
    if native.handed_back.count > 0 {
        let bp_str = fmt_p99(upper_p99(&native.handed_back.hist, native.handed_back.count, bin_ms));
        line.push_str(&format!(", handed back {} at p99 {bp_str}", native.handed_back.count));
    }
    if let Some(py) = python_steady.filter(|p| p.count > 0) {
        let share = (native.handed_back.count as f64 / py.count as f64).min(1.0);
        let mut kernel: BTreeMap<u64, f64> = BTreeMap::from([(0, 1.0 - share)]);
        if native.handed_back.count > 0 {
            for (&j, &n) in &native.handed_back.hist { *kernel.entry(j).or_insert(0.0) += share * n / native.handed_back.count as f64; }
        }
        for (&i, &p) in &py.hist {
            for (&j, &w) in &kernel {
                let k = if i + j < over { i + j } else { over.max(i).max(j) };
                *hist.entry(k).or_insert(0.0) += p * w;
            }
        }
        count += py.count;
        if native.handed_back.count > py.count {
            let extra = native.handed_back.count - py.count;
            let scale = extra as f64 / native.handed_back.count as f64;
            for (&j, &n) in &native.handed_back.hist { *hist.entry(j).or_insert(0.0) += n * scale; }
            count += extra;
        }
        line.push_str(&format!("; python {} at p99 {}", py.count, fmt_p99(py.p99_ms)));
    }
    let value = (count > 0).then(|| upper_p99(&hist, count, bin_ms)).flatten();
    Ok(BothFrontsResult { count, p99_ms: value, p99_censored: value.is_some_and(|v| v > max_ms), line })
}

pub fn named_layers(text: &str) -> Vec<&'static str> {
    const TOKENS: [(&str, &str); 14] = [
        ("old code", "routes"), ("old-code", "routes"), ("release", "live"), ("routes", "routes"),
        ("live", "live"), ("land", "land"), ("work", "work"), ("craft", "work"),
        ("tokens", "tokens"), ("comms", "comms"), ("memory", "memory"), ("esteem", "esteem"),
        ("hub", "hub"), ("fab", "fab"),
    ];
    let lower = text.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let is_word = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    let (mut out, mut i) = (Vec::new(), 0);
    while i < bytes.len() {
        if i == 0 || !is_word(bytes[i - 1]) {
            let rest = &lower[i..];
            let matched = TOKENS.iter().find_map(|&(pat, layer)| rest.starts_with(pat).then_some((pat.len(), layer)))
                .or_else(|| {
                    let after = rest.strip_prefix("layer")?;
                    let ws = after.bytes().take_while(|b| *b == b' ' || *b == b'\t').count();
                    let num_str = &after[ws..];
                    let digits = num_str.bytes().take_while(|b| b.is_ascii_digit()).count();
                    if digits == 0 {
                        return None;
                    }
                    let n: usize = num_str[..digits].parse().ok()?;
                    (1..=LAYERS.len()).contains(&n).then(|| (5 + ws + digits, LAYERS[n - 1].0))
                });
            if let Some((len, layer)) = matched {
                if i + len == bytes.len() || !is_word(bytes[i + len]) {
                    out.push(layer);
                    i += len;
                    continue;
                }
            }
        }
        i += lower[i..].chars().next().map_or(1, char::len_utf8);
    }
    out
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PinWaiting { pub host: String, pub node: String, pub owner: String, pub jobs: usize, pub oldest_wait_s: f64 }

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HardPinned { pub host: String, pub jobs: usize, pub oldest_wait_s: f64 }

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LandPlacement {
    pub queued: usize,
    pub placed: usize,
    pub oldest_wait_s: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct EndedFailures {
    pub window_s: u64,
    pub ended: usize,
    pub succeeded: usize,
    pub failed: usize,
    pub cancelled: usize,
    pub infra_failed: usize,
    pub test_failed: usize,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SiteQueueClass {
    pub fab_count: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fab_oldest_s: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fab_p95_s: Option<f64>,
    pub caller_held_count: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caller_held_oldest_s: Option<f64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SiteQueue {
    pub count: usize,
    pub visible: usize,
    pub hidden: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oldest_s: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub class: Option<SiteQueueClass>,
}

impl SiteQueue {
    /// Its longest wait when that is under `limit_s`: no job in line, hidden or not, has waited as long, whoever holds it.
    pub fn all_under(&self, limit_s: f64) -> Option<f64> {
        self.oldest_s.filter(|w| *w < limit_s)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum QueueCoverage {
    /// Older capacity.read with no `meter.queue` object.
    Legacy,
    /// Valid `meter.queue` where every site-queued job is present in `queued[]` (`hidden == 0`).
    Complete(SiteQueue),
    /// Valid `meter.queue` with `hidden > 0` site-queued jobs absent from `queued[]`.
    Partial(SiteQueue),
    /// `meter.queue` is present but malformed or disagrees with `queued[]`.
    Invalid(String),
}

fn parse_site_queue_class(
    q: &serde_json::Map<String, Value>,
    count: usize,
    oldest_s: Option<f64>,
    rows: &[Value],
) -> Result<Option<SiteQueueClass>, String> {
    const KEYS: [&str; 5] = [
        "fab_count", "fab_oldest_s", "fab_p95_s", "caller_held_count", "caller_held_oldest_s",
    ];
    if !KEYS.iter().any(|k| q.contains_key(*k)) {
        return Ok(None);
    }
    let parse_usize = |k: &str| {
        q.get(k)
            .and_then(Value::as_u64)
            .and_then(|n| usize::try_from(n).ok())
            .ok_or_else(|| format!("meter.queue.{k} missing or invalid"))
    };
    let parse_opt_secs = |k: &str, required: bool| -> Result<Option<f64>, String> {
        match q.get(k) {
            None | Some(Value::Null) if !required => Ok(None),
            None | Some(Value::Null) => Err(format!("meter.queue.{k} missing for non-zero count")),
            Some(v) if required => v
                .as_f64()
                .filter(|x| x.is_finite() && *x >= 0.0)
                .map(Some)
                .ok_or_else(|| format!("meter.queue.{k} invalid")),
            Some(_) => Err(format!("meter.queue.{k} must be null when count is 0")),
        }
    };
    let fab_count = parse_usize("fab_count")?;
    let caller_held_count = parse_usize("caller_held_count")?;
    if fab_count.checked_add(caller_held_count) != Some(count) {
        return Err(format!(
            "meter.queue.fab_count ({fab_count}) + caller_held_count ({caller_held_count}) != count ({count})"
        ));
    }
    let vis_fab = rows.iter().filter(|r| matches!(queue_hold(r), QueueHold::Fab)).count();
    let vis_caller = rows.len() - vis_fab;
    if vis_fab > fab_count || vis_caller > caller_held_count {
        return Err(format!(
            "meter.queue class ({fab_count} fab, {caller_held_count} caller-held) contradicts visible rows ({vis_fab} fab, {vis_caller} caller-held)"
        ));
    }
    let fab_oldest_s = parse_opt_secs("fab_oldest_s", fab_count > 0)?;
    let fab_p95_s = parse_opt_secs("fab_p95_s", fab_count > 0)?;
    let caller_held_oldest_s = parse_opt_secs("caller_held_oldest_s", caller_held_count > 0)?;
    if let (Some(p95), Some(oldest)) = (fab_p95_s, fab_oldest_s) {
        if p95 > oldest {
            return Err(format!("meter.queue.fab_p95_s ({p95}) exceeds fab_oldest_s ({oldest})"));
        }
    }
    if let Some(site_oldest) = oldest_s {
        if fab_oldest_s.is_some_and(|w| w > site_oldest) {
            return Err("meter.queue.fab_oldest_s exceeds oldest_s".into());
        }
        if caller_held_oldest_s.is_some_and(|w| w > site_oldest) {
            return Err("meter.queue.caller_held_oldest_s exceeds oldest_s".into());
        }
    }
    Ok(Some(SiteQueueClass { fab_count, fab_oldest_s, fab_p95_s, caller_held_count, caller_held_oldest_s }))
}

pub fn queue_coverage(reply: &Value) -> QueueCoverage {
    let Some(meter_queue) = reply.get("meter").and_then(Value::as_object).and_then(|m| m.get("queue")) else {
        return QueueCoverage::Legacy;
    };
    let Some(q) = meter_queue.as_object() else {
        return QueueCoverage::Invalid("meter.queue is not an object".into());
    };
    let parse_usize = |k: &str| {
        q.get(k).and_then(Value::as_u64).and_then(|n| usize::try_from(n).ok())
    };
    let Some(count) = parse_usize("count") else {
        return QueueCoverage::Invalid("meter.queue.count missing or invalid".into());
    };
    let Some(visible) = parse_usize("visible") else {
        return QueueCoverage::Invalid("meter.queue.visible missing or invalid".into());
    };
    if visible > count {
        return QueueCoverage::Invalid(format!("meter.queue.visible ({visible}) exceeds count ({count})"));
    }
    let Some(rows) = reply.get("queued").and_then(Value::as_array) else {
        return QueueCoverage::Invalid("queued rows missing or not an array".into());
    };
    if rows.len() != visible {
        return QueueCoverage::Invalid(format!("meter.queue.visible ({visible}) does not match queued rows ({})", rows.len()));
    }
    let oldest_s = match q.get("oldest_s") {
        None | Some(Value::Null) => None,
        Some(v) => match v.as_f64().filter(|x| x.is_finite() && *x >= 0.0) {
            Some(s) => Some(s),
            None => return QueueCoverage::Invalid("meter.queue.oldest_s invalid".into()),
        },
    };
    let class = match parse_site_queue_class(q, count, oldest_s, rows) {
        Ok(c) => c,
        Err(why) => return QueueCoverage::Invalid(why),
    };
    let hidden = count - visible;
    let sq = SiteQueue { count, visible, hidden, oldest_s, class };
    if hidden == 0 { QueueCoverage::Complete(sq) } else { QueueCoverage::Partial(sq) }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FabSummary {
    pub nodes: usize, pub up: usize, pub down: Vec<String>, pub late: Vec<String>, pub queued: usize,
    pub oldest_wait_s: f64, pub pin_waiting: Vec<PinWaiting>, pub hard_pinned: Vec<HardPinned>,
    pub fill: Option<(f64, String)>, pub idle_up: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub land_placement: Option<LandPlacement>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_failures: Option<EndedFailures>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub site_queue: Option<SiteQueue>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub site_queue_error: Option<String>,
}

fn hard_pin(q: &Value) -> Option<&str> {
    let placement = q.get("placement")?.as_object()?;
    let strict = placement.get("strict").is_some_and(|v| match v {
        Value::Bool(b) => *b, Value::Number(n) => n.as_f64().is_some_and(|x| x != 0.0),
        Value::String(s) => !s.is_empty(), Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(), Value::Null => false,
    });
    strict.then(|| placement.get("host").and_then(Value::as_str).filter(|h| !h.is_empty())).flatten()
}

/// Who holds a queued job back: fab itself, or its caller. The ONE caller-held predicate: `summarize_fab` (the
/// summary line) and the layer's queue-wait p95 both classify through it, so neither counts a caller's own hold as fab's wait.
pub enum QueueHold<'a> {
    /// Waiting on fab's own placement: the only wait that is fab's.
    Fab,
    /// Waiting on a node booked or held by someone (host, node, owner), by the job's own `--host` pin.
    Pin { host: &'a str, node: &'a str, owner: &'a str },
    /// Hard-pinned (strict) to a host by its caller.
    Hard { host: &'a str },
    /// Only its caller's own exclusions keep it from a box that takes work: fabd's answer on the row
    /// (`JobEngine::kept_by_its_exclusions`). A row without it is fab's wait.
    Excluded,
}

pub fn queue_hold(q: &Value) -> QueueHold<'_> {
    let pin_blocker = q.get("queue").and_then(|x| x.get("blocker")).and_then(Value::as_object)
        .filter(|b| b.get("kind").and_then(Value::as_str).is_none_or(|k| k == "pin"));
    if let Some(b) = pin_blocker {
        let s_or = |k: &str, d: &'static str| b.get(k).and_then(Value::as_str).unwrap_or(d);
        QueueHold::Pin { host: s_or("host", "None"), node: s_or("node", "held"), owner: s_or("owner", "owner unknown") }
    } else if let Some(host) = hard_pin(q) {
        QueueHold::Hard { host }
    } else if q.pointer("/placement/kept_by_exclusions").and_then(Value::as_bool) == Some(true) {
        QueueHold::Excluded
    } else { QueueHold::Fab }
}

pub fn summarize_fab(reply: &Value) -> FabSummary {
    let slice_of = |k: &str| reply.get(k).and_then(Value::as_array).map_or(&[][..], Vec::as_slice);
    let nodes: Vec<&Value> = slice_of("nodes").iter().filter(|n| !n.get("excluded").and_then(Value::as_bool).unwrap_or(false)).collect();
    let every = slice_of("queued");
    let (mut any_pool, mut pools) = (false, BTreeSet::<&str>::new());
    for q in every {
        let exec = q.get("executor").and_then(Value::as_str).filter(|s| !s.is_empty())
            .or_else(|| q.get("placement").and_then(|p| p.get("executor")).and_then(Value::as_str).filter(|s| !s.is_empty()));
        match exec { Some(e) => { pools.insert(e); } None => any_pool = true }
    }
    let (mut up, mut idle_up, mut late, mut down, mut fill) = (0usize, 0usize, Vec::new(), Vec::new(), None::<(f64, String)>);
    for n in &nodes {
        let host = n.get("host").and_then(Value::as_str).unwrap_or("None").to_string();
        let (state, held) = (n.get("state").and_then(Value::as_str).unwrap_or(""), n.get("held").and_then(Value::as_bool).unwrap_or(false));
        if state == "UP" && !held {
            up += 1;
            let running = n.get("running").and_then(|r| r.get("jobs")).and_then(Value::as_u64).unwrap_or(0);
            if running == 0 && (any_pool || n.get("executor").and_then(Value::as_str).is_some_and(|e| pools.contains(e))) { idle_up += 1; }
        } else if state == "LATE" && !held { late.push(host.clone()); }
        else { down.push(host.clone()); }
        if let Some(pct) = n.get("gc").and_then(|g| g.get("hot_fill_pct")).and_then(Value::as_f64) {
            if fill.as_ref().is_none_or(|(best, _)| pct > *best) { fill = Some((pct, host)); }
        }
    }
    down.sort();
    late.sort();
    let (mut queued, mut oldest_wait_s) = (0usize, 0.0f64);
    let (mut holds, mut hards) = (BTreeMap::<(String, String, String), (usize, f64)>::new(), BTreeMap::<String, (usize, f64)>::new());
    for q in every {
        let wait = q.get("waited_s").and_then(Value::as_f64).unwrap_or(0.0);
        match queue_hold(q) {
            QueueHold::Pin { host, node, owner } => {
                let e = holds.entry((host.to_string(), node.to_string(), owner.to_string())).or_insert((0, 0.0));
                e.0 += 1; e.1 = e.1.max(wait);
            }
            QueueHold::Hard { host } => {
                let e = hards.entry(host.to_string()).or_insert((0, 0.0));
                e.0 += 1; e.1 = e.1.max(wait);
            }
            QueueHold::Excluded => {}
            QueueHold::Fab => { queued += 1; oldest_wait_s = oldest_wait_s.max(wait); }
        }
    }
    let pin_waiting = holds.into_iter().map(|((host, node, owner), (jobs, oldest_wait_s))| PinWaiting { host, node, owner, jobs, oldest_wait_s }).collect();
    let hard_pinned = hards.into_iter().map(|(host, (jobs, oldest_wait_s))| HardPinned { host, jobs, oldest_wait_s }).collect();
    let parse_usize = |o: &serde_json::Map<String, Value>, k: &str| {
        o.get(k).and_then(Value::as_u64).and_then(|n| usize::try_from(n).ok())
    };
    let land_placement = reply.get("land_placement").and_then(Value::as_object).and_then(|o| {
        let queued = parse_usize(o, "queued")?;
        let placed = parse_usize(o, "placed")?;
        let oldest_wait_s = o.get("oldest_wait_s").and_then(Value::as_f64).filter(|v| v.is_finite() && *v >= 0.0)?;
        let scope = o.get("scope").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned);
        Some(LandPlacement { queued, placed, oldest_wait_s, scope })
    });
    let ended_failures = reply.get("ended_failures").and_then(Value::as_object).and_then(|o| {
        let window_s = o.get("window_s").and_then(Value::as_u64).filter(|&w| w > 0)?;
        let ended = parse_usize(o, "ended")?;
        let succeeded = parse_usize(o, "succeeded")?;
        let failed = parse_usize(o, "failed")?;
        let cancelled = parse_usize(o, "cancelled")?;
        let infra_failed = parse_usize(o, "infra_failed")?;
        let test_failed = parse_usize(o, "test_failed")?;
        if infra_failed > ended || infra_failed + test_failed > failed || succeeded + failed + cancelled > ended {
            return None;
        }
        Some(EndedFailures { window_s, ended, succeeded, failed, cancelled, infra_failed, test_failed })
    });
    let (site_queue, site_queue_error) = match queue_coverage(reply) {
        QueueCoverage::Legacy => (None, None),
        QueueCoverage::Complete(sq) | QueueCoverage::Partial(sq) => (Some(sq), None),
        QueueCoverage::Invalid(why) => (None, Some(why)),
    };
    FabSummary {
        nodes: nodes.len(), up, down, late, queued, oldest_wait_s, pin_waiting, hard_pinned, fill, idle_up,
        land_placement, ended_failures, site_queue, site_queue_error,
    }
}

#[derive(Clone, Debug)]
pub struct FabSettings {
    pub queue_wait_max_min: f64, pub max_age_s: f64, pub min_up_pct: f64, pub disk_fill_max_pct: f64, pub infra_fail_max_pct: f64,
}

impl Default for FabSettings {
    fn default() -> Self {
        Self { queue_wait_max_min: 10.0, max_age_s: 300.0, min_up_pct: 75.0, disk_fill_max_pct: 95.0, infra_fail_max_pct: 10.0 }
    }
}

pub fn fab_items(settings: &FabSettings, summary: Option<&FabSummary>, read_at: Option<f64>, why: Option<&str>, now: f64) -> Vec<StackItem> {
    let land_bar = format!("oldest < {}m", fmt_g(settings.queue_wait_max_min));
    let unmeasured_land = StackItem::new(
        "unplaced LAND jobs", LayerState::Unmeasured,
        "canonical LAND queue absent, invalid, failed or stale", land_bar.clone(),
    );
    let (Some(s), Some(at)) = (summary, read_at) else {
        return vec![StackItem::new("fab reading", LayerState::Unmeasured, format!("fabd capacity.read: {}", why.unwrap_or("no reading yet")), "-"), unmeasured_land];
    };
    let age = now - at;
    if age > settings.max_age_s {
        let suffix = why.map(|w| format!(": {w}")).unwrap_or_default();
        return vec![StackItem::new("fab reading", LayerState::Unmeasured, format!("last read {} ago{suffix}", ago_words(age)), format!("age <= {}s", settings.max_age_s as i64)), unmeasured_land];
    }
    let take4 = |xs: &[String]| xs.iter().take(4).cloned().collect::<Vec<_>>().join(",");
    let (low, high) = if s.nodes > 0 { (100.0 * s.up as f64 / s.nodes as f64, 100.0 * (s.up + s.late.len()) as f64 / s.nodes as f64) } else { (0.0, 0.0) };
    let down_str = if s.down.is_empty() { String::new() } else { format!(" (down or held: {})", take4(&s.down)) };
    let mut reading = format!("{}/{}{down_str}", s.up, s.nodes);
    if !s.late.is_empty() {
        reading.push_str(&format!(" (late, fabd's probe still pending so state unknown: {})", take4(&s.late)));
    }
    let state = if low >= settings.min_up_pct { LayerState::Ok }
        else if high < settings.min_up_pct { LayerState::Broken }
        else {
            reading.push_str(&format!("; {low:.0}% confirmed up, {high:.0}% if the late node(s) are up: undecided until fabd's probe answers"));
            LayerState::Unmeasured
        };
    let idle_part = if s.queued > 0 && s.idle_up > 0 { format!(" while {} node(s) idle", s.idle_up) } else { String::new() };
    let pins: String = s.pin_waiting.iter()
        .map(|p| format!("; waiting on its pin: {} to {} ({} by {}), oldest {}", p.jobs, p.host, p.node, p.owner, ago_words(p.oldest_wait_s)))
        .chain(s.hard_pinned.iter().map(|p| format!("; hard-pinned by its caller: {} to {}, oldest {}", p.jobs, p.host, ago_words(p.oldest_wait_s))))
        .collect();
    let land_queue = match &s.land_placement {
        None => unmeasured_land,
        Some(lp) => {
            let land_state = if lp.queued > 0 && lp.oldest_wait_s >= settings.queue_wait_max_min * 60.0 {
                LayerState::Broken
            } else {
                LayerState::Ok
            };
            StackItem::new(
                "unplaced LAND jobs",
                land_state,
                format!("{} queued ({} placed), oldest {}", lp.queued, lp.placed, ago_words(lp.oldest_wait_s)),
                land_bar,
            )
        }
    };
    let fill_bar = format!("< {}%", fmt_g(settings.disk_fill_max_pct));
    let fill_item = match &s.fill {
        None => StackItem::new("node disk fill", LayerState::Unmeasured, "no node reported a hot fill", fill_bar),
        Some((pct, host)) => StackItem::new(
            "node disk fill", if *pct >= settings.disk_fill_max_pct { LayerState::Broken } else { LayerState::Ok },
            format!("{}% worst ({host})", *pct as i64), fill_bar,
        ),
    };
    let infra_bar = format!("< {}%", fmt_g(settings.infra_fail_max_pct));
    let infra_item = match &s.ended_failures {
        None => StackItem::new(
            "jobs failing for infrastructure", LayerState::Unmeasured,
            "fabd capacity.read carried no ended_failures summary",
            infra_bar,
        ),
        Some(ef) if ef.ended == 0 => StackItem::new(
            "jobs failing for infrastructure", LayerState::Ok,
            format!("0 ended in {}", ago_words(ef.window_s)),
            infra_bar,
        ),
        Some(ef) => {
            let pct = 100.0 * (ef.infra_failed as f64) / (ef.ended as f64);
            let infra_state = if ef.infra_failed > 0 && pct >= settings.infra_fail_max_pct {
                LayerState::Broken
            } else {
                LayerState::Ok
            };
            StackItem::new(
                "jobs failing for infrastructure",
                infra_state,
                format!("{pct:.1}% ({} infra, {} test of {} ended in {})", ef.infra_failed, ef.test_failed, ef.ended, ago_words(ef.window_s)),
                infra_bar,
            )
        }
    };
    let wait_limit_s = settings.queue_wait_max_min * 60.0;
    let proven_red = s.queued > 0 && s.oldest_wait_s >= wait_limit_s;
    let unplaced_bar = format!("oldest < {}m", fmt_g(settings.queue_wait_max_min));
    let unplaced_item = if let Some(sq) = s.site_queue.as_ref().filter(|sq| sq.hidden > 0) {
        if let Some(cls) = &sq.class {
            let site_fab_oldest = cls.fab_oldest_s.unwrap_or(0.0);
            let fab_red = proven_red || (cls.fab_count > 0 && site_fab_oldest >= wait_limit_s);
            let idle_site = if cls.fab_count > 0 && s.idle_up > 0 { format!(" while {} node(s) idle", s.idle_up) } else { String::new() };
            StackItem::new(
                "unplaced jobs", if fab_red { LayerState::Broken } else { LayerState::Ok },
                format!("{} queued, oldest {}{idle_site}{pins} (site-wide; {} caller-held of {} site-queued, {} hidden)",
                    cls.fab_count, ago_words(site_fab_oldest), cls.caller_held_count, sq.count, sq.hidden),
                unplaced_bar,
            )
        } else if let Some(w) = sq.all_under(wait_limit_s) {
            StackItem::new(
                "unplaced jobs", LayerState::Ok,
                format!("{} visible unplaced{idle_part}{pins}; {} hidden of {} site-queued, none waiting over {}", s.queued, sq.hidden, sq.count, ago_words(w)),
                unplaced_bar,
            )
        } else {
            let site_oldest = sq.oldest_s.map(|w| format!("site oldest {}; ", ago_words(w))).unwrap_or_default();
            if proven_red {
                StackItem::new(
                    "unplaced jobs", LayerState::Broken,
                    format!("{} queued, oldest {}{idle_part}{pins}; {} hidden of {} site-queued ({site_oldest}unclassifiable)",
                        s.queued, ago_words(s.oldest_wait_s), sq.hidden, sq.count),
                    unplaced_bar,
                )
            } else {
                StackItem::new(
                    "unplaced jobs", LayerState::Unmeasured,
                    format!("{} visible unplaced, oldest {}{idle_part}{pins}; {} hidden of {} site-queued ({site_oldest}unclassifiable, not charged to fab)",
                        s.queued, ago_words(s.oldest_wait_s), sq.hidden, sq.count),
                    unplaced_bar,
                )
            }
        }
    } else if let Some(why) = &s.site_queue_error {
        if proven_red {
            StackItem::new(
                "unplaced jobs", LayerState::Broken,
                format!("{} queued, oldest {}{idle_part}{pins}; site queue unreadable: {why}",
                    s.queued, ago_words(s.oldest_wait_s)),
                unplaced_bar,
            )
        } else {
            StackItem::new(
                "unplaced jobs", LayerState::Unmeasured,
                format!("{} visible unplaced, oldest {}{idle_part}{pins}; site queue unreadable: {why}",
                    s.queued, ago_words(s.oldest_wait_s)),
                unplaced_bar,
            )
        }
    } else {
        StackItem::new(
            "unplaced jobs", if proven_red { LayerState::Broken } else { LayerState::Ok },
            format!("{} queued, oldest {}{idle_part}{pins}", s.queued, ago_words(s.oldest_wait_s)),
            unplaced_bar,
        )
    };
    let site_queue_bar = "site count includes hidden and pinned: never breaks the layer";
    let site_queue_item = if let Some(sq) = &s.site_queue {
        let oldest = sq.oldest_s.filter(|_| sq.count > 0).map(|w| format!("; oldest {}", ago_words(w))).unwrap_or_default();
        let class_part = sq.class.as_ref().map(|c| format!("; {} fab, {} caller-held", c.fab_count, c.caller_held_count)).unwrap_or_default();
        Some(StackItem::new(
            "site queue", LayerState::Ok,
            format!("{} site-queued ({} visible, {} hidden{class_part}{oldest})", sq.count, sq.visible, sq.hidden),
            site_queue_bar,
        ))
    } else {
        s.site_queue_error.as_ref().map(|why| StackItem::new(
            "site queue", LayerState::Unmeasured,
            format!("site queue unreadable: {why}"),
            site_queue_bar,
        ))
    };
    let mut out = vec![
        StackItem::new("nodes up, not held", state, reading, format!(">= {}%", fmt_g(settings.min_up_pct))),
        unplaced_item,
        land_queue,
        fill_item,
        infra_item,
    ];
    out.extend(site_queue_item);
    out
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StoreOpening {
    pub steps_used: u64,
    pub steps_budget: u64,
    pub pages: i64,
    pub free_pages: i64,
    pub max_pages: i64,
}

pub fn store_items(
    opening: Option<StoreOpening>,
    steps_bar_pct: f64,
    pages_bar_pct: f64,
) -> Vec<StackItem> {
    let Some(o) = opening else {
        return Vec::new();
    };
    if o.steps_budget == 0 || o.max_pages <= 0 {
        return Vec::new();
    }
    let steps = 100.0 * (o.steps_used as f64) / (o.steps_budget as f64);
    let free = o.free_pages.max(0);
    let live = (o.pages - free).max(0);
    let pages_pct = 100.0 * (live as f64) / (o.max_pages as f64);
    let opened = StackItem::new(
        "store opening steps",
        if steps >= steps_bar_pct {
            LayerState::Broken
        } else {
            LayerState::Ok
        },
        format!(
            "{steps:.1}% of budget ({} of {} steps at {} pages, at this fleetd's start)",
            o.steps_used, o.steps_budget, o.pages
        ),
        format!("< {}%", fmt_g(steps_bar_pct)),
    );
    let pages_reading = if free > 0 {
        format!(
            "{pages_pct:.1}% of the cap ({live} live of {} pages, {free} free; cap {} pages, at this fleetd's start)",
            o.pages, o.max_pages
        )
    } else {
        format!(
            "{pages_pct:.1}% of the cap ({} of {} pages, at this fleetd's start)",
            o.pages, o.max_pages
        )
    };
    let held = StackItem::new(
        "store pages",
        if pages_pct >= pages_bar_pct {
            LayerState::Broken
        } else {
            LayerState::Ok
        },
        pages_reading,
        format!("< {}%", fmt_g(pages_bar_pct)),
    );
    vec![opened, held]
}

#[cfg(test)]
mod prod_panic_audit_tests {
    use super::*;

    #[test]
    fn prod_panic_audit_named_layers_handles_multibyte_utf8() {
        assert_eq!(named_layers("é"), Vec::<&str>::new());
        assert_eq!(named_layers("layer 1 — land"), vec!["hub", "land"]);
    }
}
