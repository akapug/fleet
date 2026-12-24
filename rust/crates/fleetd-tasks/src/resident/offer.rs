//! What a fleet program may ask a seat to take: the one answer the idle-lane offer (resident/lanecap) and the lane-fill sample
//! (fleetd-front) both read.
//!
//! THE CLASS: an offer named rows nobody could take, one of them waiting on a customer for five more days. A seat that
//! cannot take what it is offered learns to ignore the offer.
//!
//! A ROW is held out ([`held_out_why`]) while the door, a stand-down, its own moved clock, a blocker, a named person or
//! the owner holds it: it is work for no seat.
//! A SEAT is refused a row ([`Rules::refusal`]) it reviews, one that needs a strong family, and, while an order keeps its
//! family advisory (`bones.idleseat.advisory_modes`), any row but a read-only one.

use fleetd_infra::regex::Regex;
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Families an order keeps advisory at a capacity mode, words `<family>=<MODE>[+<MODE>]`; empty is no such order.
pub const ADVISORY_KEY: &str = "bones.idleseat.advisory_modes";
pub const ADVISORY_DEFAULT: [&str; 1] = ["codex=SIP"];
/// The mode word of a pool whose mode did not read.
pub const UNREAD: &str = "UNKNOWN";
/// Shipped default for `owner_asks.ask_pattern` (matches `shipped_fleet.json` and `fleetd-planner/src/settings.rs`).
pub const ASK_PATTERN_DEFAULT: &str = r"(?i)\b(?:owner (?:decides|to decide|will decide|must decide|has to decide)|open owner decisions?|pending (?:the )?owner|awaiting (?:the )?owner|needs? (?:an |the )?owner(?:'s)? (?:decision|ruling|call))\b";

pub type RowMap = BTreeMap<String, Arc<Map<String, Value>>>;

/// How a seat stands to its budget now, as duty 10 reads it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Stance {
    /// Its record's family word, and the pool name that word maps to (`capacity.provider_families`).
    pub family: Option<String>,
    pub pool: Option<String>,
    /// The capacity mode of the pool it draws; None: no mode row reads its family. [`UNREAD`] when it did not read.
    pub mode: Option<String>,
}

/// `owner_asks.ask_pattern` as the settings catalog resolves it.
pub type AskPattern = Arc<dyn Fn() -> Option<String> + Send + Sync>;

/// The rules an offer is judged by, read once a pass.
pub struct Rules {
    strong: Vec<String>,
    advisory: Vec<(String, Vec<String>)>,
    lift_s: f64,
    owner: String,
    owner_phrases: Vec<String>,
    ask: Option<Regex>,
    records_dir: Option<PathBuf>,
    fresh_start_drain_h: f64,
}

impl Rules {
    pub fn of(v: &Map<String, Value>, ask_pattern: Option<&str>) -> Result<Rules, String> {
        use crate::settings::list;
        let advisory = list(v, ADVISORY_KEY, &ADVISORY_DEFAULT)?.iter().filter_map(|w| {
            let (family, modes) = w.split_once('=')?;
            Some((family.trim().to_owned(), modes.split('+').map(|m| m.trim().to_owned()).filter(|m| !m.is_empty()).collect()))
        }).collect();
        Ok(Rules {
            strong: list(v, "places.strong_families", &["claude", "codex"])?,
            advisory,
            lift_s: super::idleassigned::standdown_lift_s(v),
            owner: fleetd_infra::owner_wait::owner_name(v),
            owner_phrases: list(v, super::ownerwait::PHRASES, fleetd_infra::owner_wait::DEFAULT_PHRASES)?,
            ask: ask_pattern.and_then(|p| fleetd_infra::regex::python(p).ok()),
            records_dir: None,
            fresh_start_drain_h: fleetd_seats::relaunchqueue::fresh_start_drain_h(v),
        })
    }

    /// Build [`Rules`] from a settings map without failing on unrelated malformed settings, using `ask_pattern`
    /// (falling back to `owner_asks.ask_pattern` in `v`, then [`ASK_PATTERN_DEFAULT`]).
    pub fn of_values(v: &Map<String, Value>, ask_pattern: Option<&str>) -> Rules {
        let pat = ask_pattern
            .or_else(|| v.get("owner_asks.ask_pattern").and_then(Value::as_str))
            .unwrap_or(ASK_PATTERN_DEFAULT);
        let ask = (!pat.is_empty()).then(|| fleetd_infra::regex::python(pat).ok()).flatten();
        Self::of_values_with_ask(v, ask)
    }

