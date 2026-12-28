//! One parser, one family matcher, and one borrowed-row counter serve the row mover (`rowmove`), the startable filter
//! (`board::startable`), and the capacity board's per-project borrowing line (`board`).

use crate::settings::Settings;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

pub const LEND_PROJECTS_KEY: &str = "runnext.lend_projects";
/// Not `custody.any_project_seats`: a seat there may claim every project's rows, private ones too.
pub const LENDERS_KEY: &str = "runnext.move_seats";
/// The row's own word that another project's helper may take it; a lead keeps every row without it.
pub const LEND_LABEL: &str = "lend";

/// Whether `row` carries [`LEND_LABEL`].
pub fn row_allows(row: &Value) -> bool {
    row["labels"].as_array().into_iter().flatten().any(|l| l.as_str() == Some(LEND_LABEL))
}

/// One parsed `PROJECT=FAMILY:N` rule from `runnext.lend_projects` (canonical project key, lowercased family word,
/// maximum simultaneous borrowed helpers of that family).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LendRule {
    pub project: String,
    pub family: String,
    pub limit: usize,
}

/// Whether `row` never leaves its project whatever its labels say: private by `capacity.private_projects` or by the row.
pub fn row_is_private(root: &Path, row: &Value, s: &Settings) -> bool {
    let private = s.words("capacity.private_projects");
    let project = canonical_project(root, row["project"].as_str().or_else(|| row["about"].as_str()).unwrap_or_default());
    crate::doorb::row_is_private(row, &private) || private.iter().any(|p| canonical_project(root, p) == project)
}

/// Canonicalize a project label through `<root>/registry.json`, falling back to its trimmed text.
pub fn canonical_project(root: &Path, raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    fleetd_tasks::custodyserve::project_key(root, Some(trimmed)).unwrap_or_else(|| trimmed.to_owned())
}

/// Parse `runnext.lend_projects` (`PROJECT=FAMILY:N` words) in order, last matching `(canonical_project, family)`
/// winning. Rules whose final limit is 0 are dropped (setting `beta=gemini:0` disables an earlier word).
pub fn parse_rules(root: &Path, s: &Settings) -> Vec<LendRule> {
    let mut order: Vec<(String, String)> = Vec::new();
    let mut map: BTreeMap<(String, String), usize> = BTreeMap::new();
    for raw in s.words(LEND_PROJECTS_KEY) {
        let Some((proj_raw, rest)) = raw.split_once('=') else { continue };
        let Some((fam_raw, count_raw)) = rest.split_once(':') else { continue };
        let project = canonical_project(root, proj_raw);
        let family = fam_raw.trim().to_ascii_lowercase();
        let Ok(limit) = count_raw.trim().parse::<usize>() else { continue };
        if project.is_empty() || family.is_empty() {
            continue;
        }
        let key = (project, family);
        if !map.contains_key(&key) {
            order.push(key.clone());
        }
        map.insert(key, limit);
    }
    order
        .into_iter()
        .filter_map(|key| {
            let limit = *map.get(&key)?;
            (limit > 0).then_some(LendRule { project: key.0, family: key.1, limit })
        })
        .collect()
}

/// Name-family lookup over `seats.name_families` (`<key>=<word>`, exact match then longest prefix match),
/// falling back to `fleetd_seats::record::DEFAULT_NAME_FAMILIES` when no override is set.
fn name_family(word: &str, s: &Settings) -> String {
    let low = word.trim().to_ascii_lowercase();
    if low.is_empty() {
        return String::new();
    }
    let configured = s.words(fleetd_seats::record::NAME_FAMILIES_KEY);
    let raw: Vec<&str> = if configured.is_empty() {
        fleetd_seats::record::DEFAULT_NAME_FAMILIES.to_vec()
    } else {
        configured.iter().map(String::as_str).collect()
    };
    let pairs: Vec<(String, String)> = raw
        .into_iter()
        .filter_map(|w| {
            let (k, v) = w.split_once('=')?;
            let (k, v) = (k.trim().to_ascii_lowercase(), v.trim().to_ascii_lowercase());
            (!k.is_empty() && !v.is_empty() && !k.starts_with("project:")).then_some((k, v))
        })
        .collect();
    if let Some((_, v)) = pairs.iter().rev().find(|(k, _)| *k == low) {
        return v.clone();
    }
    pairs
        .iter()
        .filter(|(k, _)| low.starts_with(k.as_str()))
        .max_by_key(|(k, _)| k.len())
        .map_or(low, |(_, v)| v.clone())
}

