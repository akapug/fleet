//! `native-lane-spawn.json`'s per-seat spawn-note view (gen3 hotfix fd5eb1d97dca, `laneledger.spawn_view` over
//! `fleetd/hooks/laneledger.py`): each known seat's exception line and each live lane a spawn brief is weighed against,
//! computed OFF the hook call path so the native `lane.spawn_lines` reader (fleetd-hooks `facts/lane_spawn.rs`) only
//! overlaps the brief. Gen5 has no Python publisher: this is the same view over the lane ledger's light `seat_rows`
//! (fleetd_tasks::lane_census), which the lane-end census already reads per seat.
//!
//! The running verdict is duty 10's ONE census for every seat (gen3 judged other seats' lanes by transcript age in its
//! `recent_only` read; gen5's light rows carry the census verdict for all of them — the same answer `fleet q lanes`
//! prints, never a second instrument). A seat whose rows did not read is left out of the view, and its reader skips the
//! lane lines, counted there — one seat's unread rows never cost another seat its note (gen3's own `except: continue`).

use std::collections::BTreeMap;
use std::collections::BTreeSet;

use fleetd_infra::json::truthy_opt;
use fleetd_infra::regex::{python, Regex};
use serde_json::{json, Map, Value};

use crate::settings::{list, number, text};

/// gen3 `laneledger.HEAD`: every lane line and the exception line lead with it.
pub const HEAD: &str = "[fleet lanes] ";

/// gen3 `laneledger.LANDED`: a landed lane is no live lane.
const LANDED: &str = "landed";

// gen3 `laneledger.NOTE_TAIL` is the reader's; the view carries only the head.

/// `lane_ledger.overlap_stopwords`' catalog default (gen3 `laneledger`'s shipped list).
const STOPWORDS: &[&str] = &[
    "the", "and", "for", "with", "from", "into", "fleet", "fix", "fixes", "add", "adds", "make", "one", "its", "not", "new",
    "old", "lane", "lanes", "build", "builder", "port", "test", "tests", "read", "when", "that", "this", "seat", "seats",
    "main", "wt",
];

/// The settings the view reads, gen3's `lane_ledger.*` defaults (the flat `<global>/settings.json` document).
#[derive(Clone, Debug)]
pub struct Knobs {
    pub note_max_names: i64,
    pub first_commit_min: i64,
    pub overlap_min_words: i64,
    pub overlap_min_share: f64,
    pub stopwords: BTreeSet<String>,
    pub worktree_pattern: String,
    pub pattern: Option<Regex>,
}

impl Knobs {
    /// From the flat settings document; a bad value refuses the publish (the file ages out, the reader skips).
    pub fn of(v: &Map<String, Value>) -> Result<Knobs, String> {
        let pattern = text(v, "lane_ledger.worktree_pattern", "-wt[/-]")?;
        let compiled = if pattern.is_empty() { None } else { Some(python(&pattern).map_err(|e| format!("lane_ledger.worktree_pattern did not compile ({e})"))?) };
        Ok(Knobs {
            note_max_names: number(v, "lane_ledger.note_max_names", 5.0, 1.0, 50.0)? as i64,
            first_commit_min: number(v, "lane_ledger.first_commit_min", 20.0, 1.0, 1440.0)? as i64,
            overlap_min_words: number(v, "lane_ledger.overlap_min_words", 2.0, 1.0, 20.0)? as i64,
            overlap_min_share: number(v, "lane_ledger.overlap_min_share", 0.5, 0.0, 1.0)?,
            stopwords: list(v, "lane_ledger.overlap_stopwords", STOPWORDS)?.into_iter().collect(),
            worktree_pattern: pattern,
            pattern: compiled,
        })
    }
}

// -- gen3's small readers over one row -------------------------------------------------------------------------------

fn field<'a>(row: &'a Value, key: &str) -> Option<&'a Value> {
    row.get(key)
}

fn text_of(row: &Value, key: &str) -> Option<String> {
    field(row, key).and_then(Value::as_str).map(str::to_owned)
}

fn num_of(row: &Value, key: &str) -> Option<f64> {
    field(row, key).and_then(Value::as_f64)
}

fn int_of(row: &Value, key: &str) -> Option<i64> {
    field(row, key).and_then(Value::as_i64)
}


fn basename(path: &str) -> &str {
    path.trim_end_matches('/').rsplit('/').next().unwrap_or(path)
}

