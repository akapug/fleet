//! checks/budgets.json under the land door (C3, kind `duty_budgets_json`).
//!
//! Schema (the rules a composed budgets file must meet; anything not modelled refuses):
//! - S1 Inputs are the three sides of checks/budgets.json and the three sides of its companion record, the budget
//!   admissions (checks/admissions/budget/<id>.json, checks/admissions.go), each side rendered as JSONL: one admission
//!   object a line, the file's own JSON compacted (scripts/land renders it from the side's tree); without the companion
//!   the merge refuses.
//! - S2 Each side is a JSON object whose `duties` is an array of objects, each with a unique non-empty string
//!   `crate` and a non-negative integer `budget`.
//! - S0 Ours is the destination (main, or the train composed on it): what it already holds was landed and gated, so
//!   its own changes since the merge base (a fall, an edit outside duties, its record's clauses) are taken as they are
//!   and are never audited here. Only theirs, the lane, is audited (S3, S7, S8), and only its credit composes onto
//!   ours (S9, S11). Before 12-08 the door audited ours too, so a lane far behind main (main lowered fleetd-seats by
//!   375 after the lane's base) refused, and 5 of 19 budgets conflicts in 6 h (land_runs, 12-08) stayed hand conflicts.
//! - S3 Every key outside `duties` (unit, source, raise, compat_ceiling, scenarios, any other) on theirs equals the
//!   base's or ours's; ours's value stands. A spawn-budget scenario raise theirs makes is not modelled, so it refuses.
//! - S4 A duty row's fields other than `budget` are equal on every side that holds the row.
//! - S5 A row the base holds and either side drops refuses (a deletion).
//! - S6 Each side holds every admission the base holds, unchanged (an admission is a record: checks/admissions.go's
//!   ADMISSION_CHANGED). An admission reads as checks/run's budget admission: id, crate, a positive integer delta, a
//!   7-40 lowercase hex base, an optional hex migrated, a date and a why, and nothing else; a malformed one refuses. A
//!   side's own admissions are those the base lacks. A migrated one credits nothing.
//! - S7 Each side's credit for a crate is the sum of its own admissions' deltas. An id added on both sides must be the
//!   identical admission and counts once; a different admission under one id refuses. An admission theirs adds naming a
//!   crate theirs has no row for refuses.
//! - S8 If theirs holds a row, its rise over the base (from 0 for a new row) equals its credit exactly. A fall, a rise
//!   without credit, a credit without a rise, or a mismatch refuses. Ours is not audited (S0).
//! - S9 The composed budget is ours's budget plus the deltas of theirs's credited ids ours does not already hold (a
//!   theirs-only row: its own audited budget).
//! - S10 The file's layout is Python's json.dumps(indent=2), keys in their written order, with an optional single
//!   trailing newline preserved from ours (so both `json.dumps(indent=2)` and `json.dumps(indent=2) + '\n'` match);
//!   ours not already in it refuses, so the merge never rewrites bytes it did not compose. The output is ours with
//!   only changed `budget` values set and theirs-only rows appended, read and written through fleetd-infra's
//!   order-keeping pyjson; it is re-read and must equal the composed value, or it refuses.
//! - S11 The admissions and checks/budgets.json are one composed record: the composed admissions are the union of the
//!   sides (one file an id, so they never conflict), and those beyond ours's, summed per crate, equal the written
//!   budgets' rises over ours's.
//!
//! Not proved here: that a clause's base= is an ancestor of the merge base, or that the crates fit their budgets.
//! checks/run's budget check stays the mandatory proof on the composed tree before the door publishes.

use super::{MergeOutcome, Sides};
use fleetd_infra::pyjson::{self, PyJson};
use serde_json::{Map, Value};
use std::collections::{HashMap, HashSet};

const DUTIES: &str = "duties";

fn refuse(why: impl std::fmt::Display) -> MergeOutcome {
    MergeOutcome::Refused(format!("duty_budgets: {why}"))
}

/// One budget admission (checks/admissions/budget/<id>.json; the budget check's credit in checks/run).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BudgetClause {
    pub krate: String,
    pub delta: i64,
    pub base: String,
    pub id: String,
    pub migrated: Option<String>,
}

/// The fields a budget admission carries (checks/admissions.go's budget kind).
const ADMISSION_FIELDS: [&str; 7] = ["id", "crate", "delta", "base", "migrated", "date", "why"];

