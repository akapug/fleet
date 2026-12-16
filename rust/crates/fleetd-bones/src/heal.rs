//! `fleet q heal`: the self-healing projection (gen3 fleetd/bones/heal.py `init`/`apply`/`_judge`/`over_bar`/`stakes`/
//! `describe`/`query`). Its state folds six event types in gen3's own shape: `check.outcome` and `check.fixed` (gen3's
//! keeper-logs source), `rule.label` and `rule.pinned` (the labels and inject tails, src/tails.rs), `land.cost` (gen3's
//! land-cost tail) and the `heal.presence` re-read's generation riding the subscription keys. The sources that produce
//! them — the presence reader, the keeper's judge logs and the land ledger — resolve the measured checkout, which only
//! duty 4 names, so `timer:kernel:deferred:heal` (heal/sources.rs) mounts them on the clock's first pass once
//! `bind_measured` lands. The readout ends with the loops' own ratings, as gen3's ends with `fleet q loops`.
//!
//! The `unearned`, `drift-bar` and `unmeasured-record` subscriptions and the `heal-post` and `drift-bar-page` remedies
//! over this projection are heal/mount.rs (gen3 `mount`), mounted by the front beside the bnw watch.

use crate::health_passes::clock_day_hm;
use crate::tails::{py_str, truthy};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex};

mod keeperlogs;
mod mount;
mod pytop;
mod sources;
pub use mount::{mount, Door, Lead};
pub use pytop::PyTop;
pub use sources::{Look, OwnerAnswer, Presence};

const HOUR: f64 = 3600.0;
const DAY: f64 = 86_400.0;
/// gen3's obligation prefixes this readout counts: an unearned item's, and the drift bar's (one per test per window).
pub const PREFIX: &str = "unearned-check/";
pub const BAR: &str = "drift-bar/";
/// The not-measurable record gen3 keeps beside the bones state.
pub const UNMEASURED_FILE: &str = "heal-unmeasured.json";

/// The projection the labels and inject tails fold and `fleet q heal` reads.
pub type Fold = Arc<Mutex<HealState>>;

/// An hour's count, keyed by the hour since the epoch.
type Bucket = BTreeMap<i64, i64>;

fn hour_of(at: f64) -> i64 {
    (at / HOUR).floor() as i64
}

fn add(bucket: &mut Bucket, at: f64, n: i64) {
    let slot = bucket.entry(hour_of(at)).or_default();
    *slot = slot.saturating_add(n);
}

fn sum(bucket: &Bucket, since: f64) -> i64 {
    bucket.range(hour_of(since)..).fold(0i64, |acc, (_, &n)| acc.saturating_add(n))
}

fn prune(bucket: &mut Bucket, since: f64) {
    *bucket = bucket.split_off(&hour_of(since));
}

fn int(v: Option<&Value>) -> i64 {
    v.and_then(|v| v.as_i64().or_else(|| v.as_f64().map(|f| f.trunc() as i64))).unwrap_or(0)
}

