//! `fleet stale` and `fleet stale sweep|doctor` on `cli.run` (gen3 fleetd/seats/ops.py stale_verb over fleetd/staleverb.py
//! serve, behind cli.run's help reading): one housekeeping pass over the routed task union (crate::union, read through
//! `Tasks::task_rows`, the fold gen3's `queue_pull.read_tasks` answers) that names every open row untouched past
//! `stale.untouched_after_s` in ONE digest per owner, posted to the alerts room (`chat.alerts_room`) as a keyed machine row
//! from `stale-bot` through duty 9's writer (`fleetd_chat::post::machine_row`), each line proposing a disposition (CONCUR
//! keeps it, OVERRULE says why). The pass writes no task row: it proposes and never cancels, closes or claims. The latch
//! that keeps one ask from nagging is `stale.file` (gen3's `{global}/.state/stale/sweep.json`) under its `.lock`, keyed by
//! row id and the ask's fingerprint; a row is proposed again when its ask changes or `stale.repropose_s` passes.
//!
//! An unread fold is said, never swept as empty (gen3 RO3): the pass reports the source UNAVAILABLE and proposes nothing.
//! The door's timer (gen3 fleetd/staletick.py, reading `stale.projects` from `stale.fab_home`'s own ledgers outside
//! fleetd) is [`tick`]: the same sweep over a different row source, run by `fleetd tick stale`.

use crate::settings::Settings;
use crate::text::repr;
use crate::{argv, clock, Tasks};
use fleetd_infra::duty::CliAnswer;
use fleetd_infra::pyjson::{self, PyJson};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Instant;

/// gen3 staleverb SCHEMA, OPEN and SENDER (chatread/machine.py STATUS, signed when fleetd has a machine key).
const SCHEMA: &str = "fleet-stale-sweep/1";
const OPEN: [&str; 2] = ["open", "in_progress"];
const SENDER: &str = "stale-bot";
const FLAGS: [&str; 5] = ["--dry-run", "--apply", "--quiet", "--json", "--ensure-timer"];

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

/// Whether a `cli.run` call writes: `stale sweep` that is no help and no --dry-run (gen3 ops.py WRITES and writes()).
pub fn writes(words: &[String]) -> bool {
    words.len() >= 2 && words[0] == "stale" && words[1] == "sweep" && !argv::asks_help(words) && !words.iter().any(|w| w == "--dry-run")
}

/// `fleet stale <words>`: gen3 stale_verb, then cli.run's as_help when the words ask for usage.
pub fn command(tasks: &Tasks, st: &Settings, words: &[String]) -> CliAnswer {
    let args = &words[1.min(words.len())..];
    let answer = verb(tasks, st, args);
    if argv::asks_help(words) {
        as_help(answer)
    } else {
        answer
    }
}

/// gen3 fleetd/seats/verbs.py as_help: a usage refusal asked for is the usage on stdout, exit 0.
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

/// gen3 ops.py stale_verb: only a sweep reads the fold; an unread fold is reported and proposes nothing.
fn verb(tasks: &Tasks, st: &Settings, words: &[String]) -> CliAnswer {
    let sweeping = words.first().is_some_and(|w| w == "sweep") && !words[1..].iter().any(|w| w == "-h" || w == "--help");
    let mut unavailable = Vec::new();
    let mut rows = Default::default();
    let mut propose = false;
    if sweeping {
        match tasks.task_rows(st) {
            Ok(read) => (rows, propose) = (read, true),
            Err(why) => unavailable.push(format!(
                "task fold unread: {why}; the propose-dispatch half is closed on an unread fold, so nothing was proposed"
            )),
        }
    }
    let post = propose && !words.iter().any(|w| w == "--dry-run" || w == "--ensure-timer");
    serve(tasks.root(), st, words, &rows, post, &unavailable)
}