/// Every budget admission in a side's JSONL rendering, by id, with the JSON it was read from (the record S6 compares).
pub fn parse_budget_admissions(side: &str, text: &str) -> Result<HashMap<String, (BudgetClause, Value)>, String> {
    let mut out = HashMap::new();
    for line in text.lines().filter(|l| !l.trim().is_empty()) {
        let value: Value =
            serde_json::from_str(line).map_err(|e| format!("{side} budget admission {line:?} is not JSON: {e}"))?;
        let clause = parse_admission(&value).map_err(|e| format!("{side} budget admission {line:?}: {e}"))?;
        let id = clause.id.clone();
        if out.insert(id.clone(), (clause, value)).is_some() {
            return Err(format!("{side} holds budget admission id {id:?} twice"));
        }
    }
    Ok(out)
}

fn parse_admission(v: &Value) -> Result<BudgetClause, String> {
    let Value::Object(m) = v else {
        return Err("not a JSON object".into());
    };
    if let Some(k) = m.keys().find(|k| !ADMISSION_FIELDS.contains(&k.as_str())) {
        return Err(format!("unknown field {k:?}"));
    }
    let text = |k: &str| m.get(k).and_then(Value::as_str);
    let id = text("id").filter(|v| is_decision_id(v)).ok_or("invalid or missing id")?;
    let krate = text("crate").filter(|v| is_crate_token(v)).ok_or("invalid or missing crate")?;
    let delta = m
        .get("delta")
        .and_then(Value::as_i64)
        .filter(|d| *d > 0)
        .ok_or("invalid delta (expected a positive integer)")?;
    let base = text("base").filter(|v| is_hex_sha(v)).ok_or("invalid or missing base")?;
    let migrated = match m.get("migrated") {
        None => None,
        Some(Value::String(s)) if is_hex_sha(s) => Some(s.clone()),
        Some(_) => return Err("invalid migrated".into()),
    };
    Ok(BudgetClause { krate: krate.to_string(), delta, base: base.to_string(), id: id.to_string(), migrated })
}

fn is_hex_sha(v: &str) -> bool {
    (7..=40).contains(&v.len()) && v.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn is_crate_token(v: &str) -> bool {
    let b = v.as_bytes();
    !b.is_empty()
        && (b[0].is_ascii_lowercase() || b[0].is_ascii_digit())
        && b.iter().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'_' || *c == b'-')
}

fn is_decision_id(v: &str) -> bool {
    let b = v.as_bytes();
    (3..=64).contains(&b.len())
        && (b[0].is_ascii_lowercase() || b[0].is_ascii_digit())
        && b.iter().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'.' | b'_' | b'-'))
}

struct Budgets {
    root: Map<String, Value>,
    rows: Vec<(String, Map<String, Value>)>,
    index: HashMap<String, usize>,
}

impl Budgets {
    fn parse(side: &str, text: &str) -> Result<Self, String> {
        let root = match serde_json::from_str::<Value>(text) {
            Ok(Value::Object(m)) => m,
            Ok(_) => return Err(format!("{side} is not a JSON object")),
            Err(e) => return Err(format!("{side} invalid JSON: {e}")),
        };
        let Some(Value::Array(duties)) = root.get(DUTIES) else {
            return Err(format!("{side} has no '{DUTIES}' array"));
        };
        let (mut rows, mut index) = (Vec::new(), HashMap::new());
        for (n, row) in duties.iter().enumerate() {
            let Value::Object(row) = row else {
                return Err(format!("{side} duties[{n}] is not an object"));
            };
            let krate = match row.get("crate") {
                Some(Value::String(c)) if !c.is_empty() => c.clone(),
                _ => {
                    return Err(format!(
                        "{side} duties[{n}] has no non-empty string 'crate'"
                    ))
                }
            };
            if !matches!(row.get("budget").and_then(Value::as_u64), Some(b) if i64::try_from(b).is_ok())
            {
                return Err(format!(
                    "{side} crate {krate} has no non-negative integer 'budget'"
                ));
            }
            if index.insert(krate.clone(), rows.len()).is_some() {
                return Err(format!("{side} names crate {krate} twice"));
            }
            rows.push((krate, row.clone()));
        }
        Ok(Self { root, rows, index })
    }

    fn row(&self, krate: &str) -> Option<&Map<String, Value>> {
        self.index.get(krate).map(|&i| &self.rows[i].1)
    }

    fn budget(&self, krate: &str) -> Option<i64> {
        self.row(krate)?
            .get("budget")?
            .as_u64()
            .and_then(|b| i64::try_from(b).ok())
    }
}

type Admissions = HashMap<String, (BudgetClause, Value)>;