fn head(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

/// A check's red episode still open, since it first went red.
#[derive(Clone, Debug)]
struct Open {
    since: f64,
}

#[derive(Clone, Debug, Default)]
struct Check {
    fires: Bucket,
    drift: Bucket,
    real: Bucket,
    none: Bucket,
    drift_episodes: Bucket,
    fixes: Vec<Map<String, Value>>,
    open: Option<Open>,
}

/// `lfires` are calibrate-labelled fires, `fires` the pinned lane's; `legit` the MEASURED unchanged labels, `unmeasured`
/// the INFERRED ones; `cells` the words that fired it.
#[derive(Clone, Debug, Default)]
struct Rule {
    fires: Bucket,
    lfires: Bucket,
    legit: Bucket,
    unmeasured: Bucket,
    helped: Bucket,
    harm: Bucket,
    cells: BTreeMap<String, Bucket>,
    forces: BTreeSet<String>,
}

#[derive(Clone, Debug)]
struct Land {
    at: f64,
    sha: String,
    by: Value,
    cost: Value,
}

/// One heal source's read as the readout names it: its fault and the rows it skipped.
#[derive(Clone, Debug, Default)]
pub struct SourceRead {
    pub name: String,
    pub why: Option<String>,
    pub skipped: u64,
    pub skip_why: Option<String>,
}

/// gen3 heal.py `init()`'s state.
#[derive(Clone, Debug, Default)]
pub struct HealState {
    checks: BTreeMap<String, Check>,
    rules: BTreeMap<String, Rule>,
    lands: Vec<Land>,
    seen: BTreeMap<i64, HashSet<String>>,
    pinned_turns: Bucket,
    pinned_overflow: Bucket,
    pinned_held: Bucket,
    expired: i64,
    /// The heal sources' reads, in mount order (gen3 reads them off the kernel's sources).
    pub sources: Vec<SourceRead>,
    /// gen3's `presence`: where each item stands in the code that runs, bound by `timer:kernel:deferred:heal` once the
    /// measured checkout resolves. None reads every item present, as gen3 reads an unbound one.
    pub presence: Option<Arc<sources::Presence>>,
}

/// The settings `fleet q heal` reads (gen3 fleetd/defaults.d/bones.json `heal.*`, each at its shipped default).
#[derive(Clone, Debug)]
pub struct HealSettings {
    pub window_days: f64,
    pub check_drift_fires: i64,
    pub check_real_max: i64,
    pub rule_min_fires: i64,
    pub rule_legit_share: f64,
    pub refusal_min_fires: i64,
    pub refusal_legit_share: f64,
    pub pinned_overflow_share: f64,
    pub drift_bar_fires: i64,
    pub drift_bar_window_days: f64,
    pub stake_lands: i64,
    pub max_open: usize,
    pub answer_hours: f64,
    /// `heal.answer_hours` as gen3 prints it (`%s` of the setting).
    pub answer_text: String,
    pub lead_seat: String,
    pub page_retry_s: f64,
    /// `heal.log_settle_s`: seconds a keeper judge log must sit unmodified before keeper-logs reads it.
    pub log_settle_s: f64,
    /// `heal.drift_paths`/`heal.product_paths`: the fix-classification globs (gen3 `classify`).
    pub drift_paths: Vec<String>,
    pub product_paths: Vec<String>,
    /// `heal.guard_source_paths`: the git pathspecs a refusal's opening words are searched in at the running commit.
    pub guard_source_paths: Vec<String>,
}

impl HealSettings {
    pub fn from_values(values: &Map<String, Value>) -> HealSettings {
        // A words key reads its named default when the file does not name it, as `num` does for a number.
        let words = |key: &str| {
            crate::settings::value(values, key)
                .ok()
                .and_then(|v| v.as_array().cloned())
                .unwrap_or_default()
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        };
        let num = |key: &str, default: f64| values.get(key).and_then(Value::as_f64).unwrap_or(default);
        let count = |key: &str, default: i64| num(key, default as f64).trunc() as i64;
        HealSettings {
            window_days: num("heal.window_days", 7.0),
            check_drift_fires: count("heal.check.drift_fires", 3),
            check_real_max: count("heal.check.real_max", 0),
            rule_min_fires: count("heal.rule.min_fires", 5),
            rule_legit_share: num("heal.rule.legit_share", 1.0),
            refusal_min_fires: count("heal.refusal.min_fires", 5),
            refusal_legit_share: num("heal.refusal.legit_share", 0.5),
            pinned_overflow_share: num("heal.pinned.overflow_share", 0.05),
            drift_bar_fires: count("heal.drift_bar.fires", 2),
            drift_bar_window_days: num("heal.drift_bar.window_days", 7.0),
            stake_lands: count("heal.stake_lands", 20),
            max_open: count("heal.max_open", 10).max(0) as usize,
            answer_hours: num("heal.answer_hours", 24.0),
            answer_text: values.get("heal.answer_hours").map_or("24".into(), Value::to_string),
            lead_seat: values.get("heal.lead_seat").and_then(Value::as_str).unwrap_or_default().to_string(),
            page_retry_s: num("heal.drift_bar.page_retry_s", 300.0),
            log_settle_s: num("heal.log_settle_s", 120.0),
            drift_paths: words("heal.drift_paths"),
            product_paths: words("heal.product_paths"),
            guard_source_paths: words("heal.guard_source_paths"),
        }
    }
}

/// gen3 `LEGIT`: the labels that say an act went on unchanged, per force.
fn legit(force: &str, label: &str) -> bool {
    match force {
        "whisper" | "steer" => label == "ignored" || label == "overridden-legitimately",
        "block" => label == "overridden-legitimately",
        _ => false,
    }
}

impl HealState {
    /// gen3 `expire`: drop every bucket and dedup set older than the window before `hour`.
    fn expire(&mut self, hour: i64, window_days: f64) {
        let cut = hour.saturating_sub((window_days * 24.0).trunc() as i64).saturating_sub(1);
        self.seen = self.seen.split_off(&cut);
        let since = cut as f64 * HOUR;
        self.checks.retain(|_, c| {
            for b in [&mut c.fires, &mut c.drift, &mut c.drift_episodes, &mut c.real, &mut c.none] {
                prune(b, since);
            }
            [&c.fires, &c.drift, &c.drift_episodes, &c.real, &c.none].iter().any(|b| !b.is_empty()) || c.open.is_some()
        });
        self.rules.retain(|_, r| {
            for b in [&mut r.fires, &mut r.lfires, &mut r.legit, &mut r.unmeasured, &mut r.helped, &mut r.harm] {
                prune(b, since);
            }
            r.cells.retain(|_, b| {
                prune(b, since);
                !b.is_empty()
            });
            !r.fires.is_empty() || !r.lfires.is_empty()
        });
        for b in [&mut self.pinned_turns, &mut self.pinned_overflow, &mut self.pinned_held] {
            prune(b, since);
        }
        self.lands.retain(|l| l.at >= since);
    }

    /// gen3 `apply`: fold one event of the projection's five types; a record read again counts once.
    pub fn apply(&mut self, etype: &str, at: f64, key: &str, data: &Value, window_days: f64) {
        let hour = hour_of(at);
        if hour.saturating_sub(self.expired) >= 24 {
            self.expired = hour;
            self.expire(hour, window_days);
        }
        if (etype == "rule.label" || etype == "rule.pinned") && !self.seen.entry(hour).or_default().insert(key.to_string()) {
            return;
        }
        let text = |k: &str| data.get(k).and_then(Value::as_str).unwrap_or_default().to_string();
        match etype {
            "check.outcome" => {
                for item in data.get("red").and_then(Value::as_object).into_iter().flat_map(Map::keys) {
                    let c = self.checks.entry(item.clone()).or_default();
                    add(&mut c.fires, at, 1);
                    let since = c.open.as_ref().map_or(at, |o| o.since);
                    c.open = Some(Open { since });
                }
            }
            "check.fixed" => {
                let c = self.checks.entry(text("item")).or_default();
                c.open = None;
                let verdict = text("verdict");
                let n = if verdict == "REAL" { 1 } else { int(data.get("fires")) };
                add(
                    match verdict.as_str() {
                        "DRIFT" => &mut c.drift,
                        "REAL" => &mut c.real,
                        _ => &mut c.none,
                    },
                    at,
                    n,
                );
                if verdict == "DRIFT" {
                    add(&mut c.drift_episodes, at, 1);
                }
                let mut fix = data.as_object().cloned().unwrap_or_default();
                fix.insert("at".into(), at.into());
                c.fixes.push(fix);
                let over = c.fixes.len().saturating_sub(5);
                c.fixes.drain(..over);
            }
            "rule.label" => {
                let r = self.rules.entry(text("rule")).or_default();
                let force = text("force");
                r.forces.insert(force.clone());
                add(&mut r.lfires, at, 1);
                let label = data.get("label").and_then(Value::as_str).unwrap_or_default();
                if data.get("label").is_some_and(Value::is_string) && legit(&force, label) {
                    let inferred = data.get("how").and_then(Value::as_str) == Some("INFERRED");
                    add(if inferred { &mut r.unmeasured } else { &mut r.legit }, at, 1);
                } else if label == "helped" {
                    add(&mut r.helped, at, 1);
                } else if label == "harmful-miss" {
                    add(&mut r.harm, at, 1);
                }
                let cell: Vec<String> = data.get("cell").and_then(Value::as_array).into_iter().flatten().map(py_str).collect();
                if !cell.is_empty() {
                    add(r.cells.entry(cell.join(" ")).or_default(), at, 1);
                }
            }
            "rule.pinned" => {
                let list = |k: &str| -> Vec<String> {
                    data.get(k).and_then(Value::as_array).into_iter().flatten().map(py_str).collect()
                };
                let dropped = list("dropped");
                if data.get("budget_measured") == Some(&Value::Bool(true)) {
                    add(&mut self.pinned_turns, at, 1);
                    if !dropped.is_empty() {
                        add(&mut self.pinned_overflow, at, 1);
                    }
                }
                if truthy(data.get("held")) {
                    add(&mut self.pinned_held, at, 1);
                }
                for ident in list("pinned").into_iter().chain(dropped).filter(|i| !i.contains(':')) {
                    let r = self.rules.entry(format!("store:{ident}")).or_default();
                    r.forces.insert("pinned".into());
                    add(&mut r.fires, at, 1);
                }
            }
            "land.cost" => {
                let sha = text("sha");
                let from = self.lands.len().saturating_sub(200);
                if self.lands[from..].iter().any(|x| x.sha == sha) {
                    return;
                }
                let get = |k: &str| data.get(k).cloned().unwrap_or(Value::Null);
                self.lands.push(Land { at, sha, by: get("by"), cost: get("cost") });
                let over = self.lands.len().saturating_sub(2000);
                self.lands.drain(..over);
            }
            _ => {}
        }
    }
}

/// One judged item (gen3's row dict): a check, a rule, a refusal, or the pinned lane as one.
#[derive(Clone, Debug, Default)]
struct Row {
    item: String,
    kind: &'static str,
    fires: i64,
    drift: i64,
    real: i64,
    none: i64,
    legit: i64,
    unmeasured: i64,
    helped: i64,
    harm: i64,
    forces: Vec<String>,
    pinned: bool,
    open: Option<f64>,
    fixes: Vec<Map<String, Value>>,
    turns: i64,
    held: i64,
    rules: Vec<Row>,
    /// A rule's cells that fired it in the window, most first: (fires, cell).
    cells: Vec<(i64, String)>,
    /// The earliest counted hour at or past the window's start across a rule's buckets: when its record begins.
    since: Option<f64>,
    /// gen3 `changed`: a refusal re-judged on the fires its present source shape drew (presence's `since` answer).
    changed: Option<f64>,
}

fn rank(kind: &str) -> u8 {
    match kind {
        "check" => 0,
        "refusal" => 1,
        _ => 2,
    }
}

fn check_row(item: &str, c: &Check, since: f64) -> Row {
    Row {
        item: item.into(),
        kind: "check",
        fires: sum(&c.fires, since),
        drift: sum(&c.drift, since),
        real: sum(&c.real, since),
        none: sum(&c.none, since),
        open: c.open.as_ref().map(|o| o.since),
        fixes: c.fixes.clone(),
        ..Row::default()
    }
}

fn rule_row(rule: &str, r: &Rule, since: f64) -> Row {
    let (fires, helped, harm) = (
        sum(&r.fires, since).saturating_add(sum(&r.lfires, since)),
        sum(&r.helped, since),
        sum(&r.harm, since),
    );
    let pinned = r.forces.contains("pinned");
    let legit = sum(&r.legit, since);
    let mut unmeasured = sum(&r.unmeasured, since);
    if pinned {
        unmeasured = unmeasured.max(fires.saturating_sub(helped).saturating_sub(harm).saturating_sub(legit));
    }
    let mut cells: Vec<(i64, String)> =
        r.cells.iter().map(|(cell, b)| (sum(b, since), cell.clone())).filter(|(n, _)| *n > 0).collect();
    cells.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    let h0 = hour_of(since);
    let buckets = [&r.fires, &r.lfires, &r.legit, &r.unmeasured, &r.helped, &r.harm];
    let start = buckets.iter().filter_map(|b| b.range(h0..).next().map(|(h, _)| *h)).min();
    Row {
        item: rule.into(),
        kind: if rule.starts_with("guard:") { "refusal" } else { "rule" },
        fires,
        legit,
        unmeasured,
        helped,
        harm,
        forces: r.forces.iter().cloned().collect(),
        pinned,
        cells,
        since: start.map(|h| h as f64 * HOUR),
        ..Row::default()
    }
}

/// gen3 `_last`: the end of a bucket's latest counted hour, the `last_fire` presence's `gone` answer compares against.
fn last_fire(bucket: &Bucket) -> Option<f64> {
    bucket.keys().next_back().map(|h| (*h as f64 + 1.0) * HOUR)
}

/// gen3 `_judge`: (unearned, not measurable, harmful), three exclusive states. `presence` (the state's bound reader, or
/// none) quiets an item whose text the running commit no longer holds and re-windows a refusal whose source changed;
/// unbound or unread it reads present, and a doubt keeps the item judged.
fn judge(state: &HealState, now: f64, s: &HealSettings) -> (Vec<Row>, Vec<Row>, Vec<Row>) {
    let since = now - s.window_days * DAY;
    let presence = state.presence.as_deref();
    let look = |item: &str, last: Option<f64>| presence.map_or(sources::Look::Present, |p| p.look(item, last));
    let (mut out, mut blind, mut harmful, mut pinned) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    for (item, c) in &state.checks {
        let row = check_row(item, c, since);
        if row.drift >= s.check_drift_fires && row.real <= s.check_real_max {
            // PENDING and `gone` hold the row back; present and `since` (a refusal's shape changed) still convict.
            if matches!(look(item, None), sources::Look::Present | sources::Look::Since { .. }) {
                out.push(row);
            }
        }
    }
    for (rule, r) in &state.rules {
        let row = rule_row(rule, r, since);
        if row.fires == 0 {
            continue;
        }
        if row.pinned {
            if row.helped == 0 && row.harm == 0 {
                pinned.push(row);
            }
            continue;
        }
        let fires = row.fires as f64;
        let mut ok = if row.kind == "rule" {
            row.fires >= s.rule_min_fires && row.helped == 0 && row.harm == 0 && row.legit as f64 / fires >= s.rule_legit_share
        } else {
            row.fires >= s.refusal_min_fires && row.legit.saturating_add(row.unmeasured) as f64 / fires > s.refusal_legit_share
        };
        let mut judged = row;
        if ok && judged.kind == "refusal" {
            // gen3: a refusal is judged on the fires its PRESENT source shape drew once presence names a change.
            match look(rule, last_fire(&r.lfires)) {
                sources::Look::Pending | sources::Look::Gone(_) => ok = false,
                sources::Look::Since { since: changed, .. } if changed > since => {
                    let mut again = rule_row(rule, r, changed);
                    again.changed = Some(changed);
                    ok = again.fires >= s.refusal_min_fires
                        && again.legit.saturating_add(again.unmeasured) as f64 / again.fires.max(1) as f64
                            > s.refusal_legit_share;
                    judged = again;
                }
                _ => {}
            }
        }
        if ok {
            out.push(judged);
        } else if judged.kind == "rule" && judged.harm > 0 {
            harmful.push(judged);
        } else if judged.kind == "rule" && judged.fires >= s.rule_min_fires && judged.helped == 0 && judged.harm == 0 && judged.unmeasured > 0 {
            blind.push(judged);
        }
    }
    let (turns, over) = (sum(&state.pinned_turns, since), sum(&state.pinned_overflow, since));
    let held = sum(&state.pinned_held, since);
    if !pinned.is_empty() && turns >= s.rule_min_fires && over as f64 / turns as f64 >= s.pinned_overflow_share {
        pinned.sort_by(|a, b| b.fires.cmp(&a.fires).then_with(|| a.item.cmp(&b.item)));
        out.push(Row {
            item: "pinned-lane".into(),
            kind: "rule",
            fires: over,
            turns,
            rules: pinned,
            held,
            legit: over,
            forces: vec!["pinned".into()],
            pinned: true,
            ..Row::default()
        });
    }
    out.sort_by(|a, b| {
        rank(a.kind)
            .cmp(&rank(b.kind))
            .then_with(|| b.drift.saturating_add(b.fires).cmp(&a.drift.saturating_add(a.fires)))
            .then_with(|| a.item.cmp(&b.item))
    });
    blind.sort_by(|a, b| rank(a.kind).cmp(&rank(b.kind)).then_with(|| b.fires.cmp(&a.fires)).then_with(|| a.item.cmp(&b.item)));
    harmful.sort_by(|a, b| rank(a.kind).cmp(&rank(b.kind)).then_with(|| b.harm.cmp(&a.harm)).then_with(|| a.item.cmp(&b.item)));
    (out, blind, harmful)
}

/// gen3 `bar_owner`'s answer: the seat a drift-bar flag goes to, or PENDING while the test's file is unread at the
/// running commit (gen5 mounts no `episodes` projection, so gen3's keeper-episode arm reads None and falls back).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BarOwner {
    Pending,
    Seat { seat: String, why: Option<String> },
    /// No declaration and no episode: the caller falls back to the lead.
    None,
}