/// gen3 `_short(label, 40)`: whitespace collapsed, "?" for an empty label, cut at 40 with a `~`.
fn short(label: Option<&str>) -> String {
    let flat: String = label.unwrap_or("").split_whitespace().collect::<Vec<_>>().join(" ");
    let flat = if flat.is_empty() { "?".to_owned() } else { flat };
    let chars: Vec<char> = flat.chars().collect();
    if chars.len() <= 40 {
        flat
    } else {
        format!("{}~", chars[..39].iter().collect::<String>())
    }
}

/// gen3 `_commits(row)`.
fn commits(row: &Value) -> String {
    match int_of(row, "commits") {
        None => "commits unread".to_owned(),
        Some(0) => "no commit yet".to_owned(),
        Some(1) => "1 commit".to_owned(),
        Some(n) => format!("{n} commits"),
    }
}

/// gen3 `lane_head(seat, row)`: an overlap line up to its reason.
fn lane_head(seat: &str, row: &Value) -> String {
    let tree = text_of(row, "worktree").filter(|w| !w.is_empty()).unwrap_or_else(|| "no worktree".to_owned());
    let age = num_of(row, "age_min").unwrap_or(0.0) as i64;
    format!(
        "{HEAD}{seat}'s live lane {} ({}, {}m, {}) overlaps this brief: ",
        short(text_of(row, "label").as_deref()),
        basename(&tree),
        age,
        commits(row)
    )
}

// -- the subject (`words`, `subject`, `lane_subject`) -----------------------------------------------------------------

/// gen3 `words(text)`: `[a-z0-9]+` runs of the lowered text, stopwords and short or all-digit ones dropped, one trailing
/// `s` folded on words over four letters.
fn words(text: &str, k: &Knobs) -> BTreeSet<String> {
    let low = text.to_lowercase();
    let mut out = BTreeSet::new();
    for w in low.split(|c: char| !(c.is_ascii_lowercase() || c.is_ascii_digit())).filter(|w| !w.is_empty()) {
        if w.len() < 3 || k.stopwords.contains(w) || w.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        out.insert(if w.len() > 4 && w.ends_with('s') { w[..w.len() - 1].to_owned() } else { w.to_owned() });
    }
    out
}

/// gen3 `class_of(text)` over `(?im)^[ \t]*CLASS:[ \t]*\`?([a-z0-9][a-z0-9-]{2,})` — a lane's brief is empty here, so this
/// answers only for completeness of the port; the row's own `class` is what `lane_subject` publishes.
fn class_of(text: &str) -> Option<String> {
    for line in text.split('\n') {
        let rest = line.trim_start_matches([' ', '\t']);
        if rest.len() < 6 || !rest.is_char_boundary(6) || !rest[..6].eq_ignore_ascii_case("class:") {
            continue;
        }
        let rest = rest[6..].trim_start_matches([' ', '\t']);
        let rest = rest.strip_prefix('\u{60}').unwrap_or(rest);
        let word: String = rest.chars().take_while(|c| c.is_ascii_alphanumeric() || *c == '-').collect();
        if word.len() >= 3 && word.starts_with(|c: char| c.is_ascii_alphanumeric()) {
            return Some(word.trim_end_matches('-').to_owned());
        }
    }
    None
}

/// `re.split(pattern, name)[-1]`: the text after the pattern's last match (the whole name when it never matches);
/// an empty pattern leaves the name whole (gen3's `if pattern else name`).
fn split_tail<'a>(k: &Knobs, name: &'a str) -> &'a str {
    let Some(re) = &k.pattern else { return name };
    match re.find_iter(name).last() {
        Some(m) => &name[m.end()..],
        None => name,
    }
}

/// A subject: its words, its trees and its CLASS.
#[derive(Default)]
struct Subject {
    words: BTreeSet<String>,
    trees: BTreeSet<String>,
    class: Option<String>,
}

