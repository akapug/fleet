
use crate::health_passes::clock_day_hm;
use crate::tails::{py_str, truthy};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex};

mod mount;
mod sources;
pub use mount::{mount, Door, Lead};
pub use sources::{Look, Presence};

const HOUR: f64 = 3600.0;
const DAY: f64 = 86_400.0;
pub const PREFIX: &str = "unearned-check/";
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

/// One heal source's read as the readout names it: its fault and the rows it skipped.
#[derive(Clone, Debug, Default)]
pub struct SourceRead {
    pub name: String,
    pub why: Option<String>,
    pub skipped: u64,
    pub skip_why: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub struct HealState {
    rules: BTreeMap<String, Rule>,
    seen: BTreeMap<i64, HashSet<String>>,
    pinned_turns: Bucket,
    pinned_overflow: Bucket,
    pinned_held: Bucket,
    expired: i64,
    pub sources: Vec<SourceRead>,
    pub presence: Option<Arc<sources::Presence>>,
}

#[derive(Clone, Debug)]
pub struct HealSettings {
    pub window_days: f64,
    pub rule_min_fires: i64,
    pub rule_legit_share: f64,
    pub refusal_min_fires: i64,
    pub refusal_legit_share: f64,
    pub pinned_overflow_share: f64,
    pub max_open: usize,
    pub answer_hours: f64,
    pub answer_text: String,
    pub lead_seat: String,
    /// The git pathspecs a refusal's opening words are searched in at the running commit.
    pub guard_source_paths: Vec<String>,
}

/// Minimum fires on a rule before heal judges its legitimate share.
const RULE_MIN_FIRES: i64 = 5;
/// Minimum fires on a refusal before heal judges its legitimate share.
const REFUSAL_MIN_FIRES: i64 = 5;
/// Legitimate-override share threshold for a refusal.
const REFUSAL_LEGIT_SHARE: f64 = 0.5;
/// Overflow share threshold for the pinned lane.
const PINNED_OVERFLOW_SHARE: f64 = 0.05;
/// Git pathspecs searched for a refusal's opening words at the running commit.
const GUARD_SOURCE_PATHS: &[&str] = &["*.py", "*.go", ":(exclude)tests/**", ":(exclude)staging/**", ":(exclude)*_test.go"];

/// The heal settings as they stand at each read, bound at mount (`HealSettings::now`).
pub(crate) type HealNow = Arc<dyn Fn() -> HealSettings + Send + Sync>;

impl HealSettings {
    /// The settings now. `window_days` narrows at once and widens at the next start: the tails that fed the fold read no
    /// row further back than the start's window.
    pub(crate) fn now(live: &crate::settings::Live, start: &crate::settings::Settings) -> HealSettings {
        let mut s = HealSettings::from_values(&live.now().values);
        s.window_days = s.window_days.min(start.heal_window.as_secs_f64() / 86_400.0);
        s
    }

    pub fn from_values(values: &Map<String, Value>) -> HealSettings {
        HealSettings {
            window_days: 7.0,
            rule_min_fires: RULE_MIN_FIRES,
            rule_legit_share: 1.0,
            refusal_min_fires: REFUSAL_MIN_FIRES,
            refusal_legit_share: REFUSAL_LEGIT_SHARE,
            pinned_overflow_share: PINNED_OVERFLOW_SHARE,
            max_open: 10,
            answer_hours: 24.0,
            answer_text: "24".to_owned(),
            lead_seat: fleetd_infra::settings_until::over(values, "heal.lead_seat", crate::settings::now_secs())
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            guard_source_paths: GUARD_SOURCE_PATHS.iter().map(|s| (*s).to_owned()).collect(),
        }
    }
}

fn legit(force: &str, label: &str) -> bool {
    match force {
        "whisper" | "steer" => label == "ignored" || label == "overridden-legitimately",
        "block" => label == "overridden-legitimately",
        _ => false,
    }
}

impl HealState {
    fn expire(&mut self, hour: i64, window_days: f64) {
        let cut = hour.saturating_sub((window_days * 24.0).trunc() as i64).saturating_sub(1);
        self.seen = self.seen.split_off(&cut);
        let since = cut as f64 * HOUR;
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
    }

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
            _ => {}
        }
    }
}