/// gen3 `bar_owner(item, presence, episodes)`: the test's declared owner seat, else the lead (no episodes projection).
pub fn bar_owner(item: &str, presence: Option<&sources::Presence>) -> BarOwner {
    let Some(presence) = presence else { return BarOwner::None };
    match presence.owner(item) {
        sources::OwnerAnswer::Pending => BarOwner::Pending,
        sources::OwnerAnswer::Seat(seat) => BarOwner::Seat { seat, why: Some("declared in the test's own source".into()) },
        sources::OwnerAnswer::NoSeat => BarOwner::None,
    }
}

/// gen3 `bar_window`: the fixed, tiled drift-bar window `now` falls in, from the epoch.
pub fn bar_window(now: f64, window_days: f64) -> (f64, f64) {
    let width = window_days * DAY;
    let start = (now / width).floor() * width;
    (start, start + width)
}

/// gen3 `over_bar`: checks with `heal.drift_bar.fires` drift episodes in the current fixed window.
fn over_bar(state: &HealState, now: f64, s: &HealSettings) -> (Vec<Row>, f64) {
    let (start, end) = bar_window(now, s.drift_bar_window_days);
    let mut out = Vec::new();
    for (item, c) in &state.checks {
        let n = sum(&c.drift_episodes, start);
        if n >= s.drift_bar_fires {
            out.push(Row { drift: n, ..check_row(item, c, start) });
        }
    }
    out.sort_by(|a, b| b.drift.cmp(&a.drift).then_with(|| a.item.cmp(&b.item)));
    (out, end)
}

