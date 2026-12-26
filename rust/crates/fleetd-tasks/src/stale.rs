//! The timer's pass also withdraws the chat asks whose every named task ended after they were written ([`end_asks`]).

use crate::git::{Git, How};
use crate::settings::Settings;
use crate::text::repr;
use crate::{argv, clock, record, Tasks, TaskUnion};
use fleetd_infra::duty::CliAnswer;
use fleetd_infra::pyjson::{self, PyJson};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Instant;

const SCHEMA: &str = "fleet-stale-sweep/1";
const OPEN: [&str; 2] = ["open", "in_progress"];
const SENDER: &str = "stale-bot";
const FLAGS: [&str; 5] = ["--dry-run", "--apply", "--quiet", "--json", "--ensure-timer"];

const TRUNK_GIT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
const TRUNK_LOG_MAX: usize = 20_000;

const USAGE: &str = "usage: fleet stale sweep [--dry-run] [--apply] [--quiet] [--json] [--ensure-timer]
       fleet stale doctor
  One housekeeping pass over the open task rows: every row untouched past stale.untouched_after_s is named in ONE
  digest per owner, posted to the alerts room, each line proposing a disposition (CONCUR keeps the row, OVERRULE
  says why). The pass writes no ledger row: it proposes and never cancels, closes or claims. --dry-run decides and
  writes nothing; --apply is the default; --quiet records the pass without posting. --ensure-timer reports the
  cadence the door renders (routes.json timers.stale); nothing installs itself here.";

fn lines(text: &str) -> Vec<String> {
    text.split('\n').map(str::to_owned).collect()
}

fn refused(text: &str, rc: i32) -> CliAnswer {
    CliAnswer { lines: Vec::new(), notes: lines(text), rc }
}

pub fn writes(words: &[String]) -> bool {
    words.len() >= 2 && words[0] == "stale" && words[1] == "sweep" && !argv::asks_help(words) && !words.iter().any(|w| w == "--dry-run")
}

pub fn command(tasks: &Tasks, st: &Settings, words: &[String]) -> CliAnswer {
    let args = &words[1.min(words.len())..];
    let answer = verb(tasks, st, args);
    if argv::asks_help(words) {
        as_help(answer)
    } else {
        answer
    }
}

fn as_help(answer: CliAnswer) -> CliAnswer {
    if answer.rc != 2 {
        return answer;
    }
    let mut text = Vec::new();
    for line in answer.lines.iter().chain(&answer.notes) {
        let mut line = line.clone();
        for ask in [" --help asks for usage", " -h asks for usage", "--help asks for usage", "-h asks for usage"] {
            line = line.replace(ask, "");
        }
        let line = line.trim_end();
        if !line.is_empty() && !line.ends_with(':') {
            text.push(line.find("usage:").map_or(line, |at| &line[at..]).to_owned());
        }
    }
    CliAnswer::out(0, text)
}

fn verb(tasks: &Tasks, st: &Settings, words: &[String]) -> CliAnswer {
    let sweeping = words.first().is_some_and(|w| w == "sweep") && !words[1..].iter().any(|w| w == "-h" || w == "--help");
    let mut unavailable = Vec::new();
    let mut rows = Default::default();
    let mut propose = false;
    if sweeping {
        match fold_read(st, tasks) {
            // `serve` ages the view itself; the routed union's rows are the same read's second half and stay unused here.
            Ok((view, _rows)) => (rows, propose) = (view, true),
            Err(why) => unavailable.push(format!(
                "task fold unread: {why}; the propose-dispatch half is closed on an unread fold, so nothing was proposed"
            )),
        }
    }
    let post = propose && !words.iter().any(|w| w == "--dry-run" || w == "--ensure-timer");
    let store = tasks.chat_store();
    serve(tasks.root(), &store, st, words, &rows, post, &unavailable)
}

fn serve(root: &Path, store: &fleetd_chat::ChatStore, st: &Settings, words: &[String], rows: &crate::union::View, post: bool, unavailable: &[String]) -> CliAnswer {
    if words.is_empty() || matches!(words[0].as_str(), "-h" | "--help" | "help") {
        return CliAnswer::out(0, lines(USAGE));
    }
    let (sub, rest) = (&words[0], &words[1..]);
    if sub != "sweep" {
        return match sub.as_str() {
            "doctor" if rest.is_empty() => doctor(root, st),
            "doctor" => refused(USAGE, 2),
            "redispatch" => refused("fleet stale redispatch is not served by this release: the sweep PROPOSES in the alerts room and never records a successor; reassign the row in `fab task` with the reviewer named there", 2),
            _ => refused(&format!("fleet stale: unknown subverb {} (want: sweep|doctor)\n{USAGE}", repr(sub)), 2),
        };
    }
    if let Some(bad) = rest.iter().find(|w| !FLAGS.contains(&w.as_str())) {
        return refused(&format!("fleet stale sweep: unknown flag {}\n{USAGE}", repr(bad)), 2);
    }
    let has = |flag: &str| rest.iter().any(|w| w == flag);
    if has("--apply") && has("--dry-run") {
        return refused("fleet stale sweep: --apply and --dry-run contradict each other — nothing was done", 2);
    }
    if has("--ensure-timer") {
        return CliAnswer::out(0, vec!["fleet stale sweep: the cadence is managed by fleet-stale-bot.timer (configured via timers.stale); nothing installs itself here".into()]);
    }
    if !st.stale_sweep {
        return CliAnswer::out(0, vec!["stale.sweep is off; nothing swept".into()]);
    }
    let dry = has("--dry-run");
    let poster = |owner: &str, text: &str, key: &str| post_digest(store, st, owner, text, key);
    let report = sweep(root, st, rows, clock::now(), !dry, has("--quiet"), post.then_some(&poster as &dyn Fn(&str, &str, &str) -> Result<bool, String>), unavailable);
    if has("--json") {
        return CliAnswer::out(if report.unavailable.is_empty() { 0 } else { 1 }, vec![pyjson::dumps_indented(&report.json(), 1)]);
    }
    let mut notes: Vec<String> = report.unavailable.iter().map(|why| format!("fleet stale sweep: source UNAVAILABLE — {why} (its rows are UNKNOWN, not fine)")).collect();
    notes.extend(report.failed.iter().map(|(owner, why)| format!("fleet stale sweep: digest to @{owner} FAILED to post: {why} — its rows stay unlatched and re-propose next sweep")));
    let rc = if (!report.unavailable.is_empty() && report.swept == 0) || !report.failed.is_empty() { 1 } else { 0 };
    CliAnswer { lines: report.lines(dry), notes, rc }
}