/// gen3 `subject(label, "", worktree, branch, klass)`: the lane's own subject — its label's and its trees' words, the
/// worktree's pattern tail and the branch's last element as trees, the row's CLASS.
fn lane_subject(row: &Value, k: &Knobs) -> Subject {
    let mut trees = BTreeSet::new();
    let worktree = if truthy_opt(field(row, "clone_unbound")) { None } else { text_of(row, "worktree").filter(|w| !w.is_empty()) };
    if let Some(tree) = worktree {
        trees.insert(split_tail(k, basename(tree.trim_end_matches('/'))).to_owned());
    }
    if let Some(branch) = text_of(row, "branch").filter(|b| !b.is_empty()) {
        trees.insert(branch.rsplit('/').next().unwrap_or(&branch).to_owned());
    }
    let text = std::iter::once(text_of(row, "label").unwrap_or_default())
        .chain(trees.iter().cloned())
        .collect::<Vec<_>>()
        .join(" ");
    Subject {
        words: words(&text, k),
        trees: trees.into_iter().filter(|t| !t.is_empty()).collect(),
        class: text_of(row, "class").filter(|c| !c.is_empty()).or_else(|| class_of("")),
    }
}

// -- the exception line (`late`, `stranded`, `unread`, `unplaced`, `exception_line`) ---------------------------------------

fn is_state(row: &Value, state: &str) -> bool {
    field(row, "state").and_then(Value::as_str) == Some(state)
}

/// gen3 `late(rows)`: running lanes past the first-commit deadline.
fn late(rows: &[Value]) -> Vec<&Value> {
    rows.iter().filter(|r| is_state(r, "no commit past the deadline")).collect()
}

/// gen3 `stranded(rows)`: finished lanes whose work main lacks (a light read never proves `ahead`/`dirty`, so this is
/// empty exactly as gen3's non-full `rows()` left it).
fn stranded(rows: &[Value]) -> Vec<&Value> {
    rows.iter()
        .filter(|r| {
            is_state(r, "ended without landing")
                && !truthy_opt(field(r, "superseded_by"))
                && (num_of(r, "ahead").unwrap_or(0.0) > 0.0 || num_of(r, "dirty").unwrap_or(0.0) > 0.0)
        })
        .collect()
}

/// gen3 `unplaced(rows)`: finished lanes whose land outcome a FAILED read left UNKNOWN.
fn unplaced(rows: &[Value]) -> Vec<&Value> {
    rows.iter()
        .filter(|r| is_state(r, "UNKNOWN") && field(r, "running") == Some(&Value::Bool(false)) && truthy_opt(field(r, "git_unknown")))
        .collect()
}

/// gen3 `_left(row)`.
fn left(row: &Value) -> String {
    let mut bits = Vec::new();
    if let Some(ahead) = int_of(row, "ahead").filter(|a| *a > 0) {
        bits.push(format!("{ahead} commit{} off main", if ahead == 1 { "" } else { "s" }));
    }
    if let Some(dirty) = int_of(row, "dirty").filter(|d| *d > 0) {
        bits.push(format!("{dirty} uncommitted"));
    }
    if bits.is_empty() { "?".to_owned() } else { bits.join(", ") }
}

fn label_of(row: &Value) -> String {
    text_of(row, "label").unwrap_or_default()
}

/// gen3 `exception_line(rows, now)`: the late, stranded and unplaced counts, or None when there are none.
pub fn exception_line(rows: &[Value], k: &Knobs) -> Option<String> {
    let names = k.note_max_names.max(0) as usize;
    let deadline = k.first_commit_min;
    let mut parts = Vec::new();
    let mut gone = late(rows);
    gone.sort_by(|a, b| {
        num_of(b, "age_min").unwrap_or(0.0)
            .partial_cmp(&num_of(a, "age_min").unwrap_or(0.0))
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| label_of(a).cmp(&label_of(b)))
    });
    if !gone.is_empty() {
        let listed: Vec<String> = gone.iter().take(names).map(|r| format!("{} ({}m)", short(Some(&label_of(r))), num_of(r, "age_min").unwrap_or(0.0) as i64)).collect();
        let n = gone.len();
        parts.push(format!(
            "{n} lane{} {} no commit past {deadline} min: {}{}",
            if n == 1 { "" } else { "s" },
            if n == 1 { "has" } else { "have" },
            listed.join(", "),
            if n > names { format!(", +{}", n - names) } else { String::new() }
        ));
    }
    let mut left_rows = stranded(rows);
    left_rows.sort_by(|a, b| {
        num_of(a, "ended_at").unwrap_or(0.0)
            .partial_cmp(&num_of(b, "ended_at").unwrap_or(0.0))
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| label_of(a).cmp(&label_of(b)))
    });
    if !left_rows.is_empty() {
        let listed: Vec<String> = left_rows.iter().take(names).map(|r| format!("{} ({})", short(Some(&label_of(r))), left(r))).collect();
        let n = left_rows.len();
        parts.push(format!(
            "{n} ended without landing: {}{}",
            listed.join(", "),
            if n > names { format!(", +{}", n - names) } else { String::new() }
        ));
    }
    let mut open = unplaced(rows);
    open.sort_by(|a, b| {
        num_of(a, "ended_at").unwrap_or(0.0)
            .partial_cmp(&num_of(b, "ended_at").unwrap_or(0.0))
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| label_of(a).cmp(&label_of(b)))
    });
    if !open.is_empty() {
        let listed: Vec<String> = open.iter().take(names).map(|r| short(Some(&label_of(r)))).collect();
        let n = open.len();
        parts.push(format!(
            "{n} finished with land outcome UNKNOWN (a read failed): {}{}",
            listed.join(", "),
            if n > names { format!(", +{}", n - names) } else { String::new() }
        ));
    }
    (!parts.is_empty()).then(|| parts.join("; "))
}

