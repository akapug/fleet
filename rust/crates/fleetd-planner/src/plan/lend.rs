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

/// The word of `runnext.move_seats` that names every worker seat with room by the measured value.
pub const MEASURED_WORD: &str = "measured";

/// The free places Door B's MEASURED decider reads for a seat of the published row `fact` (seat-facts.json: the input that
/// decider reads at a launch too); None where its pool is walled, sipping or unread, or no plan was measured.
pub fn measured_free(fact: &Value, s: &Settings, now: f64) -> Option<u64> {
    let source = fact["ceiling_source"].as_str().unwrap_or_default();
    let mode = source.strip_prefix("mode ").and_then(|rest| rest.split_whitespace().nth(1)).unwrap_or_default().trim_end_matches(':');
    if fact["pool_unread"] == true || fact["family"] == "offboarded" || fact["lanes_ceiling"].as_u64().is_none()
        || ["WALLED", "EMPTY", "RESERVED", "SIP", "UNKNOWN"].contains(&mode)
    {
        return None;
    }
    let taken = fact["lanes_used"].as_i64()?;
    let input = crate::doorb::DoorInput {
        mode: crate::doorb::Mode::Shadow, seat: "", family: "", model: None, hand_word: None,
        measured_plan: fact["lanes_ceiling"].as_u64(),
        last_published_plan: None,
        measured_without_word: fact["planner_would_give"].as_u64(),
        measured_why: None,
        parked_on_admitting_pool: fact["ceiling_parked"] == true,
        family_word: None, taken, prior_size: None, wall_hits: 0, unsure: None, card_room: None, walls: None, now,
    };
    match crate::doorb::evaluate_measured(&input, s) {
        crate::doorb::DoorVerdict::Admit { effective: Some(lanes), .. } => lanes.checked_sub(taken.max(0) as u64).filter(|n| *n > 0),
        _ => None,
    }
}

fn fact_seats(root: &Path, facts: &Map<String, Value>) -> Vec<crate::planlead::SeatRoom> {
    use crate::planlead::SeatRoom;
    let traits = fleetd_seats::duty::role_trait_rows(root);
    facts.iter().map(|(name, f)| {
        let t = fleetd_infra::role_traits::Traits::new(&traits, name, f["role"].as_str());
        SeatRoom {
            name: name.clone(),
            project: f["project"].as_str().filter(|p| !p.is_empty()).map(str::to_owned),
            room: None,
            running: None,
            parked: None,
            cap: None,
            live: Some(matches!(f["live"].as_str(), Some("Working" | "Listening"))),
            family: f["family"].as_str().filter(|x| !x.is_empty()).map(str::to_owned),
            no_offers: !t.on(fleetd_infra::role_traits::OFFERS),
            posture: crate::board::posture_of(&t),
        }
    }).collect()
}

#[allow(clippy::too_many_arguments)]
pub fn move_seats(
    root: &Path,
    seats: Option<&[crate::planlead::SeatRoom]>,
    register: Option<&BTreeMap<String, crate::capacity::Seat>>,
    s: &Settings,
    now: f64,
    every: bool,
) -> (Vec<String>, BTreeMap<String, u64>) {
    let mut names = s.words(LENDERS_KEY);
    // The places the measured value leaves each seat the word names; a seat named by name keeps the door's count alone.
    let mut measured = BTreeMap::new();
    if every || names.iter().any(|w| w == MEASURED_WORD) {
        names.retain(|w| w != MEASURED_WORD);
        let facts = crate::usagefold::fresh_seat_facts(root, now);
        let unroomed;
        let seats: &[crate::planlead::SeatRoom] = match seats {
            Some(seats) => seats,
            None => {
                unroomed = fact_seats(root, &facts);
                &unroomed
            }
        };
        let worker = |name: &str| {
            register
                .and_then(|r| r.get(name))
                .and_then(|x| x.record.as_ref())
                .is_some_and(|rec| rec["role"] == "worker")
        };
        let mut takers: Vec<(u64, String)> = seats
            .iter()
            .filter(|x| x.live == Some(true) && !x.no_offers && !names.contains(&x.name))
            .filter(|x| worker(&x.name))
            .filter_map(|x| Some((measured_free(facts.get(&x.name)?, s, now)?, x.name.clone())))
            .collect();
        takers.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        for (free, name) in takers {
            measured.insert(name.clone(), free);
            names.push(name);
        }
    }
    (names, measured)
}