struct Item {
    id: String,
    owner: String,
    title: String,
    age_s: i64,
}

struct Late {
    id: String,
    owner: String,
    title: String,
    past_s: i64,
}

fn stamp(value: Option<&Value>) -> Option<f64> {
    match value? {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => clock::parse_stamp(s),
        _ => None,
    }
}

fn text_of(row: &Map<String, Value>, key: &str) -> String {
    match row.get(key) {
        Some(Value::String(s)) => s.trim().to_owned(),
        None | Some(Value::Null) | Some(Value::Bool(false)) => String::new(),
        Some(other) => other.to_string(),
    }
}

fn aged<R: std::borrow::Borrow<Map<String, Value>>>(rows: &BTreeMap<String, R>, now: f64, bound: u64) -> (Vec<Item>, u64) {
    let (mut out, mut unmeasured) = (Vec::new(), 0);
    for (id, row) in rows {
        let row: &Map<String, Value> = row.borrow();
        if !OPEN.contains(&row.get("status").and_then(Value::as_str).unwrap_or("")) {
            continue;
        }
        let first = row.get("last_updated").filter(|v| !matches!(v, Value::Null | Value::Bool(false)) && v.as_str() != Some(""));
        let Some(at) = stamp(first.or(row.get("ts"))) else {
            unmeasured += 1;
            continue;
        };
        let age = now - at;
        if age < bound as f64 {
            continue;
        }
        out.push(Item { id: id.clone(), owner: text_of(row, "owner"), title: text_of(row, "title"), age_s: age as i64 });
    }
    out.sort_by(|a, b| b.age_s.cmp(&a.age_s).then_with(|| a.id.cmp(&b.id)));
    (out, unmeasured)
}

/// A row's due is read the way its own clock reads it: a number as an instant, a stamp as its instant. A row with NO due
/// at all is neither late nor unread — an open row with no clock is what `fab task add`'s own `--recheck` answers, and
/// counting it either way would be reading a missing number as a fault. A due that IS there and does not read is the
/// unread one, counted and named. A row the fold answers as CLOSED is not late, in either record's word
/// (`crate::record::closed`: a native row's `state`, a routed row's `status`).
fn due_past<R: std::borrow::Borrow<Map<String, Value>>>(rows: &BTreeMap<String, R>, now: f64, bound: u64) -> (Vec<Late>, u64) {
    let (mut out, mut unread) = (Vec::new(), 0);
    for (id, row) in rows {
        let row: &Map<String, Value> = row.borrow();
        if crate::record::closed(row) {
            continue;
        }
        if fleetd_bones::row_block::after_wait(row).is_some() {
            continue;
        }
        let held = row.get("due").filter(|v| !matches!(v, Value::Null | Value::Bool(false)));
        let Some(due) = held.and_then(|v| stamp(Some(v))) else {
            // No due at all is not a fault; a due that is there and does not read is, and is counted.
            if held.is_some() {
                unread += 1;
            }
            continue;
        };
        let past = now - due;
        if past < bound as f64 {
            continue;
        }
        out.push(Late { id: id.clone(), owner: text_of(row, "owner"), title: text_of(row, "title"), past_s: past as i64 });
    }
    out.sort_by(|a, b| b.past_s.cmp(&a.past_s).then_with(|| a.id.cmp(&b.id)));
    (out, unread)
}

#[derive(Debug)]
struct Proposal {
    id: String,
    /// Who answers it: the project's authored lead, or the project itself when nobody is named to answer.
    who: String,
    proposed_by: String,
    /// How long the proposal has stood, in seconds.
    held_s: i64,
    /// How it is confirmed, or what makes a lead able to confirm it — the SAME words `fab task show` prints for this
    /// row (`crate::verbs::close::way_out`), never a second wording.
    command: String,
}

#[derive(Debug)]
struct Landed {
    id: String,
    owner: String,
    title: String,
    /// How long ago the naming commit reached the trunk, in seconds.
    age_s: i64,
    sha: String,
}

fn marked_waits(row: &Map<String, Value>) -> bool {
    row.get("refs")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .any(|r| r.starts_with("waits:"))
}

fn last_note(row: &Map<String, Value>) -> Option<f64> {
    let newest = row
        .get("comments")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|c| stamp(c.get("at")))
        .fold(None, |best: Option<f64>, at| Some(best.map_or(at, |b| b.max(at))));
    newest.or_else(|| ["created", "at", "ts"].iter().find_map(|k| stamp(row.get(*k))))
}

fn proposals<R: std::borrow::Borrow<Map<String, Value>>>(
    root: &Path,
    rows: &BTreeMap<String, R>,
    now: f64,
    reach_s: u64,
) -> (Vec<Proposal>, u64) {
    let (mut out, mut unled) = (Vec::new(), 0u64);
    for (id, row) in rows {
        let row: &Map<String, Value> = row.borrow();
        if crate::record::closed(row) || marked_waits(row) {
            continue;
        }
        let Some(proposal) = row.get("close_proposal").filter(|p| p.is_object()) else { continue };
        let at = stamp(proposal.get("at")).or_else(|| last_note(row)).unwrap_or(now);
        if now - at > reach_s as f64 {
            continue;
        }
        let project = crate::verbs::tagged_project(row);
        let key = project.and_then(|p| crate::custodyserve::project_key(root, Some(p)));
        let policy = fleetd_seats::team::home_policy(root);
        let team: Result<Option<fleetd_seats::team::Team>, String> = match (&key, &policy) {
            (Some(key), Ok(policy)) => fleetd_seats::team::team_of(root, key, policy),
            (Some(_), Err(why)) => Err(why.clone()),
            (None, _) => Ok(None),
        };
        let named = team.as_ref().ok().and_then(Option::as_ref).and_then(|t| t.lead());
        if named.is_none() {
            unled += 1;
        }
        out.push(Proposal {
            id: id.clone(),
            who: named.unwrap_or_else(|| project.unwrap_or("<no project>").to_owned()),
            proposed_by: proposal.get("by").and_then(Value::as_str).unwrap_or_default().to_owned(),
            held_s: (now - at).max(0.0) as i64,
            command: crate::verbs::close::way_out(row, project, &team, proposal),
        });
    }
    out.sort_by(|a, b| a.held_s.cmp(&b.held_s).then_with(|| a.id.cmp(&b.id)));
    (out, unled)
}