/// The mean measured cost of a run of lands: test seconds, modules, hub cpu seconds and how many lands.
struct Mean {
    test_s: Option<f64>,
    modules: Option<f64>,
    cpu_s: Option<f64>,
    lands: usize,
}

/// gen3 `stakes`: the mean cost of the last `n` lands carrying one and of the `n` before them.
fn stakes(state: &HealState, n: i64) -> (Option<Mean>, Option<Mean>) {
    let measured: Vec<&Land> = state.lands.iter().filter(|x| truthy(Some(&x.cost))).collect();
    let mean = |rows: &[&Land]| {
        if rows.is_empty() {
            return None;
        }
        let avg = |k: &str| {
            let vals: Vec<f64> = rows
                .iter()
                .filter_map(|r| match r.cost.get(k) {
                    Some(Value::Bool(b)) => Some(f64::from(u8::from(*b))),
                    Some(v) => v.as_f64(),
                    None => None,
                })
                .collect();
            (!vals.is_empty()).then(|| vals.iter().sum::<f64>() / vals.len() as f64)
        };
        Some(Mean { test_s: avg("test_s"), modules: avg("modules"), cpu_s: avg("cpu_s"), lands: rows.len() })
    };
    let take = usize::try_from(n).unwrap_or(0);
    let len = measured.len();
    let r0 = len.saturating_sub(take);
    let b0 = r0.saturating_sub(take);
    (mean(&measured[r0..]), mean(&measured[b0..r0]))
}