    /// Build [`Rules`] from a settings map with an already-compiled `owner_asks.ask_pattern` regex (for `lanefill_read_seat`).
    pub fn of_values_with_ask(v: &Map<String, Value>, ask: Option<Regex>) -> Rules {
        use crate::settings::list;
        let advisory = list(v, ADVISORY_KEY, &ADVISORY_DEFAULT).unwrap_or_default().iter().filter_map(|w| {
            let (family, modes) = w.split_once('=')?;
            Some((family.trim().to_owned(), modes.split('+').map(|m| m.trim().to_owned()).filter(|m| !m.is_empty()).collect()))
        }).collect();
        let strong = list(v, "places.strong_families", &["claude", "codex"])
            .unwrap_or_else(|_| vec!["claude".into(), "codex".into()]);
        let owner_phrases = list(v, super::ownerwait::PHRASES, fleetd_infra::owner_wait::DEFAULT_PHRASES)
            .unwrap_or_else(|_| fleetd_infra::owner_wait::DEFAULT_PHRASES.iter().map(|s| (*s).to_owned()).collect());
        Rules {
            strong,
            advisory,
            lift_s: super::idleassigned::standdown_lift_s(v),
            owner: fleetd_infra::owner_wait::owner_name(v),
            owner_phrases,
            ask,
            records_dir: None,
            fresh_start_drain_h: fleetd_seats::relaunchqueue::fresh_start_drain_h(v),
        }
    }

    /// Build [`Rules`] from the stat-cached live settings at `root`.
    pub fn of_root(root: &std::path::Path) -> Rules {
        let v = super::values_arc(root);
        Self::of_values(&v, None).with_global(root)
    }

    /// Bind the fleet global dir whose `fleetd-front/seats` holds queued relaunch records.
    pub fn with_global(mut self, root: &Path) -> Self {
        self.records_dir = Some(root.join("fleetd-front/seats"));
        self
    }

    /// Bind a custom seat records dir (for callers that already resolved `planner.front_seats_dir`).
    pub fn with_records_dir(mut self, dir: PathBuf) -> Self {
        self.records_dir = Some(dir);
        self
    }

    /// Override the stand-down principal-lift bound (for callers carrying a `Timing` override).
    pub fn with_lift_s(mut self, lift_s: f64) -> Self {
        self.lift_s = lift_s;
        self
    }

    /// Why `seat` must not be asked for new helper work at `now` (queued fresh start inside its hours bound),
    /// via the one reader [`fleetd_seats::relaunchqueue::fresh_start_drain`].
    pub fn seat_held_why(&self, seat: &str, now: f64) -> Option<String> {
        let dir = self.records_dir.as_deref()?;
        seat_held_out_why(dir, seat, now, self.fresh_start_drain_h)
    }

    /// The ONE judge for whether an open row may be offered or started now, shared by `rowmove::Clear::why_not_offer`,
    /// `idleassigned`, and `lanecap`: returns `Some(why)` when the row is held, blocked, claimed/dispatched, or waits
    /// on the owner; `None` when a seat may take/start it.
    pub fn why_not_offer(&self, row: &Value, now: f64) -> Option<String> {
        let map = row.as_object()?;
        crate::actuator::offer_hold(row).or_else(|| self.held_why(map, now))
    }

    /// The open rows of `rows` no seat can take at `now`.
    pub fn held_out(&self, rows: &RowMap, now: f64) -> BTreeSet<String> {
        rows.iter()
            .filter(|(_, row)| matches!(row.get("status").and_then(Value::as_str), Some("open" | "in_progress")))
            .filter(|(_, row)| self.held_why(row, now).is_some())
            .map(|(id, _)| id.clone())
            .collect()
    }

    /// Why no seat can take the open row at `now`, None when one can.
    pub fn held_why(&self, row: &Map<String, Value>, now: f64) -> Option<String> {
        let refs = row.get("refs").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str);
        if needs_person(refs.clone()) {
            return Some("it needs a person".to_owned());
        }
        if refs.into_iter().any(fleetd_infra::owner_wait::is_wait_marker) {
            return Some("it waits on the owner".to_owned());
        }
        let read = judged(row);
        held_out_why(&read, now, self.lift_s, self.ask.as_ref())
            .or_else(|| fleetd_infra::owner_wait::waits_on_owner(&read, &self.owner, &self.owner_phrases).then(|| "it waits on the owner".to_owned()))
    }

    /// Whether an order keeps a seat of this stance advisory now. A mode that did not read keeps the order in force.
    fn advisory(&self, stance: &Stance) -> bool {
        let mode = stance.mode.as_deref().unwrap_or("");
        self.advisory.iter().any(|(family, modes)| {
            [&stance.pool, &stance.family].iter().any(|f| f.as_deref().is_some_and(|f| f.eq_ignore_ascii_case(family)))
                && (mode == UNREAD || modes.iter().any(|m| m.eq_ignore_ascii_case(mode)))
        })
    }

    /// Why `seat` may not take `row`, None when it may. `stance` None: its family and mode did not read.
    pub fn refusal(&self, seat: &str, stance: Option<&Stance>, id: &str, row: &Map<String, Value>) -> Option<String> {
        let strong = stance.is_some_and(|s| [&s.pool, &s.family].iter().any(|f| {
            f.as_deref().is_some_and(|f| self.strong.iter().any(|w| w.trim().eq_ignore_ascii_case(f)))
        }));
        let refs: Vec<String> = row.get("refs").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str)
            .filter(|r| !(strong && *r == crate::places::NEEDS_STRONG)).map(str::to_owned).collect();
        if let Some(why) = shape_refusal_of(seat, id, &refs, &self.strong) {
            return Some(why);
        }
        (stance.is_some_and(|s| self.advisory(s)) && !fleetd_bones::seat_passes::lifecycle::read_only_row(row))
            .then(|| format!("{seat} is advisory only now ({ADVISORY_KEY}), and {id} is not read-only work"))
    }
}