/// Whether `seat_family` (e.g. `gemini-agy`, `qwen4`, `claude`) matches the rule's `want` family word (e.g.
/// `gemini`, `gemini-agy`, `antigravity`, `qwen`, `qwen4`, `claude`): exact match, `capacity.provider_families`
/// canonical match, or `seats.name_families` match.
pub fn family_matches(want: &str, seat_family: &str, s: &Settings) -> bool {
    let want = want.trim().to_ascii_lowercase();
    let seat = seat_family.trim().to_ascii_lowercase();
    if want.is_empty() || seat.is_empty() {
        return false;
    }
    if want == seat {
        return true;
    }
    if crate::modes::family_word(&want, s).eq_ignore_ascii_case(&crate::modes::family_word(&seat, s)) {
        return true;
    }
    name_family(&want, s) == name_family(&seat, s)
}

/// Whether `seat` is named in `runnext.move_seats`, so that it lends where a `runnext.lend_projects` word names its
/// family.
pub fn is_lender_seat(seat: &str, s: &Settings) -> bool {
    let want = seat.trim();
    !want.is_empty() && s.words(LENDERS_KEY).iter().any(|w| w.trim().eq_ignore_ascii_case(want))
}

/// Whether `project` is admitted by `runnext.projects` (empty means every project is in scope).
pub fn project_in_scope(root: &Path, project: &str, s: &Settings) -> bool {
    let projects = s.words("runnext.projects");
    if projects.is_empty() {
        return true;
    }
    let canon = canonical_project(root, project);
    projects.iter().any(|p| canonical_project(root, p) == canon)
}

/// Matching `(rule_family, limit)` for `(canonical_project, seat_family)`, or `None` when the project has no matching
/// word in `rules`.
pub fn limit_for(rules: &[LendRule], project: &str, seat_family: &str, s: &Settings) -> Option<(String, usize)> {
    rules
        .iter()
        .find(|r| r.project == project && family_matches(&r.family, seat_family, s))
        .map(|r| (r.family.clone(), r.limit))
}

/// Why `seat` may not begin `row` of another project `project`: None where the loan lets it.
#[allow(clippy::too_many_arguments)]
pub fn not_lent_why(root: &Path, row: &Value, project: &str, seat: &str, seat_family: Option<&str>, seat_record: Option<&Value>,
                    rules: &[LendRule], s: &Settings) -> Option<String> {
    let family = seat_family.unwrap_or("UNKNOWN");
    let why = if !seat_family.is_some_and(|fam| limit_for(rules, project, fam, s).is_some()) {
        format!("{project} has no loan for {family}")
    } else if !is_lender_seat(seat, s) {
        format!("{seat} is not named in {LENDERS_KEY}")
    } else if let Some(why) = seat_record.and_then(fleetd_seats::record::chats_to_training_why) {
        format!("{why} (chats_to_training)")
    } else if !row_allows(row) {
        format!("{project}, no label {LEND_LABEL}")
    } else if row_is_private(root, row, s) {
        format!("{project}, private")
    } else {
        return None;
    };
    Some(why)
}

