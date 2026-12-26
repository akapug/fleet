//! Two sources, read by program, no conversation text:
//! - the settings ledger (`settings-changes.jsonl`), through the one swing detector [`fleetd_store::settings::swings`]:
//!   a write whose value equals a value the key held earlier is a RETURN, and [`returns_between`] names the change it
//!   returns to;
//! - git on main: a commit whose message says it turns a decision back, or whose diff restores lines an earlier commit
//!   in the window took out.
//!
//! The question asked of each is the same on both: does the LATER reason (the ledger's `why`, the commit's message) name
//! the EARLIER one, by its date, its sha, its row, or the words of its own reason? A turnback that does is NAMED; one
//! that does not is the fleet re-litigating itself, and that is what this counts.
//!
//! Realm is the seat record's own claim ([`fleetd_seats::realms`]), the one lookup the spawn door and `fleet expert who`
//! use; a turnback no claim reaches is `unclaimed`, never dropped. Weeks are Monday-start UTC weeks, the page's rows.

use fleetd_seats::realms::Claim;
use fleetd_store::settings::products::Product;
use fleetd_store::settings::swings::{returns_between, Swing};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::process::Command;

/// A turnback pairs with the decision it turns back only inside this many days: older than that the fleet has moved on,
/// and a reason naming it would be naming a stranger.
/// A turnback pairs with the decision it turns back only inside this many days: older than that the fleet has moved on,
/// and a reason naming it would be naming a stranger.
pub const PAIR_DAYS: i64 = 21;

/// How many of the unnamed turnbacks the page lists, dearest (newest) first.
pub const DEAREST: usize = 10;


/// The words that mark a commit as turning a decision back, read on its message alone.
const TURN_BACK_WORDS: [&str; 8] =
    ["revert", "reverts", "reverted", "undo", "put back", "puts back", "roll back", "rolls back"];

/// One decision turned back, from either source.
#[derive(Clone, Debug)]
pub struct Turnback {
    /// Where it was read: the settings ledger, or git on main.
    pub source: &'static str,
    /// The key (ledger) or the commit sha (git).
    pub subject: String,
    /// The path or words the realm is asked of: a key's own value paths, or the commit's changed files.
    pub ask: String,
    /// When the turnback happened, epoch seconds.
    pub at: f64,
    /// When the decision it turns back happened, epoch seconds; `None` when nothing named it.
    pub first_at: Option<f64>,
    /// The later reason, as written: the ledger's `why`, or the commit's message.
    pub why: String,
    /// The earlier reason, as written; "" when it named none.
    pub first_why: String,
    /// Which seat keeps it, by the claims; `None` where no claim reaches.
    pub realm: Option<String>,
}

/// The count of one realm in one week.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Cell {
    pub turned_back: usize,
    pub named: usize,
    pub unnamed: usize,
}

impl Cell {
    fn add(&mut self, named: bool) {
        self.turned_back += 1;
        if named {
            self.named += 1;
        } else {
            self.unnamed += 1;
        }
    }

}

impl Turnback {
    /// Whether this turnback's reason names the decision it turns back: by date, sha, or its own words.
    fn named(&self) -> bool {
        names_the_earlier(&self.why, self.first_at, &self.first_why, Some(&self.subject))
    }
}

/// Monday 00:00 UTC of the week `at` falls in, epoch seconds. Day 0 (1970-01-01) was a Thursday, so a day's index in
/// its Monday-start week is `(days + 3) mod 7`, and the Monday before it is `days - index`.
pub fn week_of(at: f64) -> f64 {
    let days = (at / 86_400.0).floor() as i64;
    (days - (days + 3).rem_euclid(7)) as f64 * 86_400.0
}

pub fn week_label(at: f64) -> String {
    let (_, m, d) = fleetd_infra::time::civil_from_days((week_of(at) / 86_400.0).floor() as i64);
    format!("{m:02}-{d:02}")
}

/// Whether a reason names an earlier change: by its date, its sha, or the words of its own reason (two or more of
/// the earlier reason's words standing in the later one).
pub fn names_the_earlier(why: &str, first_at: Option<f64>, first_why: &str, sha: Option<&str>) -> bool {
    let why = why.to_lowercase();
    if let Some(at) = first_at {
        let (_, m, d) = fleetd_infra::time::civil_from_days((at / 86_400.0).floor() as i64);
        if why.contains(&format!("{m:02}-{d:02}")) || why.contains(&format!("{m}-{d}")) {
            return true;
        }
    }
    if let Some(sha) = sha.filter(|s| s.len() >= 7) {
        if why.contains(&sha[..7].to_lowercase()) || why.contains(&sha.to_lowercase()) {
            return true;
        }
    }
    let words: BTreeSet<String> = first_why
        .split(|c: char| !(c.is_alphanumeric() || c == '-' || c == '_'))
        .map(str::to_lowercase)
        .filter(|w| w.len() > 3)
        .collect();
    words.iter().filter(|w| why.contains(w.as_str())).count() >= 2
}