fn landed<R: std::borrow::Borrow<Map<String, Value>>>(
    rows: &BTreeMap<String, R>,
    commits: &[(String, f64, String)],
    now: f64,
    reach_s: u64,
) -> (Vec<Landed>, u64) {
    let (mut out, mut unread) = (Vec::new(), 0u64);
    for (id, row) in rows {
        let row: &Map<String, Value> = row.borrow();
        if crate::record::closed(row) || marked_waits(row) {
            continue;
        }
        let Some(note) = last_note(row) else {
            unread += 1;
            continue;
        };
        let Some((sha, at, _)) = commits.iter().find(|(_, _, msg)| crate::resident::rowclock::cites(msg, id)) else {
            continue;
        };
        if now - at > reach_s as f64 || *at <= note {
            continue;
        }
        out.push(Landed {
            id: id.clone(),
            owner: text_of(row, "owner"),
            title: text_of(row, "title"),
            age_s: (now - *at).max(0.0) as i64,
            sha: sha.chars().take(11).collect(),
        });
    }
    out.sort_by(|a, b| b.age_s.cmp(&a.age_s).then_with(|| a.id.cmp(&b.id)));
    (out, unread)
}

fn measured_checkout(st: &Settings) -> Option<PathBuf> {
    let named = st.measured_repo.trim();
    if !named.is_empty() {
        return Some(PathBuf::from(named));
    }
    fleetd_seats::oldcopy::measured_repo(&|_| None, fleetd_seats::identity::running_release_root().as_deref()).map(PathBuf::from)
}

fn trunk_commits(repo: &Path, st: &Settings, git: &Git, since: f64, max: usize) -> Result<Vec<(String, f64, String)>, String> {
    let Some((_, common)) = crate::vcs::common_of(repo) else {
        return Err(format!("{} is no readable checkout", repo.display()));
    };
    let trunk = crate::commitproof::trunk_reference(repo, &common, git, st.board.git_file_bytes)?;
    let ran = git.call(
        repo,
        &[
            "log",
            &trunk,
            &format!("--since=@{}", since.floor() as i64),
            &format!("-n{max}"),
            "--format=%H%x1f%ct%x1f%s",
        ],
        How { read: true, ..How::default() },
    );
    if !ran.ok() {
        return Err(format!("git log {trunk} in {}: {}", repo.display(), ran.err.trim()));
    }
    let out: Vec<(String, f64, String)> = ran
        .out
        .lines()
        .filter_map(|line| {
            let (sha, rest) = line.split_once('\x1f')?;
            let (at, msg) = rest.split_once('\x1f')?;
            let at = at.trim().parse::<f64>().ok()?;
            (!sha.is_empty()).then(|| (sha.to_owned(), at, msg.to_owned()))
        })
        .collect();
    Ok(out)
}

fn fmt_age(seconds: i64) -> String {
    if seconds >= 86_400 {
        format!("{}d", seconds / 86_400)
    } else if seconds >= 3600 {
        format!("{}h", seconds / 3600)
    } else {
        format!("{}m", (seconds / 60).max(1))
    }
}

pub mod late_probe {
    use std::sync::Mutex;
    static LATE: Mutex<Vec<String>> = Mutex::new(Vec::new());
    pub(crate) fn set(ids: Vec<String>) {
        *LATE.lock().unwrap_or_else(|e| e.into_inner()) = ids;
    }
    pub fn take() -> Vec<String> {
        std::mem::take(&mut *LATE.lock().unwrap_or_else(|e| e.into_inner()))
    }
}

fn digest(owner: &str, items: &[&Item], bound: u64, late: &[&Late], proposals: &[&Proposal], landed: &[&Landed]) -> String {
    let mut out = vec![format!("fleet stale sweep: {} row(s) untouched past {}{}", items.len(), fmt_age(bound as i64), if owner.is_empty() { " (no owner recorded)" } else { "" })];
    for item in items {
        let title = if item.title.is_empty() { String::new() } else { format!("\"{}\" ", item.title.chars().take(60).collect::<String>()) };
        out.push(format!("  {:<14} {:<6} {title}-> CONCUR to keep it, OVERRULE with why", item.id, fmt_age(item.age_s)));
    }
    // An owner's late rows are named beside his untouched ones, never folded into them: a row untouched for three days
    // and a row two weeks past its own due are two different asks, and the owner answers them differently.
    if !late.is_empty() {
        out.push(format!("  {} row(s) past their own due:", late.len()));
        for item in late {
            let title = if item.title.is_empty() { String::new() } else { format!("\"{}\" ", item.title.chars().take(60).collect::<String>()) };
            out.push(format!("  {:<14} {:<6} {title}-> late; move the due, or close it with a cause", item.id, fmt_age(item.past_s)));
        }
    }
    // A row that LOOKS done: it names what to do with it, because a digest that names a thing and says nothing about
    // what to do is a nag, not a list.
    if !proposals.is_empty() {
        out.push(format!("  {} close proposal(s) standing, oldest first — only the project lead may end one:", proposals.len()));
        for p in proposals {
            out.push(format!(
                "  {:<14} {:<5} proposed by {}, {}d ago -> confirm it or say why not: {}",
                p.id,
                fmt_age(p.held_s),
                if p.proposed_by.is_empty() { "an unnamed seat" } else { p.proposed_by.as_str() },
                (p.held_s as f64 / 86_400.0).floor() as i64,
                crate::text::cut(&p.command.replace('\n', " / "), 400)
            ));
        }
    }
    if !landed.is_empty() {
        out.push(format!("  {} row(s) whose number stands in a commit on the trunk newer than your last note:", landed.len()));
        for item in landed {
            let title = if item.title.is_empty() { String::new() } else { format!("\"{}\" ", item.title.chars().take(60).collect::<String>()) };
            out.push(format!("  {:<14} {:<6} {title}-> landed {what} as {sha}: landed: criterion met? close it with the cause, or move the due", item.id, fmt_age(item.age_s), what = fmt_age(item.age_s), sha = item.sha));
        }
    }
    out.push("Reply CONCUR or OVERRULE per line, on the row in `fab task`.".into());
    out.join("\n")
}