/// Why `seat` may not take a row of these `refs`, on its shape: it is the row's reader, or the row needs a strong seat.
pub(crate) fn shape_refusal_of(seat: &str, id: &str, refs: &[String], strong_families: &[String]) -> Option<String> {
    use crate::places::{NEEDS_STRONG, READER};
    if refs.iter().any(|r| r.strip_prefix(READER) == Some(seat)) {
        return Some(format!("{seat} is {id}'s reader, so not its builder"));
    }
    if !refs.iter().any(|r| r == NEEDS_STRONG) {
        return None;
    }
    let mut strong: Vec<&str> = strong_families.iter().map(|w| w.trim()).filter(|w| !w.is_empty()).collect();
    strong.sort_unstable();
    strong.dedup();
    let named = if strong.is_empty() { "none".to_owned() } else { strong.join(", ") };
    Some(format!("{id} needs a strong seat (places.strong_families: {named}); {seat}'s family is UNKNOWN"))
}

/// Whether a row's refs keep it for a person: no seat is offered it.
pub(crate) fn needs_person<'r>(mut refs: impl Iterator<Item = &'r str>) -> bool {
    refs.any(|r| matches!(r.trim(), "needs-person" | "owner-only"))
}

/// Whether a row says what done is: a criterion, a check, or an owner-criteria goal.
pub fn has_done_criterion(rec: &Map<String, Value>) -> bool {
    use fleetd_infra::json::truthy;
    let said = |v: &Value| v.as_str().map_or_else(|| truthy(v), |t| !t.trim().is_empty());
    rec.get("criteria").and_then(Value::as_array).is_some_and(|c| c.iter().any(said))
        || ["check", "criteria_goal"].iter().any(|k| rec.get(*k).is_some_and(said))
}

/// The fields [`held_out_why`] and the owner's wait read, beside the comments.
pub(super) const READ: [&str; 12] = ["standdown", "clock_move", "due", "recheck_s", "touched", "placed", "operation_blockers", "next", "note", "observed", "labels", "waits"];

/// [`READ`], copied from an open row: its comments only when one may say BLOCKED,
/// so a pass over the whole record copies no comment history.
fn judged(row: &Map<String, Value>) -> Value {
    let mut out: Map<String, Value> = READ.iter().filter_map(|k| Some(((*k).to_owned(), row.get(*k)?.clone()))).collect();
    let marked = |c: &Value| c.get("text").and_then(Value::as_str).is_some_and(|t| t.contains("BLOCKED"));
    if let Some(comments) = row.get("comments").filter(|c| c.as_array().is_some_and(|a| a.iter().any(marked))) {
        out.insert("comments".to_owned(), comments.clone());
    }
    Value::Object(out)
}

/// The event `row` waits on, by its owner's own moved clock: a date still ahead, or an outside wait its words name. Such a row is
/// no work to start, whatever its status says.
pub fn waits_on_event(row: &Value, now: f64) -> Option<String> {
    static WAIT_RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    let because = row.pointer("/clock_move/because").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty())?;
    let cut = |s: &str| -> String { s.chars().take(120).collect() };
    if fleetd_bones::lane_passes::waits_on_own_clock(row, now) {
        return Some(format!("its owner moved its clock: {}", cut(because)));
    }
    let rx = WAIT_RE.get_or_init(|| fleetd_infra::regex::python(crate::update::WAIT_PATTERN).expect("static wait regex"));
    rx.find(because).map(|m| format!("its moved clock names an external wait: {}", cut(m.as_str().trim())))
}