/// gen3 staleverb.serve.
fn serve(root: &Path, st: &Settings, words: &[String], rows: &crate::union::View, post: bool, unavailable: &[String]) -> CliAnswer {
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
    let poster = |owner: &str, text: &str, key: &str| post_digest(root, st, owner, text, key);
    let report = sweep(root, st, rows, clock::now(), !dry, has("--quiet"), post.then_some(&poster as &dyn Fn(&str, &str, &str) -> Result<bool, String>), unavailable);
    if has("--json") {
        return CliAnswer::out(if report.unavailable.is_empty() { 0 } else { 1 }, vec![pyjson::dumps_indented(&report.json(), 1)]);
    }
    let mut notes: Vec<String> = report.unavailable.iter().map(|why| format!("fleet stale sweep: source UNAVAILABLE — {why} (its rows are UNKNOWN, not fine)")).collect();
    notes.extend(report.failed.iter().map(|(owner, _)| format!("fleet stale sweep: digest to @{owner} FAILED to post — its rows stay unlatched and re-propose next sweep")));
    let rc = if (!report.unavailable.is_empty() && report.swept == 0) || !report.failed.is_empty() { 1 } else { 0 };
    CliAnswer { lines: report.lines(dry), notes, rc }
}

/// One aged row (gen3 staleverb.aged's item).
struct Item {
    id: String,
    owner: String,
    title: String,
    age_s: i64,
}

/// gen3 staleverb._stamp: a number as-is, a stamp as its instant, anything else none.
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

/// gen3 staleverb.aged: (aged items, oldest first then by id; the count of open rows no stamp measures).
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

/// gen3 staleverb._fmt_age.
fn fmt_age(seconds: i64) -> String {
    if seconds >= 86_400 {
        format!("{}d", seconds / 86_400)
    } else if seconds >= 3600 {
        format!("{}h", seconds / 3600)
    } else {
        format!("{}m", (seconds / 60).max(1))
    }
}

/// gen3 staleverb.digest: one owner's ask.
fn digest(owner: &str, items: &[&Item], bound: u64) -> String {
    let mut out = vec![format!("fleet stale sweep: {} row(s) untouched past {}{}", items.len(), fmt_age(bound as i64), if owner.is_empty() { " (no owner recorded)" } else { "" })];
    for item in items {
        let title = if item.title.is_empty() { String::new() } else { format!("\"{}\" ", item.title.chars().take(60).collect::<String>()) };
        out.push(format!("  {:<14} {:<6} {title}-> CONCUR to keep it, OVERRULE with why", item.id, fmt_age(item.age_s)));
    }
    out.push("Reply CONCUR or OVERRULE per line, on the row in `fab task`.".into());
    out.join("\n")
}

/// gen3 staleverb._fingerprint: the ask's owner, its rows and the day each has been aged.
fn fingerprint(owner: &str, items: &[&Item]) -> String {
    let mut ids: Vec<&str> = items.iter().map(|i| i.id.as_str()).collect();
    ids.sort();
    let mut days: Vec<i64> = items.iter().map(|i| i.age_s.div_euclid(86_400)).collect();
    days.sort();
    let key = pyjson::dumps_value(&json!([owner, ids, days]), None, true);
    fleetd_infra::crypto::sha256_hex(key.as_bytes())[..16].to_owned()
}

/// gen3 staleverb._still_latched: the same ask, inside the repropose window.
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

/// The latch's document: absent is Ok(None); a link, a non-regular file, or bytes that are no JSON are Err naming why,
/// never an empty latch (DECISIONS 12-03: readers never collapse). Opened without following a link or blocking.
fn read_latch(path: &Path) -> Result<Option<Value>, String> {
    const MAX_LATCH_BYTES: u64 = 16 << 20;
    let (bytes, _) = match fleetd_infra::fs::read_no_follow(path, MAX_LATCH_BYTES, false) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.to_string()),
        Ok(read) => read,
    };
    fleetd_infra::json::decode(&bytes).map(Some).map_err(|e| e.to_string())
}