pub fn loan_seats(register: Option<&BTreeMap<String, crate::capacity::Seat>>, s: &Settings) -> Vec<String> {
    let mut names = s.words(LENDERS_KEY);
    if names.iter().any(|w| w == MEASURED_WORD) {
        names.retain(|w| w != MEASURED_WORD);
        if let Some(register) = register {
            for (name, seat) in register {
                if seat.record.as_ref().is_some_and(|rec| rec["role"] == "worker") && !names.contains(name) {
                    names.push(name.clone());
                }
            }
        }
    }
    names
}

/// Whether `seat` is one of the `lenders` a caller passes — [`move_seats`]' names for who may take a row,
/// [`loan_seats`]' for the held count, `measured` already expanded — so that it lends where a
/// `runnext.lend_projects` word names its family.
pub fn is_lender_seat(lenders: &[String], seat: &str) -> bool {
    let want = seat.trim();
    !want.is_empty() && lenders.iter().any(|w| w.trim().eq_ignore_ascii_case(want))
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

/// Whether a row's `lent` mark (`SEAT@PROJECT`, written by the handoff) is `seat`'s for `project`. A later rewrite of the
/// row's owner or project, by whatever door, leaves a mark that is nobody's.
pub fn handed(lent: Option<&Value>, project: &str, seat: &str) -> bool {
    lent.and_then(Value::as_str).and_then(|m| m.split_once('@')).is_some_and(|(to, of)| to == seat && of == project)
}

/// Why `seat` may not begin `row` of another project `project`: None where the loan lets it.
#[allow(clippy::too_many_arguments)]
pub fn not_lent_why(root: &Path, row: &Value, project: &str, seat: &str, seat_family: Option<&str>, seat_record: Option<&Value>,
                    rules: &[LendRule], lenders: &[String], s: &Settings) -> Option<String> {
    let training = seat_record.and_then(fleetd_seats::record::chats_to_training_why);
    if training.is_none() && handed(row.get("lent"), project, seat) {
        return None;
    }
    let family = seat_family.unwrap_or("UNKNOWN");
    let why = if !seat_family.is_some_and(|fam| limit_for(rules, project, fam, s).is_some()) {
        format!("{project} has no loan for {family}")
    } else if !is_lender_seat(lenders, seat) {
        format!("{seat} is not named in {LENDERS_KEY}")
    } else if let Some(why) = training {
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

/// The loan of `project` to `seat_family`: its family word, its limit and the rows that hold a place of it now.
#[allow(clippy::too_many_arguments)]
pub fn loan_held<'a>(
    root: &Path,
    rules: &[LendRule],
    project: &str,
    seat_family: &str,
    rows: impl Iterator<Item = (&'a str, &'a Map<String, Value>)> + Clone,
    family_of: impl Fn(&str) -> Option<String>,
    mut active: impl FnMut(&str) -> Result<BTreeSet<String>, String>,
    lenders: &[String],
    s: &Settings,
) -> Result<Option<(String, usize, BTreeSet<String>)>, String> {
    let Some((family, limit)) = limit_for(rules, project, seat_family, s) else { return Ok(None) };
    let mut owners: BTreeSet<String> = BTreeSet::new();
    for (_, row) in rows.clone() {
        if canonical_project(root, row.get("project").and_then(Value::as_str).unwrap_or_default()) == project {
            let owner = fleetd_tasks::record::owner_of(row);
            if !owner.is_empty() {
                owners.insert(owner.to_ascii_lowercase());
            }
        }
    }
    let mut held = BTreeSet::new();
    for lender in lenders {
        if !family_of(lender).is_some_and(|f| family_matches(&family, &f, s)) {
            continue;
        }
        if !owners.contains(&lender.trim().to_ascii_lowercase()) {
            continue;
        }
        let worked = active(lender)?;
        held.extend(rows.clone().filter(|(id, row)| {
            worked.contains(*id)
                && fleetd_tasks::record::owner_of(row).eq_ignore_ascii_case(lender)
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
    /// Rows of this project whose lending helper RUNS or is starting — the count the limit itself is judged by
    /// ([`loan_held`]'s `held`). This is the number the board's borrowing line prints before "of"; `count` (open rows)
    /// is a different thing and stands behind it in words. `None` when the running read did not answer.
    pub running: Option<usize>,
    /// The running read was bound but a seat's answer failed: `running` reads UNKNOWN, never the open-row count.
    pub running_unread: bool,
    /// Total borrowed helper limit across all configured families for this project.
    pub limit: usize,
    /// Per rule-family `(borrowed_count, limit)`.
    pub by_family: BTreeMap<String, (Option<usize>, usize)>,
    /// Per rule-family count of rows whose lending helper runs or is starting (the limit's own judgement, per family).
    pub by_family_running: BTreeMap<String, Option<usize>>,
    /// Borrowed open row ids (sorted).
    pub rows: Vec<String>,
    /// Open rows labelled [`LEND_LABEL`] that no other project's seat holds.
    pub wait: usize,
}

impl ProjectBorrow {
    pub fn to_json(&self) -> Value {
        let mut by_fam = Map::new();
        for (fam, (count, limit)) in &self.by_family {
            let running = self.by_family_running.get(fam).cloned().unwrap_or(None);
            by_fam.insert(fam.clone(), json!({"count": count, "running": running, "limit": limit}));
        }
        let mut doc = json!({
            "count": self.count,
            "running": self.running,
            "limit": self.limit,
            "by_family": by_fam,
            "rows": self.rows,
            "wait": self.wait,
        });
        if self.running_unread {
            doc["running_unread"] = json!(true);
        }
        doc
    }

    /// Compact clause for the capacity board's per-project header line (e.g. `borrowing 1 of 2 (gemini 1/2)`).
    pub fn line_clause(doc: &Value) -> Option<String> {
        let obj = doc.as_object()?;
        let running = obj.get("running").and_then(Value::as_u64);
        let count = obj.get("count").and_then(Value::as_u64);
        let limit = obj.get("limit").and_then(Value::as_u64).unwrap_or(0);
        let unread = obj.get("running_unread").and_then(Value::as_bool).unwrap_or(false);
        if running.unwrap_or(0) == 0 && count.unwrap_or(0) == 0 && limit == 0 {
            return None;
        }
        let by_fam: Vec<String> = obj
            .get("by_family")
            .and_then(Value::as_object)
            .into_iter()
            .flatten()
            .map(|(fam, v)| {
                let r = v.get("running").and_then(Value::as_u64);
                let c = v.get("count").and_then(Value::as_u64);
                let l = v.get("limit").and_then(Value::as_u64).unwrap_or(0);
                let shown = if unread {
                    "?".to_owned()
                } else {
                    r.or(c).map_or_else(|| "?".to_owned(), |n| n.to_string())
                };
                if l > 0 { format!("{fam} {shown}/{l}") } else { format!("{fam} {shown}") }
            })
            .collect();
        let detail = if by_fam.is_empty() { String::new() } else { format!(" ({})", by_fam.join(", ")) };
        // The head is the RUNNING count (the limit's own judgement). When the open-row count differs and both read, it
        // stands behind in words so no reader takes the held-row total for the loan the limit judges. When the running
        // read was bound but did not answer, the line says UNKNOWN — the held count is never printed as the loan's.
        // When the source is unbound, the line falls back to the count for backward compatibility.
        let head = if unread {
            if limit > 0 { format!("borrowing UNKNOWN of {limit}") } else { "borrowing UNKNOWN".to_owned() }
        } else {
            match (running, count, limit) {
                (Some(r), Some(c), l) if l > 0 => {
                    let tail = if c != r { format!("; {c} rows held") } else { String::new() };
                    format!("borrowing {r} of {l}{tail}")
                }
                (Some(r), _, l) if l > 0 => format!("borrowing {r} of {l}"),
                (Some(r), _, _) => format!("borrowing {r}"),
                // Running unknown (source unbound): fall back to the count for backward compatibility.
                (None, Some(c), l) if l > 0 => format!("borrowing {c} of {l}"),
                (None, Some(c), _) => format!("borrowing {c}"),
                (None, None, l) if l > 0 => format!("borrowing UNKNOWN of {l}"),
                (None, None, _) => return None,
            }
        };
        let wait = obj.get("wait").and_then(Value::as_u64).filter(|n| *n > 0);
        let wait = wait.map_or_else(String::new, |n| format!("; {n} rows labelled {LEND_LABEL} wait"));
        Some(format!("{head}{detail}{wait}"))
    }
}

/// Compute per-project borrowing summaries from `rules`, open task `rows` (`None` if the task fold did not read), and
/// each seat's `(canonical_project, family)` map. `running` reads the task rows each seat's LIVING helpers carry (the
/// loan judge's own read, [`crate::planlead::Carried`]): a row whose id is in a lender seat's running set is one whose
/// helper runs or is starting, which is the count the limit itself is judged by ([`loan_held`]'s `held`). `lenders` is
/// [`loan_seats`]' names — every seat that can HOLD a loan — so a lender at its ceiling still counts the rows it
/// lent. Returns empty when `rules` is empty (shipped default `runnext.lend_projects` empty changes nothing);
/// otherwise only projects with `limit > 0`, `count > 0` or `running > 0` appear.
pub fn project_borrowing(
    root: &Path,
    rules: &[LendRule],
    open: Option<&[Value]>,
    seat_info: &BTreeMap<String, (String, Option<String>)>,
    running: Option<&crate::planlead::Carried>,
    lenders: &[String],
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
        entry.by_family_running.insert(rule.family.clone(), running.is_some().then_some(0));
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
    // The rows each seat's living helpers carry, read once per seat that owns an open row of a lent project. A row whose
    // id is in its owner seat's running set is one whose helper runs or is starting: the count the limit judges. A seat
    // whose read did not answer leaves its rows out of the running count (the open count still stands), never a guessed 0.
    let mut running_sets: BTreeMap<String, Option<BTreeSet<String>>> = BTreeMap::new();
    let mut running_unread = false;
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
        let row_id = row["id"].as_str().map(str::trim).filter(|id| !id.is_empty()).map(str::to_owned);
        if let Some(id) = row_id.as_deref() {
            entry.rows.push(id.to_owned());
        }
        // The running count: this row's helper runs or is starting, judged as loan_held judges — only a seat that can
        // hold a loan (loan_seats' names) lends, so a row another seat holds never enters the loan's count.
        if let (Some(read), Some(fam)) = (running, seat_fam.as_deref()) {
            if is_lender_seat(lenders, owner) {
                let set = running_sets
                    .entry(owner.to_owned())
                    .or_insert_with(|| match read(owner) {
                        Ok(set) => Some(set),
                        Err(_) => {
                            running_unread = true;
                            None
                        }
                    })
                    .clone();
                let is_running = row_id.as_deref().is_some_and(|id| set.as_ref().is_some_and(|s| s.contains(id)));
                if is_running {
                    let matched = entry
                        .by_family
                        .keys()
                        .find(|rule_fam| family_matches(rule_fam, fam, s))
                        .cloned();
                    if let Some(rule_fam) = matched {
                        *entry.by_family_running.entry(rule_fam).or_insert(None).get_or_insert(0) += 1;
                    } else {
                        let key = fam.to_ascii_lowercase();
                        *entry.by_family_running.entry(key).or_insert(Some(0)).get_or_insert(0) += 1;
                    }
                }
            }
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
        if running.is_some() {
            for fam in pb.by_family.keys() {
                pb.by_family_running.entry(fam.clone()).or_insert(Some(0));
            }
        }
        // The loan's own number, summed as loan_held sums it: with rules, the running rows of the families a rule
        // names; without, every family's. A bound read that failed anywhere leaves it UNKNOWN (running_unread), never
        // the held count; an unbound source leaves it unread so the line falls back to the open count.
        pb.running_unread = running.is_some() && running_unread;
        if pb.running_unread {
            for v in pb.by_family_running.values_mut() {
                *v = None;
            }
        }
        pb.running = if running.is_none() || pb.running_unread {
            None
        } else {
            let mut total = 0usize;
            let mut unknown = false;
            for (fam, v) in &pb.by_family_running {
                let ruled = pb.limit == 0 || pb.by_family.get(fam).is_some_and(|(_, l)| *l > 0);
                if ruled {
                    match v {
                        Some(n) => total += n,
                        None => unknown = true,
                    }
                }
            }
            (!unknown).then_some(total)
        };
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