/// The loan of `project` to `seat_family`: its family word, its limit and the rows that hold a place of it now. A row
/// holds one when a lending seat of that family owns it and a helper on it runs or is starting (`active` of that seat).
/// None: no word lends to it.
#[allow(clippy::too_many_arguments)]
pub fn loan_held<'a>(
    root: &Path,
    rules: &[LendRule],
    project: &str,
    seat_family: &str,
    rows: impl Iterator<Item = (&'a str, &'a Map<String, Value>)> + Clone,
    family_of: impl Fn(&str) -> Option<String>,
    mut active: impl FnMut(&str) -> Result<BTreeSet<String>, String>,
    s: &Settings,
) -> Result<Option<(String, usize, BTreeSet<String>)>, String> {
    let Some((family, limit)) = limit_for(rules, project, seat_family, s) else { return Ok(None) };
    let mut held = BTreeSet::new();
    for lender in s.words(LENDERS_KEY) {
        if !family_of(&lender).is_some_and(|f| family_matches(&family, &f, s)) {
            continue;
        }
        let worked = active(&lender)?;
        held.extend(rows.clone().filter(|(id, row)| {
            worked.contains(*id)
                && fleetd_tasks::record::owner_of(row).eq_ignore_ascii_case(&lender)
                && canonical_project(root, row.get("project").and_then(Value::as_str).unwrap_or_default()) == project
        }).map(|(id, _)| id.to_owned()));
    }
    Ok(Some((family, limit, held)))
}

/// Per-project borrowed-helper summary for the capacity board and cross-project limit checks.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProjectBorrow {
    /// Total open rows of this project currently held by seats of other projects (`None` if the task fold did not read).
    pub count: Option<usize>,
    /// Total borrowed helper limit across all configured families for this project.
    pub limit: usize,
    /// Per rule-family `(borrowed_count, limit)`.
    pub by_family: BTreeMap<String, (Option<usize>, usize)>,
    /// Borrowed open row ids (sorted).
    pub rows: Vec<String>,
    /// Open rows labelled [`LEND_LABEL`] that no other project's seat holds.
    pub wait: usize,
}

impl ProjectBorrow {
    pub fn to_json(&self) -> Value {
        let mut by_fam = Map::new();
        for (fam, (count, limit)) in &self.by_family {
            by_fam.insert(fam.clone(), json!({"count": count, "limit": limit}));
        }
        json!({
            "count": self.count,
            "limit": self.limit,
            "by_family": by_fam,
            "rows": self.rows,
            "wait": self.wait,
        })
    }

    /// Compact clause for the capacity board's per-project header line (e.g. `borrowing 1 of 2 (gemini 1/2)`).
    pub fn line_clause(doc: &Value) -> Option<String> {
        let obj = doc.as_object()?;
        let count = obj.get("count").and_then(Value::as_u64);
        let limit = obj.get("limit").and_then(Value::as_u64).unwrap_or(0);
        if count.unwrap_or(0) == 0 && limit == 0 {
            return None;
        }
        let by_fam: Vec<String> = obj
            .get("by_family")
            .and_then(Value::as_object)
            .into_iter()
            .flatten()
            .map(|(fam, v)| {
                let c = v.get("count").and_then(Value::as_u64).map_or_else(|| "?".to_owned(), |n| n.to_string());
                let l = v.get("limit").and_then(Value::as_u64).unwrap_or(0);
                if l > 0 { format!("{fam} {c}/{l}") } else { format!("{fam} {c}") }
            })
            .collect();
        let detail = if by_fam.is_empty() { String::new() } else { format!(" ({})", by_fam.join(", ")) };
        let head = match (count, limit) {
            (Some(c), l) if l > 0 => format!("borrowing {c} of {l}"),
            (Some(c), _) => format!("borrowing {c}"),
            (None, l) if l > 0 => format!("borrowing UNKNOWN of {l}"),
            (None, _) => return None,
        };
        let wait = obj.get("wait").and_then(Value::as_u64).filter(|n| *n > 0);
        let wait = wait.map_or_else(String::new, |n| format!("; {n} rows labelled {LEND_LABEL} wait"));
        Some(format!("{head}{detail}{wait}"))
    }
}