fn hm(at: Option<f64>) -> String {
    at.filter(|t| *t != 0.0).map_or("?".into(), clock_day_hm)
}

/// Python's `"%g" % v`.
pub fn g(v: f64) -> String {
    if v == 0.0 || !v.is_finite() {
        return if v == 0.0 { "0".into() } else { v.to_string() };
    }
    let sci = format!("{v:.5e}");
    let (mant, exp) = sci.split_once('e').unwrap_or((&sci, "0"));
    let exp: i32 = exp.parse().unwrap_or(0);
    let trim = |s: &str| if s.contains('.') { s.trim_end_matches('0').trim_end_matches('.').to_string() } else { s.to_string() };
    if (-4..6).contains(&exp) {
        trim(&format!("{:.*}", (5 - exp) as usize, v))
    } else {
        format!("{}e{}{:02}", trim(mant), if exp < 0 { '-' } else { '+' }, exp.abs())
    }
}

fn forces(row: &Row) -> String {
    row.forces.join("/")
}

/// gen3 `describe`: one line of evidence for an unearned or harmful item.
fn describe(row: &Row) -> String {
    if row.item == "pinned-lane" {
        let rules: Vec<String> = row
            .rules
            .iter()
            .map(|r| format!("{} {}", r.item.split_once(':').map_or(r.item.as_str(), |(_, b)| b), r.fires))
            .collect();
        return format!(
            "pinned-lane: the pinned set does not fit the inject cap on {} of {} measured turns ({} more turns held the rules in context, which is the dedup and not the cap); {} pinned rules whose help is UNMEASURED, not zero (calibrate labels no pinned fire): {}",
            row.fires, row.turns, row.held, row.rules.len(), rules.join(", ")
        );
    }
    if row.kind == "check" {
        let is_drift = |f: &&Map<String, Value>| f.get("verdict").and_then(Value::as_str) == Some("DRIFT");
        let fix = row.fixes.iter().rfind(is_drift).or(row.fixes.last());
        let tail = fix.map_or(String::new(), |fix| {
            let s = |k: &str| fix.get(k).map(py_str).unwrap_or_default();
            let commits: Vec<&Value> = fix.get("commits").and_then(Value::as_array).into_iter().flatten().collect();
            let shas: Vec<String> = commits.iter().take(3).map(|c| head(&c.get("sha").map(py_str).unwrap_or_default(), 10)).collect();
            let subject = commits.first().map(|c| head(&c.get("subject").map(py_str).unwrap_or_default(), 60)).unwrap_or_default();
            let words = |k: &str| {
                let w: Vec<String> = fix.get(k).and_then(Value::as_array).into_iter().flatten().map(py_str).collect();
                if w.is_empty() { "?".into() } else { w.join(" ") }
            };
            format!(
                "; {} fix of {} fires: {} ({}), red from {}, lanes that made it {}, fixed it {}",
                s("verdict"),
                int(fix.get("fires")),
                if shas.is_empty() { "-".into() } else { shas.join(",") },
                if subject.is_empty() { "no commit".into() } else { subject },
                head(&s("first_tip"), 10),
                words("made_by"),
                words("fixed_by")
            )
        });
        let red = row.open.map_or(String::new(), |since| format!(", red now since {}", hm(Some(since))));
        return format!("{}: {} red fires, {} of them drift, {} real catches{red}{tail}", row.item, row.fires, row.drift, row.real);
    }
    // gen3: a refusal or rule re-judged on its present source shape names when that shape began.
    let changed = row.changed.map_or(String::new(), |at| format!(" since its source changed {}", hm(Some(at))));
    if row.kind == "refusal" {
        return format!(
            "{} ({}): {} fires, {} went on unchanged ({} MEASURED, {} INFERRED), {} helped, {} harmful-miss{changed}",
            row.item,
            forces(row),
            row.fires,
            row.legit.saturating_add(row.unmeasured),
            row.legit,
            row.unmeasured,
            row.helped,
            row.harm
        );
    }
    format!(
        "{} ({}): {} fires, {} went on unchanged, {} helped, {} harmful-miss{changed}",
        row.item,
        forces(row),
        row.fires,
        row.legit,
        row.helped,
        row.harm
    )
}