fn fingerprint(owner: &str, items: &[&Item], late: &[&Late], proposals: &[&Proposal], landed: &[&Landed]) -> String {
    let mut ids: Vec<&str> = items.iter().map(|i| i.id.as_str()).collect();
    ids.sort();
    let mut days: Vec<i64> = items.iter().map(|i| i.age_s.div_euclid(86_400)).collect();
    days.sort();
    let mut late_ids: Vec<&str> = late.iter().map(|i| i.id.as_str()).collect();
    late_ids.sort();
    let mut late_days: Vec<i64> = late.iter().map(|i| i.past_s.div_euclid(86_400)).collect();
    late_days.sort();
    let mut prop_ids: Vec<&str> = proposals.iter().map(|p| p.id.as_str()).collect();
    prop_ids.sort();
    let mut prop_days: Vec<i64> = proposals.iter().map(|p| p.held_s.div_euclid(86_400)).collect();
    prop_days.sort();
    let mut land_ids: Vec<&str> = landed.iter().map(|l| l.id.as_str()).collect();
    land_ids.sort();
    let mut land_days: Vec<i64> = landed.iter().map(|l| l.age_s.div_euclid(86_400)).collect();
    land_days.sort();
    let key = pyjson::dumps_value(&json!([owner, ids, days, late_ids, late_days, prop_ids, prop_days, land_ids, land_days]), None, true);
    fleetd_infra::crypto::sha256_hex(key.as_bytes())[..16].to_owned()
}

fn still_latched(prior: Option<&Value>, fingerprint: &str, now: f64, repropose_s: u64) -> bool {
    let Some(prior) = prior.and_then(Value::as_object) else { return false };
    prior.get("fingerprint").and_then(Value::as_str) == Some(fingerprint)
        && match prior.get("at") {
            Some(Value::Number(at)) => now - at.as_f64().unwrap_or(0.0) < repropose_s as f64,
            _ => true,
        }
}

/// `stale.file`, expanded: `{global}` is the state root, `{fleet}` its parent, `~` the home.
fn state_path(root: &Path, st: &Settings) -> PathBuf {
    let raw = st.stale_file.replace("{global}", &root.display().to_string()).replace("{fleet}", &root.parent().unwrap_or(root).display().to_string());
    match raw.strip_prefix('~') {
        Some(rest) if rest.is_empty() || rest.starts_with('/') => {
            std::env::var_os("HOME").map_or_else(|| PathBuf::from(&raw), |h| PathBuf::from(format!("{}{rest}", h.to_string_lossy())))
        }
        _ => PathBuf::from(raw),
    }
}

/// The latch's document: absent is Ok(None); a link, a non-regular file, or bytes that are no JSON are Err naming
/// why, never an empty latch. Opened without following a link or blocking.
fn read_latch(path: &Path) -> Result<Option<Value>, String> {
    const MAX_LATCH_BYTES: u64 = 16 << 20;
    let (bytes, _) = match fleetd_infra::fs::read_no_follow(path, MAX_LATCH_BYTES, false) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.to_string()),
        Ok(read) => read,
    };
    fleetd_infra::json::decode(&bytes).map(Some).map_err(|e| e.to_string())
}

fn latched_rows(latch: Result<Option<Value>, String>) -> Map<String, Value> {
    latch.ok().flatten().and_then(|d| d.get("rows").and_then(Value::as_object).cloned()).unwrap_or_default()
}

fn latch_lock(path: &Path, st: &Settings) -> Option<fleetd_infra::fs::LockGuard> {
    let dir = path.parent()?;
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir).ok()?;
    let lock = PathBuf::from(format!("{}.lock", path.display()));
    let deadline = Instant::now()
        .checked_add(st.ledger.lock_wait)
        .unwrap_or_else(|| Instant::now() + std::time::Duration::from_secs(3600));
    fleetd_infra::fs::LockGuard::exclusive_until(&lock, deadline, st.ledger.lock_poll).ok()
}

fn record(path: &Path, latched: &Map<String, Value>, now: f64) -> bool {
    let body = pyjson::dumps_value(&json!({"schema": SCHEMA, "at": now, "rows": latched}), None, true) + "\n";
    fleetd_infra::fs::replace_atomic(path, body.as_bytes(), fleetd_infra::fs::ReplaceOptions { mode: 0o600 }).is_ok()
}

use std::os::unix::fs::DirBuilderExt;

fn post_digest(store: &fleetd_chat::ChatStore, st: &Settings, _owner: &str, text: &str, key: &str) -> Result<bool, String> {
    let seed = fleetd_chat::agreement::load_machine_seed(store).ok().flatten();
    match fleetd_chat::post::machine_row(store, &st.alerts_room, SENDER, text, seed.as_ref(), Some(key)) {
        Ok(row) => Ok(row.id.is_some_and(|id| !id.is_empty())),
        Err(fleetd_chat::error::ChatError::KeyReused(_)) => Ok(true),
        Err(e) => Err(format!("ChatError: {e}")),
    }
}

struct Report {
    swept: usize,
    digests: Vec<(String, String)>,
    posted: Vec<String>,
    failed: Vec<(String, String)>,
    latched: usize,
    unmeasured: u64,
    unavailable: Vec<String>,
    bound_s: u64,
    late: usize,
    late_unread: u64,
    due_bound_s: u64,
    proposals: usize,
    unled: u64,
    landed: usize,
    /// Why the trunk could not be read, when a checkout IS named: the pass says this rather than answering the clean
    /// pass of "nothing landed". An estate that names no checkout measures no trunk and says nothing.
    trunk: Vec<String>,
    at: f64,
}