/// The realm of an ask: the seat whose claim holds most of it. The one lookup is [`Realms::keeper`], which needs the
/// seat records' home; here the claims come from the caller, so only the seat whose claim holds ONE wins: a claim over
/// two seats answers neither, and no claim answers `unclaimed` on the page.
pub fn realm_of(claims: &[Claim], ask: &str) -> Option<String> {
    let asked: BTreeSet<String> = ask.split(|c: char| !(c.is_alphanumeric() || c == '/' || c == '.' || c == '-' || c == '_'))
        .filter(|w| w.len() > 2)
        .map(str::to_lowercase)
        .collect();
    let holds = |c: &Claim| c.holds_word(&asked);
    let mut best: Vec<(usize, &Claim)> = Vec::new();
    for c in claims {
        let n = holds(c);
        if n == 0 {
            continue;
        }
        if best.first().is_some_and(|(top, _)| *top > n) {
            continue;
        }
        best.retain(|(top, _)| *top == n);
        best.push((n, c));
    }
    (best.len() == 1).then(|| best.first().map(|(_, c)| c.seat.clone()))?
}

/// The settings ledger's turnbacks in the window, each asked of the realm its own key's paths claim.
pub fn from_ledger(product: &Product, first: &str, last: &str, claims: &[Claim]) -> Vec<Turnback> {
    returns_between(product, first, last)
        .into_iter()
        .filter_map(|swing: Swing| {
            let at = fleetd_infra::time::parse_ts_epoch(&swing.ts)?;
            let first_at = fleetd_infra::time::parse_ts_epoch(&swing.was_ts).filter(|was| at - was <= PAIR_DAYS as f64 * 86_400.0);
            let ask = paths_of(&format!("{} {} {}", swing.to, swing.from, swing.key));
            let realm = realm_of(claims, &ask);
            Some(Turnback {
                source: "settings ledger",
                subject: swing.key,
                ask,
                at,
                first_at,
                why: swing.why,
                first_why: swing.was_why,
                realm,
            })
        })
        .collect()
}

/// The path beginnings held in a text: the realm is asked of what the change itself touches.
fn paths_of(text: &str) -> String {
    text.split(|c: char| !(c.is_alphanumeric() || matches!(c, '/' | '.' | '-' | '_')))
        .filter(|w| w.contains('/'))
        .take(8)
        .collect::<Vec<_>>()
        .join(" ")
}