/// gen3 `describe_unmeasured`: a rule the classifier could not see, never printed as a wasted rule.
fn describe_unmeasured(row: &Row) -> String {
    format!(
        "{} ({}): {} fires, {} helped, {} harmful-miss, {} unchanged but INFERRED (the classifier could not see the rule's effect: a rule that changes behaviour rather than text always reads this way) -- NOT MEASURABLE, not a wasted rule",
        row.item,
        forces(row),
        row.fires,
        row.helped,
        row.harm,
        row.unmeasured
    )
}

/// gen3 `unmeasured_record_summary`: the record's own line, or None when there is no record to read.
pub fn unmeasured_record_summary(path: Option<&Path>, faults: &[String]) -> Option<String> {
    let doc = path
        .and_then(|p| fleetd_infra::fs::read_regular(p).ok())
        .and_then(|b| fleetd_infra::json::decode::<Value>(&b).ok())?;
    if !matches!(doc.get("v").and_then(Value::as_i64), Some(1 | 2)) {
        return None;
    }
    let rows = doc.get("rows")?.as_object()?;
    let broken = if faults.is_empty() { String::new() } else { format!(" -- MEASUREMENT BLIND, not quiet rules: {}", faults.join("; ")) };
    if rows.is_empty() {
        return Some(format!("not-measurable record: 0 rules (every one now measured or gone){broken}"));
    }
    let first = |r: &Value| r.get("first_seen").and_then(Value::as_f64).unwrap_or(0.0);
    let item = |r: &Value| r.get("item").map(py_str).unwrap_or_default();
    let oldest = rows.values().min_by(|a, b| first(a).total_cmp(&first(b)).then_with(|| item(a).cmp(&item(b))))?;
    Some(format!(
        "not-measurable record: {} rule(s), oldest {} blind since {} ({} fires); read it at {}{broken}",
        rows.len(),
        oldest.get("item").map_or("None".into(), py_str),
        hm(oldest.get("first_seen").and_then(Value::as_f64)),
        int(oldest.get("fires")),
        path.map_or("memory only".into(), |p| p.display().to_string())
    ))
}