impl Report {
    fn json(&self) -> PyJson {
        let s = |t: &str| PyJson::Str(t.to_owned());
        let n = |v: u64| PyJson::Int(v.to_string());
        PyJson::Object(vec![
            ("swept".into(), n(self.swept as u64)),
            ("digests".into(), PyJson::Object(self.digests.iter().map(|(o, t)| (o.clone(), s(t))).collect())),
            ("posted".into(), PyJson::Array(self.posted.iter().map(|o| s(o)).collect())),
            ("failed".into(), PyJson::Array(self.failed.iter().map(|(o, w)| PyJson::Object(vec![("owner".into(), s(o)), ("why".into(), s(w))])).collect())),
            ("latched".into(), n(self.latched as u64)),
            ("unmeasured".into(), n(self.unmeasured)),
            ("unavailable".into(), PyJson::Array(self.unavailable.iter().map(|w| s(w)).collect())),
            ("bound_s".into(), n(self.bound_s)),
            ("late".into(), n(self.late as u64)),
            ("late_unread".into(), n(self.late_unread)),
            ("due_bound_s".into(), n(self.due_bound_s)),
            ("proposals".into(), n(self.proposals as u64)),
            ("unled".into(), n(self.unled)),
            ("landed".into(), n(self.landed as u64)),
            ("trunk".into(), PyJson::Array(self.trunk.iter().map(|w| s(w)).collect())),
            ("at".into(), PyJson::Float(self.at)),
        ])
    }

    fn lines(&self, dry: bool) -> Vec<String> {
        let mut out = Vec::new();
        for (owner, text) in &self.digests {
            if dry {
                out.push(format!("--- would post (@{owner}) ---"));
            }
            out.extend(lines(text));
        }
        if self.digests.is_empty() {
            out.push(format!("fleet stale sweep: no row is past its {} untouched bound", fmt_age(self.bound_s as i64)));
        }
        let status = if self.digests.is_empty() {
            "nothing to post".to_owned()
        } else if dry {
            "would post".to_owned()
        } else {
            format!("{} posted", self.posted.len())
        };
        let failed = if self.failed.is_empty() { String::new() } else { format!(", {} FAILED", self.failed.len()) };
        out.push(format!("fleet stale sweep: {} aged row(s), {} digest(s) {status}, {} latched{failed}", self.swept, self.digests.len(), self.latched));
        if self.unmeasured > 0 {
            out.push(format!("  {} open row(s) carry no readable stamp: never age-measurable, counted not dropped", self.unmeasured));
        }
        if self.late > 0 || self.late_unread > 0 {
            out.push(format!("  {} open row(s) past their own due by more than {}; {} carry a due that does not read", self.late, fmt_age(self.due_bound_s as i64), self.late_unread));
        }
        if self.proposals > 0 || self.landed > 0 {
            out.push(format!(
                "  {} close proposal(s) standing{} and {} open row(s) whose work reached the trunk after their last note",
                self.proposals,
                if self.unled > 0 { format!(", {} of them naming no lead", self.unled) } else { String::new() },
                self.landed
            ));
        }
        for why in &self.trunk {
            out.push(format!("  trunk UNREADABLE: {why} — no row is named as landed, which is not the same as none"));
        }
        out
    }
}

type Poster<'a> = &'a dyn Fn(&str, &str, &str) -> Result<bool, String>;

#[allow(clippy::too_many_arguments)]
fn sweep<R: std::borrow::Borrow<Map<String, Value>>>(root: &Path, st: &Settings, rows: &BTreeMap<String, R>, now: f64, post: bool, quiet: bool, poster: Option<Poster>, unavailable: &[String]) -> Report {
    let bound = st.stale_untouched_after_s;
    let (items, unmeasured) = aged(rows, now, bound);
    let due_after = st.stale_due_after_s;
    let (late, late_unread) = due_past(rows, now, due_after);
    late_probe::set(late.iter().map(|l| l.id.clone()).collect());
    let mut late_by_owner: BTreeMap<&str, Vec<&Late>> = BTreeMap::new();
    for item in &late {
        late_by_owner.entry(item.owner.as_str()).or_default().push(item);
    }
    let mut by_owner: BTreeMap<&str, Vec<&Item>> = BTreeMap::new();
    for item in &items {
        by_owner.entry(item.owner.as_str()).or_default().push(item);
    }
    let reach_s = st.stale_look_days * 86_400;
    let (proposals, unled) = proposals(root, rows, now, reach_s);
    let mut trunk: Vec<String> = Vec::new();
    let landed = match measured_checkout(st) {
        // No checkout is named: the three settings that name one are all optional, so this estate measures no trunk.
        // Nothing to read is not a fault, and nothing is said; a checkout that IS named and refuses below is.
        None => Vec::new(),
        Some(repo) => match trunk_commits(&repo, st, &Git { timeout: TRUNK_GIT_TIMEOUT }, now - reach_s as f64, TRUNK_LOG_MAX) {
            Ok(commits) => landed(rows, &commits, now, reach_s).0,
            Err(why) => {
                trunk.push(why);
                Vec::new()
            }
        },
    };
    let mut prop_by_lead: BTreeMap<&str, Vec<&Proposal>> = BTreeMap::new();
    for p in &proposals {
        prop_by_lead.entry(p.who.as_str()).or_default().push(p);
    }
    let mut land_by_owner: BTreeMap<&str, Vec<&Landed>> = BTreeMap::new();
    for item in &landed {
        land_by_owner.entry(item.owner.as_str()).or_default().push(item);
    }
    let path = state_path(root, st);
    // A pass that may record holds the latch's lock from its read to its record.
    let held = if post { latch_lock(&path, st) } else { None };
    let mut latched = latched_rows(read_latch(&path));
    let (mut digests, mut kept, mut failed, mut posted) = (Vec::new(), 0, Vec::new(), Vec::new());
    let mut owners: Vec<&str> = by_owner.keys().copied().collect();
    // An owner with no untouched row but a row past its own due is named too: the ledger's parking lot is answered for
    // every owner the fold holds, not only the ones a three-day bound happens to reach.
    for owner in late_by_owner.keys() {
        if !owners.iter().any(|o| o == owner) {
            owners.push(owner);
        }
    }
    // A lead with a proposal standing on one of his rows, and an owner whose work reached the trunk after his last
    // note, are named too: a row that LOOKS done is owed its answer whoever happens to hold it.
    for who in prop_by_lead.keys().chain(land_by_owner.keys()) {
        if !owners.iter().any(|o| o == who) {
            owners.push(who);
        }
    }
    owners.sort();
    for owner in owners {
        let group = by_owner.get(owner).map_or(&[][..], |v| &v[..]);
        let late_group = late_by_owner.get(owner).map_or(&[][..], |v| &v[..]);
        let prop_group = prop_by_lead.get(owner).map_or(&[][..], |v| &v[..]);
        let land_group = land_by_owner.get(owner).map_or(&[][..], |v| &v[..]);
        let print = fingerprint(owner, group, late_group, prop_group, land_group);
        // One row can be asked of two: its owner, and the lead who alone ends it. Each ask has its own latch.
        let mine = |id: &str| format!("{owner} {id}");
        let still = |id: &str| still_latched(latched.get(&mine(id)), &print, now, st.stale_repropose_s);
        let ids: Vec<&str> = (group.iter().map(|i| i.id.as_str()))
            .chain(late_group.iter().map(|i| i.id.as_str()))
            .chain(prop_group.iter().map(|p| p.id.as_str()))
            .chain(land_group.iter().map(|l| l.id.as_str()))
            .collect();
        // An ask is held only when there IS one and every row of it is still latched. `all` over an empty group is
        // vacuously true, so an owner with no untouched row but a row past its own due would be held by nothing.
        if !ids.is_empty() && ids.iter().all(|id| still(id)) {
            kept += group.len();
            continue;
        }
        let fresh: Vec<String> = ids.iter().filter(|id| !still(id)).map(|id| mine(id)).collect();
        let text = digest(owner, group, bound, late_group, prop_group, land_group);
        digests.push((if owner.is_empty() { "(unowned)".to_owned() } else { owner.to_string() }, text.clone()));
        if !post || quiet {
            continue;
        }
        match poster.map_or(Ok(false), |p| p(owner, &text, &print)) {
            Err(why) => {
                failed.push((owner.to_string(), why));
                continue;
            }
            Ok(false) => {
                failed.push((owner.to_string(), "the digest row was not written".into()));
                continue;
            }
            Ok(true) => {}
        }
        posted.push(owner.to_string());
        for id in fresh {
            latched.insert(id, json!({"fingerprint": print, "at": now, "owner": owner}));
        }
    }
    if post && (!posted.is_empty() || quiet) && held.is_some() {
        // An ask nobody has made for a whole window holds nothing back; it leaves with the pass that records.
        latched.retain(|_, row| row["at"].as_f64().is_some_and(|at| now - at < st.stale_repropose_s as f64));
        record(&path, &latched, now);
    }
    drop(held);
    Report {
        swept: items.len(),
        digests,
        posted,
        failed,
        latched: kept,
        unmeasured,
        unavailable: unavailable.to_vec(),
        bound_s: bound,
        late: late.len(),
        late_unread,
        due_bound_s: due_after,
        proposals: proposals.len(),
        unled,
        landed: landed.len(),
        trunk,
        at: now,
    }
}