/// The turnbacks git on main holds in the window: a commit whose message turns a decision back, or whose diff restores
/// lines an earlier commit in the window took out. Each names the decision it turns back when its diff shows one.
pub fn from_git(repo: &Path, first: f64, last: f64, claims: &[Claim]) -> Vec<Turnback> {
    let since = fleetd_infra::time::epoch_ts_f64(first);
    let until = fleetd_infra::time::epoch_ts_f64(last);
    let out = Command::new("git")
        .arg("-C").arg(repo)
        .args(["log", "--no-merges", "--since", since.as_str(), "--until", until.as_str(), "--reverse", "-p", "--unified=0",
            "--date-order", "--pretty=format:%x1e%H%x1f%at%x1f%s%x1f%b%x1f"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default();
    let commits = split_commits(&out);
    // What each commit took out, oldest first: a later commit that puts one of those lines back turned a decision back.
    let mut taken_out: HashMap<String, (String, f64)> = HashMap::new();
    for (sha, at, _, _, removed) in &commits {
        for line in removed {
            taken_out.entry(line.clone()).or_insert_with(|| (sha.clone(), *at));
        }
    }
    commits.into_iter().filter_map(|(sha, at, message, added, _removed)| {
        let said = TURN_BACK_WORDS.iter().any(|w| message.to_lowercase().contains(w));
        let restored = added.iter().find_map(|line| taken_out.get(line).filter(|(by, _)| by.as_str() != sha.as_str()));
        if !said && restored.is_none() {
            return None;
        }
        let first = restored.map(|(by, at)| (by.clone(), *at));
        let first_why = first.as_ref().map(|(by, at)| format!("commit {by} on {}", fleetd_infra::time::epoch_ts_f64(*at))).unwrap_or_default();
        let ask = format!("{sha} {message}");
        let realm = realm_of(claims, &paths_of(&ask));
        Some(Turnback {
            source: "git on main",
            subject: sha.clone(),
            ask,
            at,
            first_at: first.map(|(_, at)| at),
            why: message.clone(),
            first_why,
            realm,
        })
    }).collect()
}

/// One `git log -p` stream as commits: sha, epoch, message, the lines it added, the lines it took out.
/// One commit of the stream: sha, epoch, message, the lines it added, the lines it took out.
type Patch = (String, f64, String, Vec<String>, Vec<String>);

fn split_commits(stream: &str) -> Vec<Patch> {
    let mut out = Vec::new();
    for chunk in stream.split('\x1e') {
        let mut parts = chunk.split('\x1f');
        let (Some(sha), Some(at), Some(subject)) = (parts.next(), parts.next(), parts.next()) else { continue };
        let sha = sha.trim().to_owned();
        if sha.is_empty() {
            continue;
        }
        let at = at.trim().parse::<f64>().unwrap_or(0.0);
        let message = format!("{} {}", subject.trim(), parts.next().unwrap_or("").trim());
        let (mut added, mut removed) = (Vec::new(), Vec::new());
        for line in chunk.lines() {
            let first = line.chars().next();
            if first == Some('+') && !line.starts_with("+++") {
                added.push(line[1..].to_owned());
            } else if first == Some('-') && !line.starts_with("---") {
                removed.push(line[1..].to_owned());
            }
        }
        out.push((sha, at, message, added, removed));
    }
    out
}

/// The table: `(week label, realm)` to its count, plus the dearest unnamed turnbacks, newest first.
pub fn table(turnbacks: &[Turnback]) -> (BTreeMap<(String, String), Cell>, Vec<&Turnback>) {
    let mut cells: BTreeMap<(String, String), Cell> = BTreeMap::new();
    for t in turnbacks {
        cells.entry((week_label(t.at), t.realm.clone().unwrap_or_else(|| "unclaimed".to_owned())))
            .or_default()
            .add(t.named());
    }
    let mut unnamed: Vec<&Turnback> = turnbacks.iter().filter(|t| !t.named()).collect();
    unnamed.sort_by(|a, b| b.at.total_cmp(&a.at));
    unnamed.truncate(DEAREST);
    (cells, unnamed)
}

/// The page for the journal: one line per realm and week, then the dearest unnamed turnbacks, each with both dates and
/// both reasons. `scanned_git` says whether the git source read; a page that did not is told so on its face.
pub fn page(first_at: f64, last_at: f64, cells: &BTreeMap<(String, String), Cell>, dearest: &[&Turnback], scanned_git: bool) -> String {
    let day = |at: f64| fleetd_infra::time::epoch_ts_f64(at);
    let mut out = vec![format!(
        "# Turnbacks, per realm and week, {} to {}\n\n",
        day(first_at), day(last_at)
    )];
    out.push(format!(
        "Read by program, no conversation text. Two sources: the settings ledger (a write back to a value the key held \
         earlier inside {} days), and git on main (a commit whose message turns a decision back, or whose diff restores \
         lines an earlier commit took out). NAMED means the later reason names the earlier one by date, sha or its own \
         words; WITHOUT is the fleet deciding again without saying when.\n",
        PAIR_DAYS
    ));
    if !scanned_git {
        out.push("\nGIT: not read. Every count below is the settings ledger's alone.\n".to_owned());
    }
    out.push("\n| week | realm | turned back | last time named | without |\n|---|---|---|---|---|\n".to_owned());
    let mut totals = Cell::default();
    for ((week, realm), cell) in cells {
        out.push(format!("| {week} | {realm} | {} | {} | {} |\n", cell.turned_back, cell.named, cell.unnamed));
        totals.turned_back += cell.turned_back;
        totals.named += cell.named;
        totals.unnamed += cell.unnamed;
    }
    out.push(format!("| all |  | {} | {} | {} |\n", totals.turned_back, totals.named, totals.unnamed));
    out.push(format!("\n## The {DEAREST} dearest without a last time named\n"));
    for t in dearest {
        let first = t.first_at.map_or("no earlier change named".to_owned(), day);
        out.push(format!(
            "- {} {} `{}`: {} (first: {}, {}), by {}: {}\n",
            day(t.at), t.source, t.subject, t.why.replace('\n', " "), first,
            t.realm.as_deref().unwrap_or("unclaimed"), t.realm.as_deref().unwrap_or("unclaimed"), t.first_why
        ));
    }
    out.join("")
}

/// Write `text` to `<journal>/<name>`, the journal folder `compaction.fold_journal_dirs` names.
// writes: fleet's own
pub fn write_page(journal_dirs: Option<&Value>, name: &str, text: &str) -> Result<PathBuf, String> {
    let dir = journal_dirs.and_then(Value::as_array).and_then(|all| all.iter().find_map(Value::as_str))
        .map(str::trim).filter(|d| !d.is_empty())
        .ok_or("compaction.fold_journal_dirs names no journal folder")?;
    let dir = PathBuf::from(expand_tilde(dir));
    std::fs::create_dir_all(&dir).map_err(|e| format!("{} did not open ({e})", dir.display()))?;
    let path = dir.join(name);
    std::fs::write(&path, text).map_err(|e| format!("{} did not write ({e})", path.display()))?;
    Ok(path)
}

fn expand_tilde(path: &str) -> String {
    path.strip_prefix("~/")
        .map_or_else(|| path.to_owned(), |rest| format!("{}/{}", std::env::var("HOME").unwrap_or_default(), rest))
}