/// What the kernel lends the readout beyond the projection: the open heal obligations' lines, the not-measurable
/// record's path, and the loops' own readout (None while loops is not mounted).
#[derive(Default)]
pub struct Around {
    pub obligations: Vec<String>,
    pub record: Option<std::path::PathBuf>,
    pub loops: Option<Vec<String>>,
}

/// gen3 `query`: `fleet q heal [--all] [--top N]`. A `--top` that is not a number answers gen3's exception line.
pub fn query(state: &HealState, args: &[String], now: f64, s: &HealSettings, around: Around) -> Result<Vec<String>, String> {
    let since = now - s.window_days * DAY;
    let (rows, blind, bad) = judge(state, now, s);
    let top = match args.iter().position(|a| a == "--top") {
        None => 15,
        Some(i) => {
            let word = args.get(i + 1).ok_or("IndexError: list index out of range")?;
            word.trim().parse::<i64>().map_err(|_| format!("ValueError: invalid literal for int() with base 10: '{word}'"))?
        }
    };
    let take = |n: usize| if top >= 0 { (top as usize).min(n) } else { n.saturating_sub(top.unsigned_abs() as usize) };
    let (recent, before) = stakes(state, s.stake_lands);
    let cost = |m: &Option<Mean>| match m {
        None => "UNKNOWN (no land row carries a cost yet)".to_string(),
        Some(m) => {
            let f = |v: Option<f64>, p: usize| v.map_or("?".into(), |v| format!("{v:.p$}"));
            format!("test {} s, {} modules, hub cpu {} s ({} lands)", f(m.test_s, 0), f(m.modules, 0), f(m.cpu_s, 1), m.lands)
        }
    };
    let count = |k: &str| rows.iter().filter(|r| r.kind == k).count();
    let mut out = vec![
        format!(
            "self-healing over {}d: {} unearned (checks {}, rules {}, refusals {}); {} not measurable; {} harmful; {} open obligation(s)",
            g(s.window_days),
            rows.len(),
            count("check"),
            count("rule"),
            count("refusal"),
            blind.len(),
            bad.len(),
            around.obligations.len()
        ),
        format!("land cost, last {0} lands: {1}; the {0} before: {2}", s.stake_lands, cost(&recent), cost(&before)),
    ];
    let census: Vec<Row> =
        state.rules.iter().filter(|(_, r)| sum(&r.harm, since) > 0).map(|(rule, r)| rule_row(rule, r, since)).collect();
    let heal_read = |name: &str| ["labels", "inject", "inject.1"].contains(&name);
    let faults: Vec<String> = state
        .sources
        .iter()
        .filter(|r| heal_read(&r.name) || r.name == "keeper-logs")
        .filter_map(|r| r.why.as_ref().map(|why| format!("{}: {why}", r.name)))
        .collect();
    let coverage = if faults.is_empty() { String::new() } else { format!("UNKNOWN ({}); observed ", faults.join("; ")) };
    let skips: Vec<String> = state
        .sources
        .iter()
        .filter(|r| heal_read(&r.name) && r.skipped > 0)
        .map(|r| format!("{}: {} row(s) skipped ({})", r.name, r.skipped, r.skip_why.as_deref().unwrap_or("None")))
        .collect();
    out.push(format!(
        "harmful-miss evidence: {coverage}{} label(s) across {} rule(s){}",
        census.iter().map(|r| r.harm).fold(0i64, i64::saturating_add),
        census.len(),
        if skips.is_empty() { String::new() } else { format!("; at least this many: {}", skips.join("; ")) }
    ));
    out.push("unearned:".into());
    out.extend(rows[..take(rows.len())].iter().map(|r| format!("  {}", describe(r))));
    if !bad.is_empty() {
        out.push("harmful (measured, and measured BAD: a correction it should have caught and did not; NOT unearned, NOT unmeasured):".into());
        out.extend(bad[..take(bad.len())].iter().map(|r| format!("  {}", describe(r))));
    }
    if !blind.is_empty() {
        out.push("not measurable (fires, but the classifier cannot see the rule's effect; NOT a wasted rule):".into());
        out.extend(blind[..take(blind.len())].iter().map(|r| format!("  {}", describe_unmeasured(r))));
    }
    if let Some(said) = unmeasured_record_summary(around.record.as_deref(), &faults) {
        out.push(format!("  {said}"));
    }
    let (bar, bar_end) = over_bar(state, now, s);
    out.push(format!(
        "drift bar over {}d to {} (fires >= {}): {} test(s) past it",
        g(s.drift_bar_window_days),
        hm(Some(bar_end)),
        s.drift_bar_fires,
        bar.len()
    ));
    out.extend(bar[..take(bar.len())].iter().map(|r| format!("  {}: drift {}", r.item, r.drift)));
    if args.iter().any(|a| a == "--all") {
        out.push("checks that went red in the window:".into());
        for (item, c) in &state.checks {
            let r = check_row(item, c, since);
            if r.fires > 0 {
                let red = if r.open.is_some() { ", red now" } else { "" };
                out.push(format!("  {item}: {} fires, drift {}, real {}, no fix {}{red}", r.fires, r.drift, r.real, r.none));
            }
        }
    }
    if around.obligations.is_empty() {
        out.push("open obligations: none".into());
    } else {
        out.push("open obligations:".into());
        out.extend(around.obligations.iter().map(|l| format!("  {l}")));
    }
    let lands: Vec<&Land> = state.lands.iter().filter(|x| truthy(Some(&x.cost))).collect();
    if !lands.is_empty() {
        out.push("stakes (newest lands):".into());
        for x in &lands[lands.len().saturating_sub(8)..] {
            let by = if truthy(Some(&x.by)) { py_str(&x.by) } else { "-".into() };
            let cost = fleetd_infra::pyjson::dumps_value(&x.cost, None, true);
            out.push(format!("  {} {} @{by} {cost}", hm(Some(x.at)), head(&x.sha, 10)));
        }
    }
    out.extend(around.loops.unwrap_or_default());
    Ok(out)
}