fn doctor(root: &Path, st: &Settings) -> CliAnswer {
    let path = state_path(root, st);
    let unknown = |line: String| CliAnswer::out(1, vec![line]);
    let doc: Value = match read_latch(&path) {
        Ok(None) => {
            return unknown(format!("UNKNOWN  fleet stale doctor: no sweep has recorded a pass at {}; the door's fleet-stale-bot.timer runs one every stale.every", path.display()))
        }
        Err(e) => return unknown(format!("UNKNOWN  fleet stale doctor: {} does not read ({e})", path.display())),
        Ok(Some(doc)) => doc,
    };
    let Some(at) = doc.get("at").and_then(Value::as_f64).filter(|_| doc.get("at").is_some_and(Value::is_number)) else {
        return unknown(format!("UNKNOWN  fleet stale doctor: {} carries no pass stamp", path.display()));
    };
    let rows = doc.get("rows").and_then(Value::as_object).map_or(0, Map::len);
    let age = (clock::now() - at).max(0.0) as i64;
    CliAnswer::out(0, vec![format!("OK  fleet stale doctor: the last pass was {} ago, {rows} latched row(s) in {}", fmt_age(age), path.display())])
}

pub const TICK_USAGE: &str = "usage: fleetd tick stale run [--state-root DIR] [--dry-run] [--quiet] [--json]";

/// The resident's own fold over `tasks`' root, the read `fab task list` answers through, in the (id, row) shape [`sweep`] ages.
pub fn read_fold(st: &Settings, tasks: &Tasks) -> Result<BTreeMap<String, Map<String, Value>>, String> {
    let (view, _rows) = fold_read(st, tasks)?;
    Ok(view.iter().map(|(id, row)| (id.clone(), (**row).clone())).collect())
}

pub fn end_asks(root: &Path, tasks: &Tasks, dry: bool) -> Result<Vec<(String, String, Vec<String>)>, String> {
    let store = fleetd_chat::store::resolve_chat_store(root, None);
    let settings = fleetd_chat::settings::Settings::new(root);
    fleetd_chat::pending::Pending { store: &store, settings: &settings }.end_asks(
        |ids| {
            let rows = tasks.rows_where(|row| row.get("id").and_then(Value::as_str).is_some_and(|id| ids.contains(id)) && record::closed(row))?;
            Ok(rows
                .iter()
                .filter_map(|row| {
                    let at = stamp(row.get("closed").and_then(|c| c.get("at"))).or_else(|| stamp(row.get("closed_at")))?;
                    Some((row.get("id")?.as_str()?.to_owned(), at))
                })
                .collect())
        },
        dry,
    )
}

/// [`Tasks::task_union`], the one read the sweep and the timer age. The record is live: the resident appends to it while a
/// cold read verifies its seal, so the append's race is re-proved a bounded few times before the read says it cannot. Any
/// other Err — an absent record, a torn chain, a bound spent — is the record's own answer and refuses on the first read.
fn fold_read(st: &Settings, tasks: &Tasks) -> Result<TaskUnion, String> {
    let path = tasks.root().join(&st.ledger_file);
    let held = std::fs::metadata(&path).is_ok_and(|m| m.is_file());
    if !held {
        return Err(format!("the task record {} is absent", path.display()));
    }
    let mut why = String::new();
    for attempt in 0..READ_VERIFY_ATTEMPTS {
        if attempt > 0 {
            std::thread::sleep(st.ledger.lock_poll);
        }
        match read_once(tasks, st, attempt) {
            Ok(read) => return Ok(read),
            Err(read) => {
                // Only the append's race is re-proved. An absent, torn or unreadable record refuses on the first read and
                // stays the UNKNOWN it is.
                if !the_append_race(&read) {
                    return Err(read);
                }
                why = read;
            }
        }
    }
    Err(why)
}