// -- the view (`spawn_view`) -------------------------------------------------------------------------------------------

/// gen3 `spawn_view(ledger, now)`: `{seat: {"exception": HEAD+said+" (fleet q lanes)"|null, "lanes": [{head, words,
/// trees, class}]}}`. `seats` is the lane census's per-seat light rows (`laneend::LaneRead`'s answer); `project` names a
/// seat's project (None: unread, so every other seat's lanes count, as gen3's `not own` branch). A seat whose rows are
/// Err is left out — its reader skips the lane lines.
pub fn spawn_view(
    seats: &BTreeMap<String, Result<Vec<Value>, String>>,
    project: &dyn Fn(&str) -> Option<String>,
    k: &Knobs,
) -> Map<String, Value> {
    // Every seat's live lanes once, for the project overlap (gen3's `recent` pass over `recent_only` rows; gen5's rows
    // carry the one census verdict for every seat).
    let mut recent: BTreeMap<String, Vec<&Value>> = BTreeMap::new();
    for (name, got) in seats {
        if let Ok(rows) = got {
            recent.insert(name.clone(), rows.iter().filter(|r| field(r, "running") == Some(&Value::Bool(true)) && !is_state(r, LANDED)).collect());
        }
    }
    let mut out = Map::new();
    for (seat, got) in seats {
        let Ok(rows) = got else { continue };
        let said = exception_line(rows, k);
        let mut lanes: Vec<(&str, &Value)> = rows
            .iter()
            .filter(|r| field(r, "running") == Some(&Value::Bool(true)) && !is_state(r, LANDED))
            .map(|r| (seat.as_str(), r))
            .collect();
        let own = project(seat);
        for (name, rows) in &recent {
            if name == seat {
                continue;
            }
            if let Some(own) = &own {
                if project(name).as_ref() != Some(own) {
                    continue;
                }
            }
            lanes.extend(rows.iter().map(|r| (name.as_str(), *r)));
        }
        let entries: Vec<Value> = lanes
            .iter()
            .map(|(name, r)| {
                let subj = lane_subject(r, k);
                json!({
                    "head": lane_head(name, r),
                    "words": subj.words.iter().collect::<Vec<_>>(),
                    "trees": subj.trees.iter().collect::<Vec<_>>(),
                    "class": subj.class,
                })
            })
            .collect();
        out.insert(
            seat.clone(),
            json!({
                "exception": said.map(|s| format!("{HEAD}{s} (fleet q lanes)")),
                "lanes": entries,
            }),
        );
    }
    out
}