#[derive(Clone, Debug, Default)]
struct Row {
    item: String,
    kind: &'static str,
    fires: i64,
    legit: i64,
    unmeasured: i64,
    helped: i64,
    harm: i64,
    forces: Vec<String>,
    pinned: bool,
    turns: i64,
    held: i64,
    rules: Vec<Row>,
    /// A rule's cells that fired it in the window, most first: (fires, cell).
    cells: Vec<(i64, String)>,
    /// The earliest counted hour at or past the window's start across a rule's buckets: when its record begins.
    since: Option<f64>,
    changed: Option<f64>,
}

fn rank(kind: &str) -> u8 {
    match kind {
        "refusal" => 0,
        _ => 1,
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

fn last_fire(bucket: &Bucket) -> Option<f64> {
    bucket.keys().next_back().map(|h| (*h as f64 + 1.0) * HOUR)
}

fn judge(state: &HealState, now: f64, s: &HealSettings) -> (Vec<Row>, Vec<Row>, Vec<Row>) {
    let since = now - s.window_days * DAY;
    let presence = state.presence.as_deref();
    let look = |item: &str, last: Option<f64>| presence.map_or(sources::Look::Present, |p| p.look(item, last));
    let (mut out, mut blind, mut harmful, mut pinned) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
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
            .then_with(|| b.fires.cmp(&a.fires))
            .then_with(|| a.item.cmp(&b.item))
    });
    blind.sort_by(|a, b| rank(a.kind).cmp(&rank(b.kind)).then_with(|| b.fires.cmp(&a.fires)).then_with(|| a.item.cmp(&b.item)));
    harmful.sort_by(|a, b| rank(a.kind).cmp(&rank(b.kind)).then_with(|| b.harm.cmp(&a.harm)).then_with(|| a.item.cmp(&b.item)));
    (out, blind, harmful)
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
    let count = |k: &str| rows.iter().filter(|r| r.kind == k).count();
    let mut out = vec![format!(
        "self-healing over {}d: {} unearned (rules {}, refusals {}); {} not measurable; {} harmful; {} open obligation(s)",
        g(s.window_days),
        rows.len(),
        count("rule"),
        count("refusal"),
        blind.len(),
        bad.len(),
        around.obligations.len()
    )];
    let census: Vec<Row> =
        state.rules.iter().filter(|(_, r)| sum(&r.harm, since) > 0).map(|(rule, r)| rule_row(rule, r, since)).collect();
    let heal_read = |name: &str| ["labels", "inject", "inject.1"].contains(&name);
    let faults: Vec<String> = state
        .sources
        .iter()
        .filter(|r| heal_read(&r.name))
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
    if around.obligations.is_empty() {
        out.push("open obligations: none".into());
    } else {
        out.push("open obligations:".into());
        out.extend(around.obligations.iter().map(|l| format!("  {l}")));
    }
    out.extend(around.loops.unwrap_or_default());
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn expire_prunes_old_rule_cells() {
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
        let t1 = t0 + 10.0 * DAY;
        state.apply(
            "rule.label",
            t1,
            "k2",
            &json!({"rule": "store:r", "force": "whisper", "label": "ignored", "how": "MEASURED", "cell": ["new", "cell"]}),
            window_days,
        );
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
        state.apply(
            "rule.label",
            1_764_500_000.0,
            "k1",
            &json!({"rule": "store:r1", "force": "whisper", "label": "ignored", "how": "MEASURED"}),
            7.0,
        );
        state.apply(
            "rule.label",
            -1e20,
            "k2",
            &json!({"rule": "store:r1", "force": "whisper", "label": "ignored", "how": "MEASURED"}),
            7.0,
        );
        assert!(state.rules.contains_key("store:r1"));
    }

    #[test]
    fn heal_query_handles_i64_min_rule_min_fires() {
        let mut state = HealState::default();
        let t0 = 1_764_500_000.0;
        state.apply(
            "rule.label",
            t0,
            "k1",
            &json!({"rule": "store:r1", "force": "whisper", "label": "ignored", "how": "MEASURED"}),
            7.0,
        );
        let mut s = HealSettings::from_values(&Map::new());
        s.rule_min_fires = i64::MIN;
        let out = query(&state, &[], t0 + 10.0, &s, Around::default()).unwrap();
        assert!(!out.is_empty());
    }
}