pub fn seat_held_out_why(records_dir: &Path, seat: &str, now: f64, bound_h: f64) -> Option<String> {
    match fleetd_seats::relaunchqueue::fresh_start_drain(records_dir, seat, now, bound_h) {
        Some(fleetd_seats::relaunchqueue::FreshStartDrain::Draining { why, .. }) => Some(why),
        _ => None,
    }
}

pub fn held_out_why(row: &Value, now: f64, lift_s: f64, owner_ask_re: Option<&Regex>) -> Option<String> {
    let cut = |s: &str, max: usize| -> String { s.chars().take(max).collect() };
    let text = |p: &str| row.pointer(p).and_then(Value::as_str);
    if text("/placed/state") == Some("held") {
        let why = text("/placed/why").filter(|s| !s.is_empty()).unwrap_or("no reason recorded");
        return Some(format!("the door holds it: {}", cut(why, 120)));
    }
    if let Some((why, _)) = crate::actuator::standdown_hold(row, now, lift_s) {
        return Some(cut(&why, 120));
    }
    if let Some((why, false)) = crate::actuator::row_blocker(row) {
        return Some(cut(&why, 120));
    }
    if let Some(why) = waits_on_event(row, now) {
        return Some(why);
    }
    let rx = owner_ask_re?;
    [text("/note"), text("/next"), text("/observed/evidence")].into_iter().flatten().find(|t| rx.is_match(t)).map(|t| {
        let line = t.lines().find(|l| rx.is_match(l)).unwrap_or(t).trim();
        format!("its own words ask the owner: {}", cut(line, 140))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn rules(v: Value) -> Rules {
        Rules::of(v.as_object().unwrap(), Some("(?i)owner decides")).unwrap()
    }

    fn map(rows: Vec<(&str, Value)>) -> RowMap {
        rows.into_iter().map(|(id, row)| (id.to_owned(), Arc::new(row.as_object().unwrap().clone()))).collect()
    }

    fn of(pool: &str, mode: &str) -> Stance {
        Stance { family: Some(pool.into()), pool: Some(pool.into()), mode: Some(mode.into()) }
    }

    #[test]
    fn a_dated_a_persons_a_blocked_and_an_owners_row_are_held_out_and_a_free_one_is_not() {
        let rows = map(vec![
            ("dated", json!({"status": "open", "due": 900.0, "clock_move": {"because": "the customer answers then"}})),
            ("past", json!({"status": "open", "due": 90.0, "clock_move": {"because": "the build ends then"}})),
            ("person", json!({"status": "open", "refs": ["needs-person"]})),
            ("blocked", json!({"status": "open", "comments": [{"text": "BLOCKED: no key"}]})),
            ("owner", json!({"status": "open", "next": "the owner decides the name"})),
            ("stood", json!({"status": "open", "standdown": {"reason": "a refusal", "until": 900.0}})),
            ("free", json!({"status": "open", "refs": [], "due": 900.0, "comments": [{"text": "started"}]})),
        ]);
        let held: Vec<String> = rules(json!({})).held_out(&rows, 100.0).into_iter().collect();
        assert_eq!(held, ["blocked", "dated", "owner", "person", "stood"]);
    }

    #[test]
    fn a_seat_is_refused_what_its_family_or_an_order_keeps_from_it() {
        let r = rules(json!({}));
        let row = |refs: Value| json!({"refs": refs}).as_object().unwrap().clone();
        let (plain, strong) = (row(json!([])), row(json!(["needs:strong"])));
        assert_eq!(r.refusal("s", Some(&of("codex", "MIDDLE")), "task/1", &plain), None);
        assert!(r.refusal("s", Some(&of("codex", "SIP")), "task/1", &plain).unwrap().contains("advisory"));
        assert!(r.refusal("s", Some(&of("codex", UNREAD)), "task/1", &plain).is_some(), "an unread mode keeps the order in force");
        assert_eq!(r.refusal("s", Some(&of("codex", "SIP")), "task/1", &row(json!(["needs:read-only"]))), None);
        assert_eq!(r.refusal("s", Some(&of("qwen", "SIP")), "task/1", &plain), None, "the order names codex alone");
        assert_eq!(r.refusal("s", Some(&of("claude", "BURN")), "task/1", &strong), None);
        assert!(r.refusal("s", Some(&of("qwen", "BURN")), "task/1", &strong).is_some());
        assert!(r.refusal("s", None, "task/1", &strong).is_some(), "an unread family is no strong one");
        assert!(r.refusal("s", None, "task/1", &row(json!(["reader:s"]))).is_some());
        assert_eq!(rules(json!({"bones.idleseat.advisory_modes": []})).refusal("s", Some(&of("codex", "SIP")), "task/1", &plain), None);
    }
}