/// The admissions a side adds over the base, by id (S6): every base admission must be on the side unchanged.
fn added_admissions(side: &str, base: &Admissions, held: &Admissions) -> Result<HashMap<String, BudgetClause>, String> {
    for (id, (_, v)) in base {
        if held.get(id).map(|(_, w)| w) != Some(v) {
            return Err(format!("{side} changes or deletes the landed budget admission {id:?}"));
        }
    }
    Ok(held.iter().filter(|(id, _)| !base.contains_key(*id)).map(|(id, (c, _))| (id.clone(), c.clone())).collect())
}

fn credits(clauses: &HashMap<String, BudgetClause>) -> Result<HashMap<String, i64>, String> {
    let mut out: HashMap<String, i64> = HashMap::new();
    for c in clauses.values().filter(|c| c.migrated.is_none()) {
        let slot = out.entry(c.krate.clone()).or_default();
        *slot = slot
            .checked_add(c.delta)
            .ok_or_else(|| format!("credit for {} overflows", c.krate))?;
    }
    Ok(out)
}

fn without_budget(row: &Map<String, Value>) -> Map<String, Value> {
    let mut r = row.clone();
    r.remove("budget");
    r
}

/// Compose checks/budgets.json under the schema above; `admissions` are the budget admissions' three JSONL sides.
pub fn merge_duty_budgets(budgets: Sides<'_>, admissions: Sides<'_>) -> MergeOutcome {
    match compose(budgets, admissions) {
        Ok(out) => MergeOutcome::Merged(out),
        Err(why) => refuse(why),
    }
}

fn compose(s: Sides<'_>, d: Sides<'_>) -> Result<String, String> {
    let base = Budgets::parse("base", s.base)?;
    let ours = Budgets::parse("ours", s.ours)?;
    let theirs = Budgets::parse("theirs", s.theirs)?;

    // S3
    let keys: HashSet<&String> = base
        .root
        .keys()
        .chain(ours.root.keys())
        .chain(theirs.root.keys())
        .collect();
    for key in keys.into_iter().filter(|k| k.as_str() != DUTIES) {
        let t = theirs.root.get(key);
        if t != base.root.get(key) && t != ours.root.get(key) {
            return Err(format!("'{key}' differs between sides outside duties"));
        }
    }

    // S6, S7
    let base_adm = parse_budget_admissions("base", d.base)?;
    let ours_adm = parse_budget_admissions("ours", d.ours)?;
    let theirs_adm = parse_budget_admissions("theirs", d.theirs)?;
    let ours_clauses = added_admissions("ours", &base_adm, &ours_adm)?;
    let theirs_clauses = added_admissions("theirs", &base_adm, &theirs_adm)?;
    for id in theirs_clauses.keys() {
        if ours_adm.get(id).is_some_and(|(_, o)| Some(o) != theirs_adm.get(id).map(|(_, t)| t)) {
            return Err(format!("budget admission id {id:?} is spent differently on the two sides"));
        }
    }
    let theirs_credit = credits(&theirs_clauses)?;
    // S9: the credit theirs brings that ours does not already hold
    let theirs_only: HashMap<String, BudgetClause> = theirs_clauses
        .iter()
        .filter(|(id, _)| !ours_clauses.contains_key(*id))
        .map(|(id, c)| (id.clone(), c.clone()))
        .collect();
    let theirs_only_credit = credits(&theirs_only)?;
    if let Some(k) = theirs_credit.keys().find(|k| theirs.row(k).is_none()) {
        return Err(format!("theirs credits crate {k} it has no row for"));
    }

    // S4, S5, S8, S9
    let mut order: Vec<&String> = Vec::new();
    let mut seen = HashSet::new();
    for (k, _) in base.rows.iter().chain(&ours.rows).chain(&theirs.rows) {
        if seen.insert(k) {
            order.push(k);
        }
    }
    let mut merged: HashMap<&str, i64> = HashMap::new();
    for k in order {
        let in_base = base.row(k).is_some();
        let holders: Vec<&Budgets> = [&ours, &theirs]
            .into_iter()
            .filter(|doc| doc.row(k).is_some())
            .collect();
        if in_base && holders.len() < 2 {
            return Err(format!("a side deletes crate {k}'s row"));
        }
        let fields: Vec<Map<String, Value>> = base
            .row(k)
            .into_iter()
            .chain(holders.iter().filter_map(|doc| doc.row(k)))
            .map(without_budget)
            .collect();
        if fields.windows(2).any(|w| w[0] != w[1]) {
            return Err(format!(
                "crate {k}'s row fields other than budget differ between sides"
            ));
        }
        let floor = base.budget(k).unwrap_or(0);
        if let Some(tb) = theirs.budget(k) {
            let rise = tb - floor;
            let got = theirs_credit.get(k.as_str()).copied().unwrap_or(0);
            if rise < 0 {
                return Err(format!(
                    "theirs lowers crate {k} by {} (a fall is an edit; land it alone)",
                    -rise
                ));
            }
            if rise != got {
                return Err(format!(
                    "theirs raises crate {k} by +{rise} but the budget admissions it adds credit +{got}"
                ));
            }
        }
        let total = match ours.budget(k) {
            Some(ob) => ob.checked_add(theirs_only_credit.get(k.as_str()).copied().unwrap_or(0)),
            None => theirs.budget(k),
        }
        .ok_or_else(|| format!("crate {k}'s composed budget overflows"))?;
        merged.insert(k.as_str(), total);
    }

    // S11 (the record half): the composed admissions are the union; those beyond ours's are theirs's own.
    let merged_credit = theirs_only_credit.clone();

    // S10
    let expected = {
        let mut root = ours.root.clone();
        let rows: Vec<Value> = ours
            .rows
            .iter()
            .chain(theirs.rows.iter().filter(|(k, _)| ours.row(k).is_none()))
            .map(|(k, row)| {
                let mut row = row.clone();
                row.insert("budget".into(), Value::from(merged[k.as_str()]));
                Value::Object(row)
            })
            .collect();
        root.insert(DUTIES.into(), Value::Array(rows));
        Value::Object(root)
    };
    let out = rewrite(s.ours, s.theirs, &ours, &merged)?;
    if serde_json::from_str::<Value>(&out).ok() != Some(expected) {
        return Err("the in-place rewrite does not read back as the composed budgets".into());
    }

    // S11 (the budgets half): the written file's rises are exactly the composed record's credits.
    let written = Budgets::parse("composed", &out)?;
    if let Some(k) = merged_credit.keys().find(|k| written.row(k).is_none()) {
        return Err(format!(
            "the composed admissions credit crate {k} the composed budgets lack"
        ));
    }
    for (k, _) in &written.rows {
        let rise = written.budget(k).unwrap_or(0) - ours.budget(k).unwrap_or(0);
        let got = merged_credit.get(k).copied().unwrap_or(0);
        if rise != got {
            return Err(format!(
                "the composed budgets raise crate {k} by +{rise} but the composed admissions credit +{got}"
            ));
        }
    }
    Ok(out)
}