/// One read of the record. Under `#[cfg(test)]` a seam stands in for the read itself, answering what the read would
/// answer for that attempt, so the re-prove is measured at a boundary instead of racing a timer: no test forces a real
/// record to move, and a test can make a read refuse under the words it really refused under.
#[cfg(test)]
fn read_once(tasks: &Tasks, st: &Settings, attempt: usize) -> Result<TaskUnion, String> {
    let seam = READ_VERIFY_SEAM.lock().unwrap_or_else(|e| e.into_inner());
    // The seam stands in for the read whatever it would have answered: a test makes the read refuse under the words a
    // real read really refused under, and counts every attempt.
    if let Some(words) = seam.as_ref().and_then(|hook| hook(attempt)) {
        return Err(words);
    }
    tasks.task_union(st)
}

#[cfg(not(test))]
fn read_once(tasks: &Tasks, st: &Settings, _attempt: usize) -> Result<TaskUnion, String> {
    tasks.task_union(st)
}

/// The bounded re-prove, `ledger.lock_poll` apart — the cadence the ledger's own waits poll at, and the same bound
/// `fleetd-chat`'s owner cards already read their ledger under (`fleetd_chat::owner_cards::READ_VERIFY_ATTEMPTS`, the
/// append's race named in its `read`). A record that keeps moving, or is really torn, still refuses once the bound is
/// spent, and its refusal is the pass's UNAVAILABLE, never the zero of "nothing stale".
const READ_VERIFY_ATTEMPTS: usize = 3;

/// The append's race: a writer seals the record's chain while this read's cold verify checks it, and the verify's closing
/// compare then reads a ledger that moved under it (fleetd-infra `fs::chain::verify_inner`: "ledger changed during causal
/// verification", "causal chain changed during verification"). Any other Err is the record's own answer and is not
/// re-proved: an absent, torn or unreadable record refuses on the first read and stays the UNKNOWN it is.
fn the_append_race(why: &str) -> bool {
    why.contains("changed during") && why.contains("verification")
}

/// The read's own words for one attempt, in place of the real read's Err. Never set outside `#[cfg(test)]`.
#[cfg(test)]
#[allow(clippy::type_complexity)]
static READ_VERIFY_SEAM: std::sync::Mutex<Option<std::sync::Arc<dyn Fn(usize) -> Option<String> + Send + Sync>>> =
    std::sync::Mutex::new(None);

pub fn tick(root: &Path, st: &Settings, rows: &BTreeMap<String, Map<String, Value>>, unavailable: &[String], dry: bool, quiet: bool, as_json: bool) -> (i32, String, String) {
    let store = fleetd_chat::store::resolve_chat_store(root, None);
    let poster = |owner: &str, text: &str, key: &str| post_digest(&store, st, owner, text, key);
    let report = sweep(root, st, rows, clock::now(), !dry, quiet, (!dry).then_some(&poster as &dyn Fn(&str, &str, &str) -> Result<bool, String>), unavailable);
    let mut out = String::new();
    if as_json {
        out = pyjson::dumps_indented(&report.json(), 1) + "\n";
    } else {
        for (owner, text) in &report.digests {
            if dry {
                out.push_str(&format!("--- would post (@{owner}) ---\n"));
            }
            out.push_str(text);
            out.push('\n');
        }
        let status = if dry { "would post".to_owned() } else { format!("{} posted", report.posted.len()) };
        out.push_str(&format!("staletick: {} aged row(s), {} digest(s) {status}, {} latched\n", report.swept, report.digests.len(), report.latched));
        if report.late > 0 || report.late_unread > 0 {
            out.push_str(&format!("staletick: {} open row(s) past their own due by more than {}, {} carry a due that does not read\n", report.late, fmt_age(report.due_bound_s as i64), report.late_unread));
        }
        if report.proposals > 0 || report.landed > 0 {
            out.push_str(&format!("staletick: {} close proposal(s) standing, {} of them naming no lead, {} open row(s) whose work reached the trunk after their last note\n", report.proposals, report.unled, report.landed));
        }
        for why in &report.trunk {
            out.push_str(&format!("staletick: trunk UNREADABLE \u{2014} {why}; no row is named as landed, which is not the same as none\n"));
        }
    }
    let mut err = String::new();
    for why in &report.unavailable {
        err.push_str(&format!("staletick: source UNAVAILABLE \u{2014} {why}\n"));
    }
    for (owner, why) in &report.failed {
        err.push_str(&format!("staletick: digest to @{owner} FAILED to post: {why} \u{2014} its rows stay unlatched and re-propose next pass\n"));
    }
    let rc = if (!report.unavailable.is_empty() && report.swept == 0) || !report.failed.is_empty() { 1 } else { 0 };
    (rc, out, err)
}

#[cfg(test)]
mod hardening_w3_tests {
    use super::*;