fleetd_infra::heap_size!(Check; fires, drift, real, none, drift_episodes, fixes);
fleetd_infra::heap_size!(Rule; fires, lfires, legit, unmeasured, helped, harm, cells, forces);
fleetd_infra::heap_size!(Land; sha, by, cost);
fleetd_infra::heap_size!(SourceRead; name, why, skip_why);
fleetd_infra::heap_size!(HealState; checks, rules, lands, seen, pinned_turns, pinned_overflow, pinned_held, sources);

impl HealState {
    /// Entries for the census: checks, rules, lands and seen days.
    pub fn census_entries(&self) -> usize {
        self.checks.len() + self.rules.len() + self.lands.len() + self.seen.values().map(HashSet::len).sum::<usize>()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn expire_prunes_old_lands_and_rule_cells() {
        let mut state = HealState::default();
        let t0 = 1_764_500_000.0;
        let window_days = 7.0;
        state.apply(
            "rule.label",
            t0,
            "k1",
            &json!({"rule": "store:r", "force": "whisper", "label": "ignored", "how": "MEASURED", "cell": ["old", "cell"]}),
            window_days,
        );
        state.apply(
            "land.cost",
            t0,
            "l1",
            &json!({"sha": "1111111111111111111111111111111111111111", "by": "seat-a", "cost": {"test_s": 10}}),
            window_days,
        );
        let t1 = t0 + 10.0 * DAY;
        state.apply(
            "rule.label",
            t1,
            "k2",
            &json!({"rule": "store:r", "force": "whisper", "label": "ignored", "how": "MEASURED", "cell": ["new", "cell"]}),
            window_days,
        );
        state.apply(
            "land.cost",
            t1,
            "l2",
            &json!({"sha": "2222222222222222222222222222222222222222", "by": "seat-b", "cost": {"test_s": 20}}),
            window_days,
        );
        assert_eq!(state.lands.len(), 1, "expired land was not pruned: {:?}", state.lands);
        assert_eq!(state.lands[0].sha, "2222222222222222222222222222222222222222");
        let r = &state.rules["store:r"];
        assert!(!r.cells.contains_key("old cell"), "expired cell remained in Rule::cells: {:?}", r.cells);
        assert!(r.cells.contains_key("new cell"));
    }
}

#[cfg(test)]
mod hardening_w2_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn heal_apply_handles_extreme_negative_timestamp_without_overflow() {
        let mut state = HealState::default();
        state.apply("check.outcome", 1_764_500_000.0, "k1", &json!({"red": {"c1": 1}}), 7.0);
        state.apply("check.outcome", -1e20, "k2", &json!({"red": {"c1": 1}}), 7.0);
        assert!(state.checks.contains_key("c1"));
    }

    #[test]
    fn heal_query_handles_i64_min_stake_lands_and_extreme_fires() {
        let mut state = HealState::default();
        let t0 = 1_764_500_000.0;
        state.apply(
            "check.fixed",
            t0,
            "k1",
            &json!({"item": "chk.a", "verdict": "DRIFT", "fires": i64::MAX}),
            7.0,
        );
        state.apply(
            "check.fixed",
            t0 + 1.0,
            "k2",
            &json!({"item": "chk.a", "verdict": "DRIFT", "fires": 10}),
            7.0,
        );
        state.apply(
            "check.fixed",
            t0 + 2.0,
            "k3",
            &json!({"item": "chk.b", "verdict": "DRIFT", "fires": i64::MIN}),
            7.0,
        );
        state.apply(
            "land.cost",
            t0,
            "l1",
            &json!({"sha": "1111111111111111111111111111111111111111", "by": "seat-a", "cost": {"test_s": 5}}),
            7.0,
        );
        let mut s = HealSettings::from_values(&Map::new());
        s.stake_lands = i64::MIN;
        s.check_drift_fires = i64::MIN;
        let out = query(&state, &[], t0 + 10.0, &s, Around::default()).unwrap();
        assert!(!out.is_empty());
    }
}