/// The canonical layout of checks/budgets.json: `json.dumps(indent=2)`, preserving a single trailing newline if present.
fn layout(doc: &PyJson, trailing_newline: bool) -> String {
    let mut out = pyjson::dumps_indented(doc, 2);
    if trailing_newline {
        out.push('\n');
    }
    out
}

/// Ours with changed budget values set and theirs-only rows appended, in the file's own layout (S10).
fn rewrite(
    ours_text: &str,
    theirs_text: &str,
    ours: &Budgets,
    merged: &HashMap<&str, i64>,
) -> Result<String, String> {
    let read = |side: &str, text: &str| {
        pyjson::loads(text).ok_or_else(|| format!("{side} does not read as JSON"))
    };
    let mut doc = read("ours", ours_text)?;
    let trailing_newline = ours_text.ends_with('\n');
    if layout(&doc, trailing_newline) != ours_text {
        return Err("ours is not in the file's json.dumps(indent=2) layout; the merge would rewrite bytes it did not compose".into());
    }
    let theirs_rows = match read("theirs", theirs_text)?.get(DUTIES) {
        Some(PyJson::Array(rows)) => rows.clone(),
        _ => return Err(format!("theirs has no '{DUTIES}' array")),
    };
    let Some(PyJson::Array(rows)) = doc.get(DUTIES).cloned() else {
        return Err(format!("ours has no '{DUTIES}' array"));
    };
    let crate_of = |row: &PyJson| {
        row.get("crate")
            .and_then(PyJson::as_str)
            .map(str::to_string)
    };
    let mut out_rows = rows;
    out_rows.extend(
        theirs_rows
            .into_iter()
            .filter(|r| crate_of(r).is_some_and(|k| ours.row(&k).is_none())),
    );
    for row in &mut out_rows {
        if let Some(k) = crate_of(row) {
            row.set("budget", PyJson::int(merged[k.as_str()]));
        }
    }
    doc.set(DUTIES, PyJson::Array(out_rows));
    Ok(layout(&doc, trailing_newline))
}