    #[test]
    fn latch_lock_does_not_panic_on_duration_max() {
        let dir = std::env::temp_dir().join(format!("g5-w3-stale-wait-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut st = Settings::from_values(&Map::new()).unwrap();
        st.ledger.lock_wait = std::time::Duration::MAX;
        let guard = latch_lock(&dir.join("stale.json"), &st);
        assert!(guard.is_some());
        drop(guard);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_latch_rejects_oversized_file_before_allocating() {
        let dir = std::env::temp_dir().join(format!("g5-w3-stale-big-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let big = dir.join("stale.json");
        let f = std::fs::File::create(&big).unwrap();
        f.set_len((16 << 20) + 1).unwrap();
        drop(f);
        let res = read_latch(&big);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            res.as_ref().is_err_and(|e| e.contains("bound")),
            "oversized latch must fail the byte bound, got: {res:?}"
        );
    }

    /// danger: false-green: the append's race is the ONLY Err re-proved.
    #[test]
    fn a_torn_record_refuses_on_the_first_read_and_a_moving_one_spends_its_reproves() {
        let dir = std::env::temp_dir().join(format!("g5-w3-stale-reprove-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut st = Settings::from_values(&Map::new()).unwrap();
        st.ledger.lock_poll = std::time::Duration::from_millis(1);

        // Phase one: a record that holds bytes no ledger can hold. Its refusal is the record's own, and it is read once.
        std::fs::write(dir.join(&st.ledger_file), "this is not an append chain\n".repeat(64)).unwrap();
        let torn = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen = torn.clone();
        *READ_VERIFY_SEAM.lock().unwrap() = Some(std::sync::Arc::new(move |_n| {
            seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Some("unknown or torn legacy append chain".to_owned())
        }));
        let read = read_fold(&st, &Tasks::open(&dir));
        let why = read.expect_err("a torn record is an UNKNOWN, never a fold");
        assert!(!the_append_race(&why), "the torn record's refusal is not the append's race, got: {why}");
        assert_eq!(torn.load(std::sync::atomic::Ordering::SeqCst), 1, "a real refusal is read once, got {torn:?}");

        // Phase two: a record that keeps moving under the read. The re-prove is bounded and the last word is still
        // UNAVAILABLE, never the zero of "nothing stale".
        std::fs::write(dir.join(&st.ledger_file), format!("{}\n", json!({"id": "task/1", "kind": "task", "state": "open"}))).unwrap();
        let moving = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen = moving.clone();
        *READ_VERIFY_SEAM.lock().unwrap() = Some(std::sync::Arc::new(move |_n| {
            seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Some("ledger changed during causal verification".to_owned())
        }));
        let read = read_fold(&st, &Tasks::open(&dir));
        *READ_VERIFY_SEAM.lock().unwrap() = None;
        let _ = std::fs::remove_dir_all(&dir);
        let why = read.expect_err("a record that keeps moving is an UNKNOWN, never a fold");
        assert_eq!(why, "ledger changed during causal verification");
        assert_eq!(
            moving.load(std::sync::atomic::Ordering::SeqCst),
            READ_VERIFY_ATTEMPTS,
            "the re-prove is bounded by READ_VERIFY_ATTEMPTS, spent on the last attempt"
        );
    }

    /// The append's race is named by the ledger's own closing compare (fleetd-infra `fs::chain::verify_inner`); the record
    /// that is merely absent, or torn, refuses under words this must NOT match.
    #[test]
    fn only_the_append_race_is_reproved_and_no_other_refusal() {
        for race in [
            "ledger changed during causal verification",
            "causal chain changed during verification",
        ] {
            assert!(the_append_race(race), "{race:?} is the append's race");
        }
        for not in [
            "unknown or torn legacy append chain",
            "causal chain content mismatch",
            "the task record /x/follow.jsonl is absent",
        ] {
            assert!(!the_append_race(not), "{not:?} is the record's own answer, not the append's race");
        }
    }

    #[test]
    fn the_digest_names_both_lists_with_what_to_do_and_a_waits_row_stays_out() {
        let now = clock::now();
        let reach = 604_800u64;
        let root = std::env::temp_dir().join(format!("t14625-tooth-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let row = |id: &str, owner: &str, extra: Value| -> Map<String, Value> {
            let mut m = json!({"id": id, "state": "open", "owner": owner, "title": id, "project": "p", "created": now - reach as f64})
                .as_object().unwrap().clone();
            for (k, v) in extra.as_object().unwrap() {
                m.insert(k.clone(), v.clone());
            }
            m
        };
        let mut rows: BTreeMap<String, Map<String, Value>> = BTreeMap::new();
        rows.insert("task/11".into(), row("task/11", "seat-a", json!({"close_proposal": {"by": "seat-a", "at": now - 172_800.0, "reason": "cured", "flags": ["--cause"]}})));
        rows.insert("task/12".into(), row("task/12", "seat-b", json!({})));
        rows.insert("task/13".into(), row("task/13", "seat-c", json!({"refs": ["waits:task/99"], "close_proposal": {"by": "seat-c", "at": now - 3600.0, "reason": "waiting"}})));

        let (props, _) = proposals(&root, &rows, now, reach);
        assert_eq!(props.len(), 1, "only the standing proposal is named: {props:?}");
        assert_eq!(props[0].id, "task/11");
        // What to do about it, in the SAME words `fab task show` gives this row (crate::verbs::close::way_out): the
        // lead's close command when a lead is authored, else the command that makes one nameable.
        assert!(props[0].command.contains("fleet team set p"), "{}", props[0].command);

        let commits = vec![("abc123def456".to_owned(), now - 3600.0, "fix(front): the stale sweep names task/12".to_owned())];
        let (landed, unread) = landed(&rows, &commits, now, reach);
        assert_eq!((unread, landed.len()), (0, 1), "only the row a commit names is landed: {landed:?}");
        assert_eq!(landed[0].id, "task/12");

        let props_ref: Vec<&Proposal> = props.iter().collect();
        let landed_ref: Vec<&Landed> = landed.iter().collect();
        let text = digest("seat-a", &[], 0, &[], &props_ref, &landed_ref);
        let said = |what: &str| text.lines().find(|l| l.contains(what)).unwrap_or_default().to_owned();
        for (row, want) in [("task/11", "confirm it or say why not"), ("task/12", "landed: criterion met?")] {
            let line = said(row);
            assert!(!line.is_empty(), "{row} is not named in the digest:\n{text}");
            assert!(line.contains(want), "{row} is named with no {want}: {line}");
        }
        assert!(!text.contains("task/13"), "a waits row is out of both lists: {text}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn stale_tick_posts_to_live_front_chat_store_not_global_chat() {
        let dir = std::env::temp_dir().join(format!("g5-stale-split-chat-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let front = dir.join(fleetd_chat::store::FRONT_STATE_DIR);
        std::fs::create_dir_all(front.join("chat")).unwrap();
        let st = Settings::load(&dir).unwrap();
        let old = clock::now() - (st.stale_untouched_after_s as f64 + 3600.0);
        let mut rows = BTreeMap::new();
        rows.insert(
            "task/777".to_owned(),
            json!({"id": "task/777", "status": "open", "owner": "seat-a", "title": "aged item", "last_updated": old})
                .as_object()
                .unwrap()
                .clone(),
        );

        let (rc, _out, err) = tick(&dir, &st, &rows, &[], false, false, false);
        let store = fleetd_chat::store::resolve_chat_store(&dir, None);
        let posted = fleetd_chat::read::read_room_all(&store, &st.alerts_room).unwrap_or_default();
        let stale_exists = dir.join("chat").join(format!("{}.jsonl", st.alerts_room)).exists();
        let _ = std::fs::remove_dir_all(&dir);

        assert_eq!(rc, 0, "stale tick failed: {err}");
        assert!(!stale_exists, "stale sweep must not write into stale <global>/chat/alerts.jsonl");
        assert_eq!(posted.len(), 1, "digest must land in live front chat store: {posted:?}");
        assert!(posted[0].text.as_deref().unwrap_or_default().contains("task/777"));
    }
}