/// The published document (`native-lane-spawn.json`): `{v:1, at, max_age_s, seats: spawn_view(...)}`.
pub fn document(seats: &BTreeMap<String, Result<Vec<Value>, String>>, project: &dyn Fn(&str) -> Option<String>, k: &Knobs, now: f64, max_age_s: f64) -> Value {
    json!({
        "v": 1,
        "at": now,
        "max_age_s": max_age_s,
        "seats": spawn_view(seats, project, k),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn knobs() -> Knobs {
        Knobs::of(&Map::new()).unwrap()
    }

    fn row(seat_label: &str, running: bool, state: &str) -> Value {
        json!({
            "label": seat_label,
            "running": running,
            "state": state,
            "worktree": "/srv/fleet/repo-wt/alpha",
            "branch": "lane/alpha",
            "class": Value::Null,
            "age_min": 30.0,
            "commits": 2,
            "ended_at": 0.0,
            "ahead": 0,
            "dirty": 0,
            "git_unknown": false,
        })
    }

    /// The published document's shape is the contract the native `lane.spawn_lines` reader reads: `{v:1, at,
    /// max_age_s, seats: {seat: {exception, lanes: [{head, words, trees, class}]}}}` (gen3 `spawn_view` +
    /// `publish_native_lanes`).
    #[test]
    fn the_document_carries_each_seats_exception_and_live_lanes() {
        let mut seats: BTreeMap<String, Result<Vec<Value>, String>> = BTreeMap::new();
        seats.insert(
            "seat-a".into(),
            Ok(vec![
                row("audit the ledger", true, "running"),
                row("a landed one", true, "landed"),
                row("a stale one", false, "ended without landing"),
            ]),
        );
        seats.insert("seat-b".into(), Err("the census did not read".into()));
        let project = |_: &str| Some("proj".to_string());
        let doc = document(&seats, &project, &knobs(), 1_800_000_000.0, 480.0);
        assert_eq!(doc["v"], json!(1));
        assert_eq!(doc["at"], json!(1_800_000_000.0));
        assert_eq!(doc["max_age_s"], json!(480.0));
        let view = &doc["seats"];
        // A seat whose rows did not read is left out (its reader skips the lane lines).
        assert!(view.get("seat-b").is_none(), "{view}");
        let seat = &view["seat-a"];
        assert_eq!(seat["exception"], Value::Null, "no late/stranded/unplaced row: {seat}");
        let lanes = seat["lanes"].as_array().unwrap();
        // The landed and ended rows are no live lanes; only the running one is published.
        assert_eq!(lanes.len(), 1, "{lanes:?}");
        let lane = &lanes[0];
        for key in ["head", "words", "trees", "class"] {
            assert!(lane.get(key).is_some(), "a published lane carries {key}: {lane}");
        }
        assert!(lane["head"].as_str().unwrap().starts_with(HEAD), "{lane}");
        assert!(lane["head"].as_str().unwrap().contains("overlaps this brief: "), "{lane}");
        assert!(lane["words"].as_array().unwrap().iter().any(|w| w == "audit"), "{lane}");
        assert!(lane["trees"].as_array().unwrap().iter().any(|t| t == "alpha"), "{lane}");
    }

    /// gen3 `exception_line`: a lane past the first-commit deadline is the seat's exception line, headed and suffixed
    /// as `fleet q lanes` prints it.
    #[test]
    fn a_lane_past_the_first_commit_deadline_is_the_exception_line() {
        let mut seats: BTreeMap<String, Result<Vec<Value>, String>> = BTreeMap::new();
        seats.insert("seat-a".into(), Ok(vec![row("audit the ledger", true, "no commit past the deadline")]));
        let project = |_: &str| None;
        let doc = document(&seats, &project, &knobs(), 1_800_000_000.0, 480.0);
        let said = doc["seats"]["seat-a"]["exception"].as_str().unwrap();
        assert!(said.starts_with(HEAD), "{said}");
        assert!(said.contains("1 lane has no commit past 20 min"), "{said}");
        assert!(said.ends_with("(fleet q lanes)"), "{said}");
    }

    /// gen3's project overlap: with the seat's project known, another project's lanes do not count; with it unread
    /// (`None`), every other seat's lanes do (the `not own` branch).
    #[test]
    fn the_project_scopes_whose_lanes_count() {
        let mut seats: BTreeMap<String, Result<Vec<Value>, String>> = BTreeMap::new();
        seats.insert("seat-a".into(), Ok(vec![row("mine", true, "running")]));
        seats.insert("seat-b".into(), Ok(vec![row("theirs", true, "running")]));
        // seat-a's project is proj-a; seat-b's is proj-b: seat-a's view holds only its own lane.
        let scoped = |seat: &str| match seat {
            "seat-a" => Some("proj-a".to_string()),
            "seat-b" => Some("proj-b".to_string()),
            _ => None,
        };
        let doc = document(&seats, &scoped, &knobs(), 1_800_000_000.0, 480.0);
        assert_eq!(doc["seats"]["seat-a"]["lanes"].as_array().unwrap().len(), 1, "{doc}");
        // seat-a's project unread: seat-b's lane counts too (gen3 `not own`).
        let unread = |_: &str| None;
        let doc = document(&seats, &unread, &knobs(), 1_800_000_000.0, 480.0);
        assert_eq!(doc["seats"]["seat-a"]["lanes"].as_array().unwrap().len(), 2, "{doc}");
    }
}