/// The latch's rows as gen3's sweep acts on them (staleverb.py `_read_state`): a latch that is absent or does not read
/// is no rows, so every aged row is proposed again and the pass's record replaces the latch. This keeps gen3's action
/// on an unreadable latch; the reader above says why it did not read.
fn latched_rows(latch: Result<Option<Value>, String>) -> Map<String, Value> {
    latch.ok().flatten().and_then(|d| d.get("rows").and_then(Value::as_object).cloned()).unwrap_or_default()
}

/// The latch's writer lock (gen3 ledgerfile.locked: `<latch>.lock`), held across the pass's read and its record so two
/// sweeps never lose each other's rows; None when it could not be had in `ledger.lock_wait_s`, where gen3's pass reads
/// unlocked and its record is skipped.
fn latch_lock(path: &Path, st: &Settings) -> Option<fleetd_infra::fs::LockGuard> {
    let dir = path.parent()?;
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir).ok()?;
    let lock = PathBuf::from(format!("{}.lock", path.display()));
    let deadline = Instant::now()
        .checked_add(st.ledger.lock_wait)
        .unwrap_or_else(|| Instant::now() + std::time::Duration::from_secs(3600));
    fleetd_infra::fs::LockGuard::exclusive_until(&lock, deadline, st.ledger.lock_poll).ok()
}

/// gen3 staleverb._record: the latch written whole, under the lock the pass holds.
fn record(path: &Path, latched: &Map<String, Value>, now: f64) -> bool {
    let body = pyjson::dumps_value(&json!({"schema": SCHEMA, "at": now, "rows": latched}), None, true) + "\n";
    fleetd_infra::fs::replace_atomic(path, body.as_bytes(), fleetd_infra::fs::ReplaceOptions { mode: 0o600 }).is_ok()
}

use std::os::unix::fs::DirBuilderExt;

/// One digest into the alerts room: a keyed machine row from `stale-bot` through duty 9's writer over its store, signed
/// when the resident has a machine key (gen3 staletick.poster and ops.py's). Ok(true) when the row was written.
fn post_digest(root: &Path, st: &Settings, _owner: &str, text: &str, key: &str) -> Result<bool, String> {
    let store = fleetd_chat::ChatStore::new(root.join(&st.chat_dir), root);
    let seed = fleetd_chat::agreement::load_machine_seed(&store).ok().flatten();
    fleetd_chat::post::machine_row(&store, &st.alerts_room, SENDER, text, seed.as_ref(), Some(key))
        .map(|row| row.id.is_some_and(|id| !id.is_empty()))
        .map_err(|e| format!("ChatError: {e}"))
}

/// What one pass decided (gen3 staleverb.sweep's report).
struct Report {
    swept: usize,
    digests: Vec<(String, String)>,
    posted: Vec<String>,
    failed: Vec<(String, String)>,
    latched: usize,
    unmeasured: u64,
    unavailable: Vec<String>,
    bound_s: u64,
    at: f64,
}

impl Report {
    /// gen3's report dict, in its key order.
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
            ("at".into(), PyJson::Float(self.at)),
        ])
    }

    /// gen3 staleverb._lines.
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
        out
    }
}

type Poster<'a> = &'a dyn Fn(&str, &str, &str) -> Result<bool, String>;