/// Compute per-project borrowing summaries from `rules`, open task `rows` (`None` if the task fold did not read), and
/// each seat's `(canonical_project, family)` map. Returns empty when `rules` is empty (shipped default
/// `runnext.lend_projects` empty changes nothing); otherwise only projects with `limit > 0` or `count > 0` appear.
pub fn project_borrowing(
    root: &Path,
    rules: &[LendRule],
    open: Option<&[Value]>,
    seat_info: &BTreeMap<String, (String, Option<String>)>,
    s: &Settings,
) -> BTreeMap<String, ProjectBorrow> {
    let mut out: BTreeMap<String, ProjectBorrow> = BTreeMap::new();
    if rules.is_empty() {
        return out;
    }
    for rule in rules {
        let entry = out.entry(rule.project.clone()).or_default();
        entry.limit += rule.limit;
        entry.by_family.insert(rule.family.clone(), (open.map(|_| 0), rule.limit));
        if open.is_some() && entry.count.is_none() {
            entry.count = Some(0);
        }
    }
    let Some(rows) = open else { return out };
    let seat_lookup = |who: &str| -> Option<&(String, Option<String>)> {
        seat_info.get(who).or_else(|| {
            seat_info.iter().find(|(k, _)| k.eq_ignore_ascii_case(who)).map(|(_, v)| v)
        })
    };
    for row in rows {
        let Some(owner) = row.as_object().map(fleetd_tasks::record::owner_of).filter(|o| !o.is_empty()) else { continue };
        let Some((seat_proj, seat_fam)) = seat_lookup(owner) else { continue };
        let row_proj_raw = row["project"].as_str().unwrap_or_default().trim();
        if row_proj_raw.is_empty() {
            continue;
        }
        let row_proj = canonical_project(root, row_proj_raw);
        if row_proj.is_empty() || row_proj == *seat_proj {
            continue;
        }
        let entry = out.entry(row_proj.clone()).or_default();
        *entry.count.get_or_insert(0) += 1;
        if let Some(id) = row["id"].as_str().map(str::trim).filter(|id| !id.is_empty()) {
            entry.rows.push(id.to_owned());
        }
        if let Some(fam) = seat_fam.as_deref() {
            let matched = entry
                .by_family
                .keys()
                .find(|rule_fam| family_matches(rule_fam, fam, s))
                .cloned();
            if let Some(rule_fam) = matched {
                if let Some((c, _)) = entry.by_family.get_mut(&rule_fam) {
                    *c.get_or_insert(0) += 1;
                }
            } else {
                let (c, _) = entry.by_family.entry(fam.to_ascii_lowercase()).or_insert((Some(0), 0));
                *c.get_or_insert(0) += 1;
            }
        }
    }
    for (project, pb) in &mut out {
        pb.rows.sort();
        pb.wait = rows.iter().filter(|r| row_allows(r) && canonical_project(root, r["project"].as_str().unwrap_or_default()) == *project
            && !r["id"].as_str().is_some_and(|id| pb.rows.iter().any(|x| x == id))).count();
    }
    out
}

/// Count how many open rows of `project` are currently borrowed by seats of other projects whose family matches
/// `rule_family`.
pub fn borrowed_count_for(
    root: &Path,
    rows: &[Value],
    seats: &[crate::planlead::SeatRoom],
    project: &str,
    rule_family: &str,
    s: &Settings,
) -> usize {
    let mut seat_info: BTreeMap<String, (String, Option<String>)> = BTreeMap::new();
    for seat in seats {
        if let Some(p) = seat.project.as_deref() {
            seat_info.insert(seat.name.clone(), (canonical_project(root, p), seat.family.clone()));
        }
    }
    let mut count = 0usize;
    for row in rows {
        let Some(owner) = row.as_object().map(fleetd_tasks::record::owner_of).filter(|o| !o.is_empty()) else { continue };
        let Some((seat_proj, seat_fam)) = seat_info
            .get(owner)
            .or_else(|| seat_info.iter().find(|(k, _)| k.eq_ignore_ascii_case(owner)).map(|(_, v)| v))
        else { continue };
        let row_proj = canonical_project(root, row["project"].as_str().unwrap_or_default());
        if row_proj != project || seat_proj == project {
            continue;
        }
        if seat_fam.as_deref().is_some_and(|f| family_matches(rule_family, f, s)) {
            count += 1;
        }
    }
    count
}