/// gen3 staleverb.sweep: one pass. `post` false writes NOTHING (not the latch, not a chat row); `quiet` records the pass
/// without posting; a failed post never latches its rows.
#[allow(clippy::too_many_arguments)]
fn sweep<R: std::borrow::Borrow<Map<String, Value>>>(root: &Path, st: &Settings, rows: &BTreeMap<String, R>, now: f64, post: bool, quiet: bool, poster: Option<Poster>, unavailable: &[String]) -> Report {
    let bound = st.stale_untouched_after_s;
    let (items, unmeasured) = aged(rows, now, bound);
    let mut by_owner: BTreeMap<&str, Vec<&Item>> = BTreeMap::new();
    for item in &items {
        by_owner.entry(item.owner.as_str()).or_default().push(item);
    }
    let path = state_path(root, st);
    // A pass that may record holds the latch's lock from its read to its record.
    let held = if post { latch_lock(&path, st) } else { None };
    let mut latched = latched_rows(read_latch(&path));
    let (mut digests, mut kept, mut failed, mut posted) = (Vec::new(), 0, Vec::new(), Vec::new());
    for (owner, group) in &by_owner {
        let print = fingerprint(owner, group);
        let still = |item: &&Item| still_latched(latched.get(&item.id), &print, now, st.stale_repropose_s);
        if group.iter().all(still) {
            kept += group.len();
            continue;
        }
        let fresh: Vec<String> = group.iter().filter(|i| !still(i)).map(|i| i.id.clone()).collect();
        let text = digest(owner, group, bound);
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
        // gen3's pass ignores its record's answer (staleverb.sweep); so does this one.
        record(&path, &latched, now);
    }
    drop(held);
    Report { swept: items.len(), digests, posted, failed, latched: kept, unmeasured, unavailable: unavailable.to_vec(), bound_s: bound, at: now }
}

/// gen3 staleverb._doctor: READ-ONLY, when the last pass ran and what its latch holds.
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

/// gen3 staletick.py USAGE.
pub const TICK_USAGE: &str = "usage: fleetd tick stale run [--state-root DIR] [--dry-run] [--quiet] [--json]";

/// gen3 staleverb.read_ledgers: ({id: latest row}, unavailable notes), every project's ledger folded, later lines winning, a
/// torn tail skipped, in the canonical line grammar (crate::burndown's reader, gen3 taskstate._row_verdict).
pub fn read_ledgers(projects: &[String], fab: &Path) -> (BTreeMap<String, Map<String, Value>>, Vec<String>) {
    read_ledgers_with(projects, fab, None)
}

/// [`read_ledgers`] resolving each project through the fleet registry under `root` before `ledger-routes.json`.
pub fn read_ledgers_in(projects: &[String], fab: &Path, root: &Path) -> (BTreeMap<String, Map<String, Value>>, Vec<String>) {
    if !crate::custodyserve::has_registry(root) {
        return read_ledgers(projects, fab);
    }
    read_ledgers_with(projects, fab, Some(root))
}

fn read_ledgers_with(projects: &[String], fab: &Path, root: Option<&Path>) -> (BTreeMap<String, Map<String, Value>>, Vec<String>) {
    let (mut rows, mut unavailable) = (BTreeMap::new(), Vec::new());
    for project in projects {
        let path = match root {
            Some(r) => crate::burndown::ledger_path_in(fab, r, project),
            None => crate::burndown::ledger_path(fab, project),
        };
        match crate::burndown::latest_rows(&path) {
            Ok(read) => rows.extend(read),
            Err(e) => unavailable.push(format!("{project}'s ledger {}: {e}", path.display())),
        }
    }
    (rows, unavailable)
}

/// gen3 staletick.py `main` after its words are read: one sweep over `rows` under `root` (the fleet's global dir, where
/// the latch and the chat store it posts into live, as gen3's standalone binding puts them). -> (rc, stdout, stderr).
pub fn tick(root: &Path, st: &Settings, rows: &BTreeMap<String, Map<String, Value>>, unavailable: &[String], dry: bool, quiet: bool, as_json: bool) -> (i32, String, String) {
    let poster = |owner: &str, text: &str, key: &str| post_digest(root, st, owner, text, key);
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
    }
    let mut err = String::new();
    for why in &report.unavailable {
        err.push_str(&format!("staletick: source UNAVAILABLE \u{2014} {why}\n"));
    }
    for (owner, _) in &report.failed {
        err.push_str(&format!("staletick: digest to @{owner} FAILED to post \u{2014} its rows stay unlatched and re-propose next pass\n"));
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
}
