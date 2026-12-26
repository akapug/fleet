//! Every look-up is read-only, bounded to <= 8 s and <= 6 KB, runs in parallel for multi-look turns,
//! prefers in-process console readers, and never invokes a shell or passes user words as CLI flags.
//! Failed or empty look-ups return an explicit anti-hallucination ready sentence (Contract §0e #1).

use crate::voice_call::age_words;
use crate::voice_stream::{LookCmd, LookKind};
use fleetd_chat::render::{truthy, Row};
use fleetd_chat::rows::parse as parse_rows;
use fleetd_chat::store::ChatStore;
use fleetd_infra::fs::read_regular;
use fleetd_infra::time::{days_from_civil, parse_ts_epoch, Zone};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Per-lookup wall-clock cap (Contract §3: 8 s at most each).
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(8);
/// Per-lookup text cap (Contract §3: 6 KB at most each).
const LOOKUP_MAX_BYTES: usize = 6 * 1024;
/// How much of a room's end a look-up reads: the busiest room is 35 MB, and there are hundreds.
const ROOM_TAIL_BYTES: u64 = 256 * 1024;
/// What a look-up with nothing to tell begins with. It is for the model and never spoken.
const READY: &str = "Answer with this and nothing from memory: ";
/// Bounded read cap for individual seat files.
const META_MAX_BYTES: u64 = 64 * 1024;
/// Bounded read cap for multi-project registry files (live `_global/registry.json` is ~75 KB+).
const REGISTRY_MAX_BYTES: u64 = 2 * 1024 * 1024;

/// Callback signature for reading transcript ACL status lines for a slice of `(seat, program, face)`.
pub type StatusReader = Arc<dyn Fn(&[(&str, &str, &str)]) -> Vec<Value> + Send + Sync>;
type StatusFn<'a> = &'a dyn Fn(&[(&str, &str, &str)]) -> Vec<Value>;

/// In-process console readers optionally bound onto `ChatPage` / `VoiceFront` so look-ups and
/// project headlines use what the console already holds without spawning subprocesses.
#[derive(Clone, Default)]
pub struct VoiceLookups {
    /// All-projects open task rows (`fab task list --json --all-projects`), bound from `Console::tasks`.
    pub tasks: Option<crate::home_work::TaskRows>,
    /// Transcript ACL status reader (`BackingStore::statuses`), bound from `Console`.
    pub statuses: Option<StatusReader>,
    /// Returns true while a replaced front from a handover reload is still alive and draining.
    /// `None` (or returning `false`) means no prior front is draining, so startup restart recovery runs at once.
    pub replaced_alive: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
}

/// Outcome of one executed `@look` command, recorded in the triage ledger and fed back to the model.
#[derive(Clone, Debug)]
pub(crate) struct LookResult {
    pub what: String,
    pub ms: u64,
    pub ok: bool,
    pub text: String,
    pub source: String,
}

/// The time his question is about, on his own clock (`clock.zone`). Each row a look-up gives carries its day, hour
/// and age, so that a row of last week is never told as the news of last night.
#[derive(Clone)]
pub(crate) struct AskedTime {
    zone: Arc<Zone>,
    now: i64,
    since: i64,
    /// The span in his words: "last night".
    span: &'static str,
    /// Whether he named it himself. Without a word of his the last day counts as now.
    named: bool,
}

/// Words that only say when: they find no row.
const TIME_WORDS: &[&str] = &["overnight", "tonight", "night", "today", "yesterday", "morning", "afternoon", "evening", "now", "currently", "recent", "recently", "latest", "last"];

impl AskedTime {
    pub(crate) fn of(store: &ChatStore, asked: &str) -> Self {
        let name = fleetd_chat::settings::Settings::new(store.settings_root()).foreign("clock.zone").and_then(|v| v.as_str().map(|s| s.trim().to_owned()));
        let name = name.filter(|n| !n.is_empty()).unwrap_or_else(|| "America/Los_Angeles".to_owned());
        let zone = Zone::load(Path::new("/usr/share/zoneinfo"), &name).unwrap_or_else(|_| Zone::local());
        Self::at(zone, now_epoch_s() as i64, asked)
    }

    fn at(zone: Zone, now: i64, asked: &str) -> Self {
        let words = format!(" {} ", crate::voice_call::normalize_sentence(asked));
        let says = |any: &[&str]| any.iter().any(|w| words.contains(&format!(" {w} ")));
        let (y, m, d) = zone.date_at(now);
        let midnight = zone.wall_to_utc(days_from_civil(y, m, d) * 86_400);
        // An evening begins at five; before noon "tonight" is the one just past.
        let evening = |days_ago: i64| midnight - days_ago * 86_400 + 17 * 3600;
        let (since, span) = if says(&["overnight", "last night"]) {
            (evening(1), "last night")
        } else if says(&["tonight"]) {
            (evening(i64::from(now < midnight + 12 * 3600)).min(now - 6 * 3600), "tonight")
        } else if says(&["yesterday"]) {
            (midnight - 86_400, "yesterday or today")
        } else if says(&["last hour", "past hour"]) {
            (now - 3600, "the last hour")
        } else if says(&["this morning", "this afternoon", "today"]) {
            (midnight, "today")
        } else if says(&["right now", "currently", "at the moment"]) {
            (now - 12 * 3600, "the last hours")
        } else if says(&["this week", "last week", "past week", "last few days", "monday", "tuesday", "wednesday", "thursday", "friday", "saturday", "sunday"]) {
            (midnight - 13 * 86_400, "the last two weeks")
        } else if says(&["ever"]) {
            (0, "any day")
        } else {
            return Self { zone: Arc::new(zone), now, since: now - 86_400, span: "the last day", named: false };
        };
        Self { zone: Arc::new(zone), now, since, span, named: true }
    }

    fn told(&self, at: i64) -> String {
        const DAYS: [&str; 7] = ["Thursday", "Friday", "Saturday", "Sunday", "Monday", "Tuesday", "Wednesday"];
        const COUNTS: [&str; 11] = ["no", "one", "two", "three", "four", "five", "six", "seven", "eight", "nine", "ten"];
        let (y, m, d) = self.zone.date_at(at);
        let old = |n: i64, unit: &str| {
            let count = usize::try_from(n).ok().and_then(|n| COUNTS.get(n)).map_or_else(|| n.to_string(), |c| (*c).to_owned());
            format!("{count} {unit}{} old", if n == 1 { "" } else { "s" })
        };
        let age = match (self.now - at).max(0) {
            s if s < 60 => "just now".to_owned(),
            s if s < 3600 => old(s / 60, "minute"),
            s if s < 86_400 => old(s / 3600, "hour"),
            s => old(s / 86_400, "day"),
        };
        let day = DAYS[days_from_civil(y, m, d).rem_euclid(7) as usize];
        format!("{day} {m}-{d:02}, {}, {age}", self.zone.clock_12h(at))
    }

    /// What stands before a row of the time `at`: its day and age, and OLD when it is from before the time he asks about.
    fn before_row(&self, at: Option<i64>) -> String {
        match at {
            Some(at) if at < self.since => format!("[OLD: {}] ", self.told(at)),
            Some(at) => format!("[{}] ", self.told(at)),
            None => "[its time is not known] ".to_owned(),
        }
    }
}

fn row_time(row: &Row) -> Option<i64> {
    row.get("ts").and_then(Value::as_str).and_then(parse_ts_epoch).map(|t| t as i64)
}

/// The time of a status line, as [`AskedTime::before_row`] takes it.
fn status_time(status: &Value) -> Option<i64> {
    status.get("at").and_then(Value::as_f64).filter(|at| *at > 0.0).map(|at| at as i64)
}

impl LookResult {
    /// The facts in it: no heading, and none when it found nothing.
    pub(crate) fn rows(&self) -> impl Iterator<Item = &str> {
        let nothing = self.text.starts_with(READY);
        self.text.lines().filter(move |l| !nothing && !l.ends_with(':'))
    }
}

/// Execute up to 3 `@look` commands side by side (Contract §3: several of one turn run side by side). `asked`: his words,
/// which say what time he asks about.
pub(crate) fn run_lookups_parallel(
    store: &ChatStore,
    lookups: &VoiceLookups,
    lead_seat: &str,
    cmds: &[LookCmd],
    asked: &str,
) -> Vec<LookResult> {
    run_lookups_within(store, lookups, lead_seat, cmds, asked, LOOKUP_TIMEOUT)
}

fn run_lookups_within(
    store: &ChatStore, lookups: &VoiceLookups, lead_seat: &str, cmds: &[LookCmd], asked: &str, limit: Duration,
) -> Vec<LookResult> {
    // Each on a thread of its own that nobody joins: a reader that hangs is told as a failure after the limit, and its
    // thread ends when the reader does.
    let started = Instant::now();
    let waits: Vec<_> = cmds
        .iter()
        .map(|cmd| {
            let (tell, told) = std::sync::mpsc::channel();
            let (store, lookups, lead, cmd) = (store.clone(), lookups.clone(), lead_seat.to_owned(), cmd.clone());
            let time = AskedTime::of(&store, &format!("{asked} {}", cmd.arg));
            let _ = std::thread::Builder::new().name("voice-look".into()).spawn(move || {
                fleetd_infra::dutyio::fold("voice-front", || {
                    let _ = tell.send(run_one_lookup(&store, &lookups, &lead, &cmd, &time));
                });
            });
            told
        })
        .collect();
    cmds.iter()
        .zip(waits)
        .map(|(cmd, told)| {
            told.recv_timeout(limit.saturating_sub(started.elapsed())).unwrap_or_else(|_| LookResult {
                what: format!("{} {}", cmd.kind.as_str(), cmd.arg).trim().to_owned(),
                ms: started.elapsed().as_millis() as u64,
                ok: false,
                text: ready_failure(match cmd.kind {
                    LookKind::Landed => "the landings",
                    LookKind::Tasks => "the tasks",
                    LookKind::Lead => "what the leads said",
                    LookKind::Said => "the rooms",
                    LookKind::Agents => "the agents",
                }),
                source: "lookup".into(),
            })
        })
        .collect()
}

/// Whether `name` is the project he means by `target`: one spoken name can stand for several registered ones ("fleet" for
/// the one that lands and the one its agents belong to), and so can one lead.
fn same_project(projects: &BTreeMap<String, ProjectInfo>, target: &str, name: &str) -> bool {
    let leads = |p: &str| projects.get(p).map(|i| i.leads.as_slice()).unwrap_or_default();
    name.eq_ignore_ascii_case(target)
        || spoken_project_name(name).eq_ignore_ascii_case(&spoken_project_name(target))
        || leads(target).iter().any(|l| leads(name).contains(l))
}

pub(crate) fn lookup_key_of(cmd: &LookCmd) -> String {
    format!("{}:{}", cmd.kind.as_str(), cmd.arg.trim().to_ascii_lowercase())
}

fn run_one_lookup(
    store: &ChatStore,
    lookups: &VoiceLookups,
    lead_seat: &str,
    cmd: &LookCmd,
    time: &AskedTime,
) -> LookResult {
    let started = Instant::now();
    let what = format!("{} {}", cmd.kind.as_str(), cmd.arg).trim().to_owned();
    let (ok, text, source) = match cmd.kind {
        LookKind::Landed => look_landed(store, lead_seat, &cmd.arg, time),
        LookKind::Tasks => look_tasks(store, lookups, &cmd.arg, time),
        LookKind::Lead => look_lead(store, lookups, lead_seat, &cmd.arg, time),
        LookKind::Said => look_said(store, &cmd.arg, time),
        LookKind::Agents => look_agents(store, lookups, lead_seat, &cmd.arg, time),
    };
    LookResult {
        what,
        ms: started.elapsed().as_millis() as u64,
        ok,
        text: clip_bytes(&text, LOOKUP_MAX_BYTES),
        source,
    }
}

/// Anti-hallucination ready sentence for failed/timed-out look-ups (Contract §0e #1).
pub(crate) fn ready_failure(what: &str) -> String {
    format!("{READY}I could not read {what} just now.")
}

fn ready_empty(msg: &str) -> String {
    format!("{READY}{msg}")
}

/// What was found, in words he can hear, for when the model does not put it into words itself.
pub(crate) fn told_plainly(results: &[LookResult]) -> String {
    let said: Vec<String> = results
        .iter()
        .map(|r| match r.text.strip_prefix(READY) {
            Some(sentence) => sentence.to_owned(),
            None => {
                let plain: Vec<&str> = r
                    .text
                    .lines()
                    .take(3)
                    .map(|l| l.split_once(" Say that first;").map_or(l, |(head, _)| head))
                    .collect();
                clip_chars(&crate::voice_stream::clean_spoken_talk(&plain.join("\n")), 320)
            }
        })
        .collect();
    said.join(" ")
}

/// The newest `keep` rows of a room, newest first, from its end alone.
fn recent_rows(store: &ChatStore, room: &str, keep: usize) -> Vec<Row> {
    use std::io::{Read, Seek, SeekFrom};
    let read = || -> std::io::Result<Vec<u8>> {
        let mut file = fleetd_infra::fs::open_no_follow(&store.room_path(room), std::fs::OpenOptions::new().read(true), true)?;
        let from = file.metadata()?.len().saturating_sub(ROOM_TAIL_BYTES);
        file.seek(SeekFrom::Start(from))?;
        let mut bytes = Vec::new();
        file.take(ROOM_TAIL_BYTES).read_to_end(&mut bytes)?;
        if from > 0 {
            let whole = bytes.iter().position(|b| *b == b'\n').map_or(bytes.len(), |at| at + 1);
            bytes.drain(..whole);
        }
        Ok(bytes)
    };
    // fail-open-allow: a room that does not read is not searched; the others are
    let bytes = read().unwrap_or_default();
    parse_rows(&bytes).refs().into_iter().rev().take(keep).cloned().collect()
}

#[derive(Clone, Debug, Default)]
pub(crate) struct ProjectInfo {
    pub name: String,
    pub leads: Vec<String>,
    pub retired: bool,
}

/// Outcome of matching a spoken project name against active registered projects (Fault A & H).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ProjectMatch {
    All,
    Found(String),
    Ambiguous(Vec<String>),
    Maybe(String),
    Unknown(String),
}

impl ProjectMatch {
    pub(crate) fn clarification(&self) -> Option<String> {
        match self {
            Self::All | Self::Found(_) => None,
            Self::Ambiguous(hits) => Some(format!("Did you mean {}?", join_or_spoken(hits))),
            Self::Maybe(one) => Some(format!("Did you mean {}?", spoken_project_name(one))),
            Self::Unknown(q) => Some(format!("I do not know a project named {q}.")),
        }
    }
}

/// Active spoken + raw project names for receiver matching (`classify_pass_policy`).
pub(crate) fn active_project_receivers(store: &ChatStore, default_fleet_lead: &str) -> Vec<String> {
    let projects = discover_projects(store, default_fleet_lead);
    let mut out = Vec::new();
    for p in projects.values().filter(|p| !p.retired && !p.name.starts_with('.')) {
        out.push(p.name.clone());
        let spoken = spoken_project_name(&p.name);
        if !spoken.eq_ignore_ascii_case(&p.name) {
            out.push(spoken);
        }
    }
    out
}

/// Sorted, deduplicated spoken names of active projects for the static `talk` prompt prefix
/// (Fault A: keeps the model aware of active projects without exposing internal suffixes).
pub(crate) fn active_project_spoken_names(store: &ChatStore, default_fleet_lead: &str) -> Vec<String> {
    let projects = discover_projects(store, default_fleet_lead);
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut out = Vec::new();
    for p in projects.values().filter(|p| !p.retired && !p.name.starts_with('.')) {
        let spoken = spoken_project_name(&p.name);
        if !spoken.is_empty() && seen.insert(spoken.to_ascii_lowercase()) {
            out.push(spoken);
        }
    }
    out.sort_by_key(|s| s.to_ascii_lowercase());
    out
}

/// Natural spoken label for a replying seat (Fault D: never speak raw seat IDs like
/// `lead-seat-next` when the seat is a known project or fleet lead).
pub(crate) fn spoken_seat_label(store: &ChatStore, default_fleet_lead: &str, seat: &str) -> String {
    let seat_trim = seat.trim();
    if seat_trim.is_empty() {
        return "The lead".to_owned();
    }
    if !default_fleet_lead.is_empty() && seat_trim.eq_ignore_ascii_case(default_fleet_lead) {
        return "The fleet lead".to_owned();
    }
    let projects = discover_projects(store, default_fleet_lead);
    for info in projects.values().filter(|p| !p.retired) {
        if info.leads.iter().any(|l| l.eq_ignore_ascii_case(seat_trim)) {
            let proj = spoken_project_name(&info.name);
            if proj.eq_ignore_ascii_case("fleet") {
                return "The fleet lead".to_owned();
            }
            return format!("The {proj} lead");
        }
    }
    // "fleet-lander-expert": the lander expert, as he calls him.
    if let Some(part) = seat_trim.strip_suffix("-expert") {
        return format!("The {} expert", part.strip_prefix("fleet-").unwrap_or(part).replace('-', " "));
    }
    seat_trim.replace('-', " ")
}

/// Discover all registered projects and their lead seats from the live console files
/// (`<global>/registry.json`, `<fleet_home>/*/registry.json`, `<global>/registry-authored.json`,
/// `<global>/land/*.jsonl`, and seat records).
pub(crate) fn discover_projects(store: &ChatStore, default_fleet_lead: &str) -> BTreeMap<String, ProjectInfo> {
    let mut projects: BTreeMap<String, ProjectInfo> = BTreeMap::new();
    let global = store.fleet_global();

    let ingest_projects_map = |projects: &mut BTreeMap<String, ProjectInfo>, map: &serde_json::Map<String, Value>| {
        for (raw_key, entry) in map {
            let name = entry
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| raw_key.split('/').next().unwrap_or(raw_key).trim());
            if name.is_empty() || name.starts_with('.') {
                continue;
            }
            let retired = entry.get("retired").and_then(Value::as_bool).unwrap_or(false)
                || entry
                    .get("status")
                    .and_then(Value::as_str)
                    .is_some_and(|s| matches!(s, "shelf" | "retired" | "archived" | "dormant"));
            let info = projects
                .entry(name.to_owned())
                .or_insert_with(|| ProjectInfo { name: name.to_owned(), ..Default::default() });
            if retired {
                info.retired = true;
            }
            if let Some(members) = entry.pointer("/team/members").and_then(Value::as_array) {
                for m in members {
                    let role = m.get("role").and_then(Value::as_str).unwrap_or("").trim();
                    let seat = m.get("seat").and_then(Value::as_str).unwrap_or("").trim();
                    if role.eq_ignore_ascii_case("lead")
                        && !seat.is_empty()
                        && !info.leads.iter().any(|s| s.eq_ignore_ascii_case(seat))
                    {
                        info.leads.push(seat.to_owned());
                    }
                }
            }
        }
    };

    // 1. Landed logs under `<global>/land/*.jsonl`.
    if let Ok(all) = crate::engine_lands::read(global) {
        for p in all {
            if !p.name.starts_with('.') {
                projects
                    .entry(p.name.clone())
                    .or_insert_with(|| ProjectInfo { name: p.name, ..Default::default() });
            }
        }
    }

    // 2. `<global>/registry.json` (`{"projects": { ... }}`, live registry copied into scratch homes too).
    if let Some(val) = read_json_bounded_limit(&global.join("registry.json"), REGISTRY_MAX_BYTES) {
        if let Some(map) = val.get("projects").and_then(Value::as_object) {
            ingest_projects_map(&mut projects, map);
        }
    }

    // 3. `<fleet_home>/*/registry.json` (per-project registries; skip `_global` and multi-project maps).
    if let Some(fleet_home) = global.parent() {
        if let Ok(entries) = std::fs::read_dir(fleet_home) {
            for entry in entries.flatten() {
                if entry.file_name().to_str().is_some_and(|n| n.starts_with('_') || n.starts_with('.')) {
                    continue;
                }
                let reg_path = entry.path().join("registry.json");
                let Some(val) = read_json_bounded_limit(&reg_path, REGISTRY_MAX_BYTES) else {
                    continue;
                };
                if let Some(map) = val.get("projects").and_then(Value::as_object) {
                    ingest_projects_map(&mut projects, map);
                    continue;
                }
                let name = val
                    .get("name")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .or_else(|| entry.file_name().to_str().map(str::to_owned));
                let Some(name) = name.filter(|n| !n.starts_with('.')) else { continue };
                let retired = val.get("retired").and_then(Value::as_bool).unwrap_or(false)
                    || val
                        .get("status")
                        .and_then(Value::as_str)
                        .is_some_and(|s| matches!(s, "shelf" | "retired" | "archived" | "dormant"));
                let info = projects
                    .entry(name.clone())
                    .or_insert_with(|| ProjectInfo { name, ..Default::default() });
                if retired {
                    info.retired = true;
                }
                if let Some(members) = val.pointer("/team/members").and_then(Value::as_array) {
                    for m in members {
                        let role = m.get("role").and_then(Value::as_str).unwrap_or("").trim();
                        let seat = m.get("seat").and_then(Value::as_str).unwrap_or("").trim();
                        if role.eq_ignore_ascii_case("lead")
                            && !seat.is_empty()
                            && !info.leads.iter().any(|s| s.eq_ignore_ascii_case(seat))
                        {
                            info.leads.push(seat.to_owned());
                        }
                    }
                }
            }
        }
    }

    // 4. `<global>/registry-authored.json`.
    if let Some(val) = read_json_bounded_limit(&global.join("registry-authored.json"), REGISTRY_MAX_BYTES) {
        if let Some(map) = val.get("projects").and_then(Value::as_object) {
            ingest_projects_map(&mut projects, map);
        }
    }

    // 4. Seat register (`<state>/seats/*.json`).
    let register = fleetd_seats::record::Register::new(store.global_dir.join("seats"), global.join("seats"));
    for stem in register.own_names().unwrap_or_default() {
        let Some(val) = read_json_bounded(&register.own_path(&stem)) else {
            continue;
        };
        let archived = val.get("retired").and_then(Value::as_bool).unwrap_or(false)
            || val.get("archived").and_then(Value::as_bool).unwrap_or(false);
        if archived {
            continue;
        }
        let proj = val.get("project").and_then(Value::as_str).unwrap_or("").trim();
        let role = val.get("role").and_then(Value::as_str).unwrap_or("").trim();
        if !proj.is_empty() {
            let info = projects
                .entry(proj.to_owned())
                .or_insert_with(|| ProjectInfo { name: proj.to_owned(), ..Default::default() });
            if role.eq_ignore_ascii_case("lead") && !info.leads.iter().any(|s| s.eq_ignore_ascii_case(&stem)) {
                info.leads.push(stem);
            }
        }
    }

    // 5. Configured fleet lead ensures `fleet` is known even in minimal test fixtures.
    if !default_fleet_lead.is_empty() {
        let info = projects
            .entry("fleet".to_owned())
            .or_insert_with(|| ProjectInfo { name: "fleet".to_owned(), ..Default::default() });
        if !info.leads.iter().any(|s| s.eq_ignore_ascii_case(default_fleet_lead)) {
            info.leads.insert(0, default_fleet_lead.to_owned());
        }
    }

    projects
}

/// Human-spoken display name for a project ID (Contract §0g: never speak internal suffixes like
/// `-platform`, `-inc`, `-repo`, or `-gen<N>` aloud; `resolve_project_name` maps spoken names back).
pub(crate) fn spoken_project_name(raw: &str) -> String {
    let mut s = raw.trim();
    if let Some((stem, tail)) = s.rsplit_once("-gen") {
        if !stem.is_empty() && !tail.is_empty() && tail.chars().all(|c| c.is_ascii_digit()) {
            s = stem;
        }
    }
    for suffix in ["-platform", "-inc", "-repo"] {
        if let Some(stem) = s.strip_suffix(suffix) {
            if !stem.is_empty() {
                s = stem;
                break;
            }
        }
    }
    s.to_owned()
}

/// Match `raw` against active registered projects by exact name, spoken name, distinguishing word,
/// prefix, or sound (Fault A & H). Unsure between two -> `Ambiguous`; common word 1 edit from a
/// real name (e.g. `"when"` vs `"wren"`) -> `Maybe` so the voice asks `"Did you mean ...?"`.
pub(crate) fn match_project_name(
    projects: &BTreeMap<String, ProjectInfo>,
    raw: &str,
) -> ProjectMatch {
    let q = strip_project_qualifiers(raw);
    if q.is_empty()
        || q.eq_ignore_ascii_case("all")
        || q.eq_ignore_ascii_case("every")
        || q.eq_ignore_ascii_case("everything")
        || q.eq_ignore_ascii_case("all projects")
    {
        return ProjectMatch::All;
    }
    let active: Vec<&str> = projects
        .values()
        .filter(|p| !p.retired && !p.name.starts_with('.'))
        .map(|p| p.name.as_str())
        .collect();
    let q_lower = q.to_ascii_lowercase();
    let q_compact = compact_alnum(&q_lower);
    if q_compact.is_empty() {
        return ProjectMatch::All;
    }

    // 1. Exact case-insensitive match on full registry key.
    if let Some(hit) = active.iter().find(|p| p.eq_ignore_ascii_case(&q_lower)) {
        return ProjectMatch::Found((*hit).to_owned());
    }

    // 2. Exact compact match on full key OR spoken display name ("ProjectA" -> "project-a-platform",
    //    "project-b" -> "project-b-inc" even when "project-b-support" is also active!).
    let spoken_exact: Vec<String> = active
        .iter()
        .filter(|p| {
            compact_alnum(p) == q_compact || compact_alnum(&spoken_project_name(p)) == q_compact
        })
        .map(|p| (*p).to_owned())
        .collect();
    if spoken_exact.len() == 1 {
        return ProjectMatch::Found(spoken_exact[0].clone());
    }
    if spoken_exact.len() > 1 {
        return ProjectMatch::Ambiguous(spoken_exact.into_iter().take(3).collect());
    }

    let common = is_common_word(&q_compact);

    // 3. Distinguishing word or prefix match against active projects.
    let word_hits: Vec<String> = active
        .iter()
        .filter(|p| {
            let words = project_distinguishing_words(p);
            words.iter().any(|w| {
                *w == q_compact
                    || (!common && q_compact.len() >= 3 && (w.starts_with(&q_compact) || q_compact.starts_with(w.as_str()) && w.len() >= 4))
            }) || (!common
                && q_compact.len() >= 3
                && (compact_alnum(p).starts_with(&q_compact)
                    || p.to_ascii_lowercase().starts_with(&format!("{q_lower}-"))))
        })
        .map(|p| (*p).to_owned())
        .collect();
    if word_hits.len() == 1 {
        return ProjectMatch::Found(word_hits[0].clone());
    }
    if word_hits.len() >= 2 && word_hits.len() <= 3 {
        return ProjectMatch::Ambiguous(word_hits);
    }

    // 4. Unique substring match (only for non-common words of len >= 3).
    if !common && q_compact.len() >= 3 {
        let sub_hits: Vec<String> = active
            .iter()
            .filter(|p| compact_alnum(p).contains(&q_compact))
            .map(|p| (*p).to_owned())
            .collect();
        if sub_hits.len() == 1 {
            return ProjectMatch::Found(sub_hits[0].clone());
        }
        if sub_hits.len() >= 2 && sub_hits.len() <= 3 {
            return ProjectMatch::Ambiguous(sub_hits);
        }
    }

    // 5. Phonetic / sound / edit-distance match against active projects.
    let q_sound = sound_key(&q_compact);
    let mut exact_sound_or_close: Vec<String> = Vec::new();
    let mut maybe_hits: Vec<String> = Vec::new();
    for p in &active {
        let candidates = project_match_keys(p);
        let best_dist = candidates
            .iter()
            .map(|c| edit_distance(&q_compact, c))
            .min()
            .unwrap_or(usize::MAX);
        let sound_hit = q_compact.len() >= 4
            && !q_sound.is_empty()
            && candidates.iter().any(|c| c.len() >= 4 && sound_key(c) == q_sound);
        if common {
            // Fault H: common English word ("when") NEVER auto-matches a project/name ("wren"),
            // only asks "Did you mean wren?" when 1 edit from a short real name.
            if best_dist == 1 && candidates.iter().any(|c| edit_distance(&q_compact, c) == 1 && c.len() >= 3) {
                maybe_hits.push((*p).to_owned());
            }
            continue;
        }
        let max_close = if q_compact.len() >= 7 { 2 } else { 1 };
        if (q_compact.len() >= 4 && (best_dist <= max_close || sound_hit))
            || (q_compact.len() == 3 && best_dist == 1 && sound_hit)
        {
            exact_sound_or_close.push((*p).to_owned());
        } else if q_compact.len() >= 5 && best_dist == 2 {
            maybe_hits.push((*p).to_owned());
        }
    }
    if exact_sound_or_close.len() == 1 {
        return ProjectMatch::Found(exact_sound_or_close[0].clone());
    }
    if exact_sound_or_close.len() >= 2 && exact_sound_or_close.len() <= 3 {
        return ProjectMatch::Ambiguous(exact_sound_or_close);
    }
    if maybe_hits.len() == 1 {
        return ProjectMatch::Maybe(maybe_hits[0].clone());
    }
    if maybe_hits.len() >= 2 && maybe_hits.len() <= 3 {
        return ProjectMatch::Ambiguous(maybe_hits);
    }

    ProjectMatch::Unknown(q)
}

/// Compatibility wrapper returning `Ok(None)` for All, `Ok(Some(id))` for Found, or `Err(spoken_clarification)`.
pub(crate) fn resolve_project_name(
    projects: &BTreeMap<String, ProjectInfo>,
    raw: &str,
) -> Result<Option<String>, String> {
    match match_project_name(projects, raw) {
        ProjectMatch::All => Ok(None),
        ProjectMatch::Found(id) => Ok(Some(id)),
        other => Err(other.clarification().unwrap_or_else(|| format!("I do not know a project named {raw}."))),
    }
}

/// Suggest a `"Did you mean <seat>?"` hint when a misheard common word or near-miss (like `"when"`
/// for `"wren"`) did not exact-match an active seat (Fault H).
pub(crate) fn suggest_seat_by_sound(requested: &str, valid_seats: &[String]) -> Option<String> {
    let q = strip_project_qualifiers(requested);
    let q_compact = compact_alnum(&q);
    if q_compact.len() < 3 {
        return None;
    }
    let mut hits: Vec<String> = Vec::new();
    for seat in valid_seats {
        let keys = project_match_keys(seat);
        let dist = keys.iter().map(|k| edit_distance(&q_compact, k)).min().unwrap_or(usize::MAX);
        if dist == 1 {
            hits.push(seat.clone());
        }
    }
    if hits.len() == 1 {
        Some(format!("Did you mean {}?", hits[0]))
    } else if hits.len() >= 2 && hits.len() <= 3 {
        Some(format!("Did you mean {}?", hits.join(" or ")))
    } else {
        None
    }
}

/// Collect cross-project lead headlines from transcripts via `crate::sensors::statuses` (Contract §0b):
/// newest first, with age, plain words without scores!
pub(crate) fn collect_project_headlines(
    store: &ChatStore,
    statuses_fn: StatusFn<'_>,
    default_fleet_lead: &str,
) -> Vec<String> {
    let projects = discover_projects(store, default_fleet_lead);
    let mut pairs: Vec<(String, String)> = Vec::new();
    let mut seen_seats: BTreeSet<String> = BTreeSet::new();
    for info in projects.values().filter(|p| !p.retired) {
        for lead in &info.leads {
            let lower = lead.to_ascii_lowercase();
            if seen_seats.insert(lower) {
                pairs.push((info.name.clone(), lead.clone()));
            }
        }
    }
    if pairs.is_empty() {
        return Vec::new();
    }
    let asked: Vec<(&str, &str, &str)> = pairs
        .iter()
        .map(|(_, seat)| (seat.as_str(), "its program", ""))
        .collect();
    let results = statuses_fn(&asked);
    let now_s = now_epoch_s();

    let mut ranked: Vec<(f64, String)> = Vec::new();
    for ((proj, seat), val) in pairs.into_iter().zip(results) {
        let words = val
            .get("status")
            .and_then(Value::as_str)
            .or_else(|| val.get("text").and_then(Value::as_str))
            .map(single_line)
            .unwrap_or_default();
        if words.is_empty() {
            continue;
        }
        let at = val.get("at").and_then(Value::as_f64).unwrap_or(0.0);
        let age = if at > 0.0 {
            age_words((now_s - at).max(0.0) as u64)
        } else {
            "unknown age".to_owned()
        };
        let line = format!("{} ({seat}, {age} ago): {}", spoken_project_name(&proj), clip_chars(&words, 160));
        ranked.push((at, line));
    }
    // Newest first!
    ranked.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
    ranked.into_iter().take(12).map(|(_, line)| line).collect()
}

fn look_landed(store: &ChatStore, lead_seat: &str, raw_project: &str, time: &AskedTime) -> (bool, String, String) {
    let projects_map = discover_projects(store, lead_seat);
    let target = match resolve_project_name(&projects_map, raw_project) {
        Ok(p) => p,
        Err(why) => return (false, ready_empty(&why), "lands".into()),
    };
    let all = match crate::engine_lands::read(store.fleet_global()) {
        Ok(all) => all,
        Err((_, why)) => {
            return (
                false,
                ready_failure(&format!("the landings ({})", clip_chars(&single_line(&why), 80))),
                "lands".into(),
            );
        }
    };
    let now_ms = now_epoch_ms();
    let filtered: Vec<_> = all
        .into_iter()
        .filter(|p| target.as_deref().is_none_or(|t| same_project(&projects_map, t, &p.name)))
        .collect();
    if filtered.is_empty() {
        // No log is no zero: a project that lands another way has none here.
        let what = target.as_deref().map(spoken_project_name).unwrap_or_else(|| "any project".to_owned());
        return (true, ready_empty(&format!("I have no landing log for {what}, so I cannot say what landed there.")), "lands".into());
    }
    let count_window = |hours: u64| -> String {
        let since = now_ms.saturating_sub(hours * 3_600_000);
        let mut by: Vec<(usize, &str)> = filtered
            .iter()
            .map(|p| (p.said.landed.iter().filter(|l| l.at_ms >= since).count(), p.name.as_str()))
            .filter(|(n, _)| *n > 0)
            .collect();
        by.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(b.1)));
        let total: usize = by.iter().map(|(n, _)| *n).sum();
        if by.is_empty() {
            "0".to_owned()
        } else {
            let each: Vec<String> = by
                .iter()
                .map(|(n, name)| format!("{} {n}", spoken_project_name(name)))
                .collect();
            format!("{total} ({})", each.join(", "))
        }
    };
    let mut newest: Vec<_> = filtered
        .iter()
        .flat_map(|p| p.said.landed.iter().map(move |l| (l.at_ms, p.name.as_str(), l)))
        .collect();
    newest.sort_by_key(|(at, ..)| std::cmp::Reverse(*at));
    let mut out = vec![
        format!("Landed last hour: {}", count_window(1)),
        format!("Landed last 24 hours: {}", count_window(24)),
    ];
    for (at, pname, l) in newest.into_iter().take(10) {
        out.push(format!(
            "- {}[{}] {} by {}",
            time.before_row(i64::try_from(at / 1000).ok()),
            spoken_project_name(pname),
            clip_chars(&single_line(&l.branch), 80),
            l.author
        ));
    }
    (true, out.join("\n"), "lands".into())
}

fn look_tasks(store: &ChatStore, lookups: &VoiceLookups, raw_words: &str, time: &AskedTime) -> (bool, String, String) {
    let rows = match &lookups.tasks {
        Some(reader) => match reader() {
            Ok(r) => r,
            Err(_) => return (false, ready_failure("the tasks"), "tasks".into()),
        },
        None => match run_fab_task_list(LOOKUP_TIMEOUT) {
            Ok(r) => r,
            Err(_) => return (false, ready_failure("the tasks"), "tasks".into()),
        },
    };
    let projects = discover_projects(store, "");
    let resolved_proj = resolve_project_name(&projects, raw_words).ok().flatten();
    let tokens: Vec<String> = raw_words
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '/' && c != '-' && c != '_')
        .map(str::to_ascii_lowercase)
        .filter(|t| t.len() >= 2 && !is_stopword(t))
        .collect();

    let mut matches: Vec<(usize, String)> = Vec::new();
    for r in &rows {
        let state = r
            .get("status")
            .or_else(|| r.get("state"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if matches!(state, "done" | "closed" | "abandoned" | "cancelled") {
            continue;
        }
        let id = r.get("id").and_then(Value::as_str).unwrap_or("").trim();
        let proj = r
            .get("project")
            .or_else(|| r.get("about"))
            .and_then(Value::as_str)
            .unwrap_or("fleet")
            .trim();
        let prio = r.get("priority").and_then(Value::as_str).unwrap_or("").trim();
        let owner = r.get("owner").and_then(Value::as_str).unwrap_or("unowned").trim();
        let title = r.get("title").and_then(Value::as_str).unwrap_or("").trim();
        let next = r.get("next").and_then(Value::as_str).unwrap_or("").trim();
        if id.is_empty() && title.is_empty() {
            continue;
        }
        let hay = format!("{id} {proj} {owner} {title} {next}").to_ascii_lowercase();
        let mut score = 0usize;
        if let Some(ref rp) = resolved_proj {
            if proj.eq_ignore_ascii_case(rp) {
                score += 3;
            }
        }
        for tok in &tokens {
            if hay.contains(tok) {
                score += 1;
            }
        }
        if tokens.is_empty() && resolved_proj.is_none() {
            score = 1;
        }
        if score == 0 {
            continue;
        }
        // An open task stands today however old it is: it carries its day, and no OLD.
        let changed = status_time(r).or_else(|| r.get("ts").and_then(Value::as_str).and_then(parse_ts_epoch).map(|t| t as i64)).map(|at| format!(", last changed {}", time.told(at))).unwrap_or_default();
        let line = format!(
            "{id} [{} {prio} {state} owner={owner}{changed}]: {}",
            spoken_project_name(proj),
            clip_chars(&single_line(title), 120)
        );
        matches.push((score, line));
    }
    matches.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    if matches.is_empty() {
        return (
            true,
            ready_empty(&format!("There are no open tasks matching {raw_words}.")),
            "tasks".into(),
        );
    }
    let total = matches.len();
    let mut lines = vec![format!("Matching open tasks ({total} found):")];
    for (_, line) in matches.into_iter().take(15) {
        lines.push(format!("- {line}"));
    }
    (true, lines.join("\n"), "tasks".into())
}

/// Match a spoken name against active (non-retired, non-archived) agents' OWN names BEFORE
/// falling back to project names (e.g. `"gpu ai"`, `"gpu-ai"`, `"the gpu AI lead"` -> `"gpu-ai-claude"`).
/// When `only` is given, only those names count: the register also keeps the records of agents that are gone.
pub(crate) fn match_active_agent_name(
    store: &ChatStore,
    raw: &str,
    only: Option<&[String]>,
) -> Option<String> {
    let trimmed = raw.trim().trim_start_matches('@').trim();
    if trimmed.is_empty() {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "all" | "every" | "everything" | "all projects" | "lead" | "the lead" | "fleet lead" | "the fleet lead"
    ) {
        return None;
    }
    // One everyday word that is only a part of a name ("the front", "support", "next") names no agent.
    const PARTS: &[&str] = &["front", "door", "next", "builder", "builders", "control", "mission", "support", "api", "local", "harness", "dev"];
    let word = compact_alnum(&crate::voice_stream::strip_spoken_seat_qualifiers(trimmed));
    if PARTS.contains(&word.as_str()) {
        return None;
    }
    let global = store.fleet_global();
    let register = fleetd_seats::record::Register::new(store.global_dir.join("seats"), global.join("seats"));
    let mut seats: Vec<String> = Vec::new();
    let mut lead_seats: Vec<String> = Vec::new();
    let mut archived_seats: BTreeSet<String> = BTreeSet::new();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    for stem in register.own_names().unwrap_or_default() {
        let Some(val) = read_json_bounded(&register.own_path(&stem)) else {
            continue;
        };
        let archived = val.get("retired").and_then(Value::as_bool).unwrap_or(false)
            || val.get("archived").and_then(Value::as_bool).unwrap_or(false);
        if archived {
            archived_seats.insert(stem.to_ascii_lowercase());
            continue;
        }
        if only.is_some_and(|names| !names.iter().any(|n| n.eq_ignore_ascii_case(&stem))) {
            continue;
        }
        let role = val.get("role").and_then(Value::as_str).unwrap_or("").trim();
        if role.eq_ignore_ascii_case("lead") {
            lead_seats.push(stem.clone());
        }
        if seen.insert(stem.to_ascii_lowercase()) {
            seats.push(stem);
        }
    }
    if let Some(names) = only {
        for s in names {
            let l = s.to_ascii_lowercase();
            if !archived_seats.contains(&l) && seen.insert(l) {
                seats.push(s.clone());
            }
        }
    }
    if let Some(hit) = crate::voice_stream::match_seat_by_sound(trimmed, &seats) {
        return Some(hit);
    }
    // If multiple seats share the prefix (e.g. `harbor-claude` lead + `harbor-neon` worker) and the
    // owner asked for "... lead", prefer a unique lead seat matching that name.
    if lower.ends_with(" lead") && !lead_seats.is_empty() {
        if let Some(hit) = crate::voice_stream::match_seat_by_sound(trimmed, &lead_seats) {
            return Some(hit);
        }
    }
    None
}

/// Whether `raw` is just a project's own name: then the project is meant, also where one agent alone carries that word.
fn is_project_name(projects: &BTreeMap<String, ProjectInfo>, raw: &str) -> bool {
    let said = compact_alnum(&strip_project_qualifiers(raw));
    projects.values().any(|p| !p.retired && (compact_alnum(&p.name) == said || compact_alnum(&spoken_project_name(&p.name)) == said))
}

fn look_lead(
    store: &ChatStore,
    lookups: &VoiceLookups,
    default_fleet_lead: &str,
    raw_project: &str,
    time: &AskedTime,
) -> (bool, String, String) {
    // First hold the spoken name against active agents' own names, only then against projects.
    let projects = discover_projects(store, default_fleet_lead);
    if let Some(agent_seat) = match_active_agent_name(store, raw_project, None).filter(|_| !is_project_name(&projects, raw_project)) {
        let mut lines = Vec::new();
        if let Some(statuses_fn) = &lookups.statuses {
            let asked = [(agent_seat.as_str(), "its program", "")];
            if let Some(val) = statuses_fn(&asked).into_iter().next() {
                let words = val
                    .get("status")
                    .and_then(Value::as_str)
                    .or_else(|| val.get("text").and_then(Value::as_str))
                    .map(single_line)
                    .unwrap_or_default();
                if !words.is_empty() {
                    lines.push(format!("{}{agent_seat} (transcript): {}", time.before_row(status_time(&val)), clip_chars(&words, 180)));
                }
            }
        }
        let mut chat_hits: Vec<(Option<i64>, String)> = Vec::new();
        for room in list_public_rooms(store) {
            for row in recent_rows(store, &room, 80) {
                if truthy(row.get("ack")) || truthy(row.get("react")) {
                    continue;
                }
                let from = row.get("from").and_then(Value::as_str).unwrap_or("").trim();
                if !from.eq_ignore_ascii_case(&agent_seat) {
                    continue;
                }
                let text = row.get("text").and_then(Value::as_str).unwrap_or("").trim();
                if text.is_empty() || text.starts_with('[') {
                    continue;
                }
                let at = row_time(&row);
                chat_hits.push((at, format!("{}{from} in #{room}: {}", time.before_row(at), clip_chars(&single_line(text), 180))));
            }
        }
        chat_hits.sort_by_key(|hit| std::cmp::Reverse(hit.0));
        for (_, line) in chat_hits.into_iter().take(6) {
            lines.push(line);
        }
        if lines.is_empty() {
            return (
                true,
                ready_empty(&format!("I found no recent update from {}.", agent_seat.replace('-', " "))),
                "lead".into(),
            );
        }
        return (true, lines.join("\n"), "lead".into());
    }
    let target = match resolve_project_name(&projects, raw_project) {
        Ok(p) => p,
        Err(why) => return (false, ready_empty(&why), "lead".into()),
    };
    let selected: Vec<&ProjectInfo> = projects
        .values()
        .filter(|p| !p.retired && target.as_deref().is_none_or(|t| p.name.eq_ignore_ascii_case(t)))
        .collect();
    if selected.is_empty() {
        return (
            false,
            ready_empty(&format!("I do not know a lead for {raw_project}.")),
            "lead".into(),
        );
    }
    let mut lines = Vec::new();

    // Transcript headlines first via console's own statuses reader when bound.
    if let Some(statuses_fn) = &lookups.statuses {
        let mut pairs: Vec<(&str, &str)> = Vec::new();
        for p in &selected {
            for lead in &p.leads {
                pairs.push((p.name.as_str(), lead.as_str()));
            }
        }
        if !pairs.is_empty() {
            let asked: Vec<(&str, &str, &str)> = pairs.iter().map(|(_, s)| (*s, "its program", "")).collect();
            for ((proj, seat), val) in pairs.into_iter().zip(statuses_fn(&asked)) {
                let words = val
                    .get("status")
                    .and_then(Value::as_str)
                    .or_else(|| val.get("text").and_then(Value::as_str))
                    .map(single_line)
                    .unwrap_or_default();
                if !words.is_empty() {
                    let when = time.before_row(status_time(&val));
                    lines.push(format!("{when}{} lead {seat} (transcript): {}", spoken_project_name(proj), clip_chars(&words, 180)));
                }
            }
        }
    }

    // Recent non-DM room messages from those lead seats.
    let wanted_leads: BTreeSet<String> = selected
        .iter()
        .flat_map(|p| p.leads.iter().map(|s| s.to_ascii_lowercase()))
        .collect();
    if !wanted_leads.is_empty() {
        let mut chat_hits: Vec<(Option<i64>, String)> = Vec::new();
        for room in list_public_rooms(store) {
            for row in recent_rows(store, &room, 80) {
                if truthy(row.get("ack")) || truthy(row.get("react")) {
                    continue;
                }
                let from = row.get("from").and_then(Value::as_str).unwrap_or("").trim();
                if !wanted_leads.contains(&from.to_ascii_lowercase()) {
                    continue;
                }
                let text = row.get("text").and_then(Value::as_str).unwrap_or("").trim();
                if text.is_empty() || text.starts_with('[') {
                    continue;
                }
                let at = row_time(&row);
                chat_hits.push((at, format!("{}{from} in #{room}: {}", time.before_row(at), clip_chars(&single_line(text), 180))));
            }
        }
        chat_hits.sort_by_key(|hit| std::cmp::Reverse(hit.0));
        for (_, line) in chat_hits.into_iter().take(6) {
            lines.push(line);
        }
    }

    if lines.is_empty() {
        let who = target.as_deref().map(spoken_project_name).unwrap_or_else(|| raw_project.to_owned());
        return (
            true,
            ready_empty(&format!("I found no recent update from the {who} lead.")),
            "lead".into(),
        );
    }
    (true, lines.join("\n"), "lead".into())
}

/// Search ONLY non-DM rooms that the console already shows him (Contract §3: private lane and
/// other people's DMs are NEVER searched). Rows of the time he asks about come first; when there is none, the data itself
/// says so before the few older ones.
fn look_said(store: &ChatStore, raw_words: &str, time: &AskedTime) -> (bool, String, String) {
    let tokens: Vec<String> = raw_words
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '-' && c != '_')
        .map(str::to_ascii_lowercase)
        .filter(|t| t.len() >= 2 && !is_stopword(t) && !TIME_WORDS.contains(&t.as_str()))
        // "nodes" finds the row that says "node".
        .map(|t| if t.len() > 4 && t.ends_with('s') && !t.ends_with("ss") { t[..t.len() - 1].to_owned() } else { t })
        .collect();
    if tokens.is_empty() {
        return (false, ready_empty("I need a topic to search in the rooms."), "chat".into());
    }
    let mut hits: Vec<(usize, Option<i64>, String)> = Vec::new();
    for room in list_public_rooms(store) {
        for row in recent_rows(store, &room, 200) {
            if truthy(row.get("ack")) || truthy(row.get("react")) {
                continue;
            }
            let from = row.get("from").and_then(Value::as_str).unwrap_or("").trim();
            let text = row.get("text").and_then(Value::as_str).unwrap_or("").trim();
            if from.is_empty() || text.is_empty() {
                continue;
            }
            let lower = text.to_ascii_lowercase();
            let score = tokens.iter().filter(|t| lower.contains(t.as_str())).count();
            if score == 0 {
                continue;
            }
            hits.push((score, row_time(&row), format!("#{room} {from}: {}", clip_chars(&single_line(text), 200))));
        }
    }
    let best = hits.iter().map(|h| h.0).max().unwrap_or(0);
    // A row of the asked time that holds one chance word is no better than an old one that is about it.
    let of_the_time = |hit: &(usize, Option<i64>, String)| hit.1.is_some_and(|at| at >= time.since) && hit.0 * 2 >= best;
    hits.sort_by_key(|hit| std::cmp::Reverse((of_the_time(hit), hit.0, hit.1)));
    if hits.is_empty() {
        return (
            true,
            ready_empty(&format!("Nothing in the rooms mentioned {raw_words}.")),
            "chat".into(),
        );
    }
    let fresh = hits.iter().filter(|h| of_the_time(h)).count();
    let (head, keep) = if fresh == 0 {
        (format!("Nobody said anything about '{raw_words}' in {}. Say that first; of the older rows tell only the day (\"the last I find is from ...\"), never as the reason:", time.span), 3)
    } else {
        (format!("Room messages matching '{raw_words}':"), if time.named { fresh.min(12) } else { 12 })
    };
    let mut lines = vec![head];
    for (_, at, line) in hits.into_iter().take(keep) {
        lines.push(format!("- {}{line}", time.before_row(at)));
    }
    (true, lines.join("\n"), "chat".into())
}

fn look_agents(store: &ChatStore, lookups: &VoiceLookups, lead_seat: &str, raw_project: &str, time: &AskedTime) -> (bool, String, String) {
    let projects = discover_projects(store, lead_seat);
    let matched_agent = match_active_agent_name(store, raw_project, None).filter(|_| !is_project_name(&projects, raw_project));
    let target = if matched_agent.is_some() {
        None
    } else {
        match resolve_project_name(&projects, raw_project) {
            Ok(p) => p,
            Err(why) => return (false, ready_empty(&why), "agents".into()),
        }
    };
    let global = store.fleet_global();
    let register = fleetd_seats::record::Register::new(store.global_dir.join("seats"), global.join("seats"));
    let now_s = now_epoch_s();

    let mut seats: Vec<(String, String, String, bool)> = Vec::new();
    let Ok(names) = register.own_names() else { return (false, ready_failure("the agents"), "agents".into()) };
    for stem in names {
        let Some(val) = read_json_bounded(&register.own_path(&stem)) else {
            continue;
        };
        let archived = val.get("retired").and_then(Value::as_bool).unwrap_or(false)
            || val.get("archived").and_then(Value::as_bool).unwrap_or(false);
        if archived {
            continue;
        }
        let proj = val.get("project").and_then(Value::as_str).unwrap_or("fleet").trim().to_owned();
        if let Some(ref agent) = matched_agent {
            if !stem.eq_ignore_ascii_case(agent) {
                continue;
            }
        } else if let Some(ref want) = target {
            if !same_project(&projects, want, &proj) {
                continue;
            }
        }
        let role = val.get("role").and_then(Value::as_str).unwrap_or("worker").trim().to_owned();
        let rests = fleetd_seats::wake::policy::rests(
            &fleetd_seats::wake::read::rest_record(global, &stem),
            now_s,
        );
        seats.push((stem, proj, role, rests));
    }
    if seats.is_empty() {
        let who = target.as_deref().map(spoken_project_name).unwrap_or_else(|| "any project".to_owned());
        return (true, ready_empty(&format!("No active agents are listed for {who}.")), "agents".into());
    }
    seats.sort_by(|a, b| a.3.cmp(&b.3).then_with(|| a.1.cmp(&b.1)).then_with(|| a.0.cmp(&b.0)));

    let statuses: Vec<Value> = if let Some(statuses_fn) = &lookups.statuses {
        let asked: Vec<(&str, &str, &str)> = seats.iter().map(|(s, ..)| (s.as_str(), "its program", "")).collect();
        statuses_fn(&asked)
    } else {
        vec![Value::Null; seats.len()]
    };

    let mut lines = vec![format!("{} agents, {} of them resting; at most 20 are listed:", seats.len(), seats.iter().filter(|s| s.3).count())];
    for ((seat, proj, role, rests), st) in seats.into_iter().zip(statuses).take(20) {
        let state = if rests { "resting" } else { "active" };
        let summary = st
            .get("status")
            .and_then(Value::as_str)
            .or_else(|| st.get("text").and_then(Value::as_str))
            .map(single_line)
            .unwrap_or_default();
        let proj_spoken = spoken_project_name(&proj);
        if summary.is_empty() {
            lines.push(format!("- {seat} ({proj_spoken}, {role}, {state})"));
        } else {
            lines.push(format!("- {seat} ({proj_spoken}, {role}, {state}): {}{}", time.before_row(status_time(&st)), clip_chars(&summary, 120)));
        }
    }
    (true, lines.join("\n"), "agents".into())
}

/// Non-DM rooms only (never `dm-*`, never hidden `.files`).
fn list_public_rooms(store: &ChatStore) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(&store.chat_dir) else {
        return Vec::new();
    };
    let mut rooms: Vec<String> = entries
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            let stem = name.strip_suffix(".jsonl")?;
            if stem.starts_with('.') || stem.starts_with("dm-") {
                return None;
            }
            Some(stem.to_owned())
        })
        .collect();
    rooms.sort();
    rooms
}

/// Fixed-argv fallback for `@look tasks` when `Console::tasks` is not bound (never a shell,
/// never passes user words as CLI flags, strict 8 s wall timeout).
fn run_fab_task_list(timeout: Duration) -> Result<Vec<Value>, String> {
    let mut child = Command::new("fab")
        .args(["task", "list", "--json", "--all-projects"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| e.to_string())?;

    let mut stdout = child.stdout.take().ok_or("no stdout")?;
    let reader = std::thread::Builder::new()
        .name("voice-fab-read".into())
        .spawn(move || {
            fleetd_infra::dutyio::fold("voice-fab-read", || {
                let mut buf = Vec::new();
                let _ = std::io::Read::read_to_end(&mut stdout, &mut buf);
                buf
            })
        })
        .expect("spawn voice-fab-read");
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let bytes = reader.join().unwrap_or_default();
                if !status.success() {
                    return Err(format!("fab exit {status}"));
                }
                let val: Value = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
                return if let Some(arr) = val.as_array() {
                    Ok(arr.clone())
                } else if let Some(arr) = val.get("tasks").and_then(Value::as_array) {
                    Ok(arr.clone())
                } else {
                    Ok(Vec::new())
                };
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err("timeout".into());
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(e) => {
                let _ = child.kill();
                return Err(e.to_string());
            }
        }
    }
}

fn read_json_bounded(path: &Path) -> Option<Value> {
    read_json_bounded_limit(path, META_MAX_BYTES)
}

fn read_json_bounded_limit(path: &Path, max_bytes: u64) -> Option<Value> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if !meta.file_type().is_file() || meta.len() > max_bytes {
        return None;
    }
    let bytes = read_regular(path).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn strip_project_qualifiers(raw: &str) -> String {
    let mut s = raw.trim().trim_start_matches('@').trim();
    loop {
        let lower = s.to_ascii_lowercase();
        if let Some(rest) = lower.strip_prefix("the ").map(|_| &s[4..]) {
            s = rest.trim();
            continue;
        }
        let mut trimmed = false;
        for tail in [" lead", " project", " team", " repo"] {
            if lower.ends_with(tail) && s.len() > tail.len() {
                s = s[..s.len() - tail.len()].trim();
                trimmed = true;
                break;
            }
        }
        if !trimmed {
            break;
        }
    }
    s.to_owned()
}

fn compact_alnum(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

fn project_distinguishing_words(name: &str) -> Vec<String> {
    const GENERIC: &[&str] = &[
        "platform", "inc", "repo", "app", "dev", "service", "services", "core", "cli", "web",
        "api", "mobile", "support", "gate", "lead", "seat", "expert", "worker",
    ];
    spoken_project_name(name)
        .split(|c: char| !c.is_ascii_alphanumeric())
        .map(str::to_ascii_lowercase)
        .filter(|w| w.len() >= 3 && !GENERIC.contains(&w.as_str()))
        .collect()
}

fn project_match_keys(name: &str) -> Vec<String> {
    let mut keys = Vec::new();
    let spoken = compact_alnum(&spoken_project_name(name));
    if !spoken.is_empty() {
        keys.push(spoken);
    }
    let full = compact_alnum(name);
    if !full.is_empty() && !keys.contains(&full) {
        keys.push(full);
    }
    for w in project_distinguishing_words(name) {
        if !keys.contains(&w) {
            keys.push(w);
        }
    }
    keys
}

fn join_or_spoken(names: &[String]) -> String {
    let spoken: Vec<String> = names.iter().map(|n| spoken_project_name(n)).collect();
    match spoken.as_slice() {
        [] => String::new(),
        [a] => a.clone(),
        [a, b] => format!("{a} or {b}"),
        _ => format!("{}, or {}", spoken[..spoken.len() - 1].join(", "), spoken[spoken.len() - 1]),
    }
}

fn sound_key(word: &str) -> String {
    let bytes: Vec<char> = word.chars().filter(|c| c.is_ascii_alphabetic()).collect();
    let Some(&first) = bytes.first() else {
        return String::new();
    };
    let mut out = String::new();
    out.push(first);
    let mut prev = first;
    for &c in &bytes[1..] {
        let mapped = match c {
            'a' | 'e' | 'i' | 'o' | 'u' | 'y' | 'h' | 'w' => continue,
            'p' | 'b' | 'f' | 'v' => 'b',
            'c' | 'k' | 'q' | 'g' | 'j' | 's' | 'x' | 'z' => 's',
            'd' | 't' => 't',
            'm' | 'n' => 'n',
            other => other,
        };
        if mapped != prev {
            out.push(mapped);
            prev = mapped;
        }
    }
    out
}

fn edit_distance(a: &str, b: &str) -> usize {
    let av: Vec<char> = a.chars().collect();
    let bv: Vec<char> = b.chars().collect();
    if av.is_empty() {
        return bv.len();
    }
    if bv.is_empty() {
        return av.len();
    }
    let mut prev: Vec<usize> = (0..=bv.len()).collect();
    let mut curr = vec![0usize; bv.len() + 1];
    for (i, &ca) in av.iter().enumerate() {
        curr[0] = i + 1;
        for (j, &cb) in bv.iter().enumerate() {
            let cost = usize::from(ca != cb);
            curr[j + 1] = (prev[j + 1] + 1).min(curr[j] + 1).min(prev[j] + cost);
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    prev[bv.len()]
}

fn is_common_word(w: &str) -> bool {
    matches!(
        w,
        "when" | "what" | "where" | "who" | "why" | "how" | "which" | "whose"
            | "the" | "this" | "that" | "these" | "those" | "there" | "their" | "then" | "them" | "they"
            | "with" | "from" | "into" | "about" | "some" | "more" | "just" | "very" | "good" | "done"
            | "back" | "next" | "last" | "open" | "work" | "time" | "make" | "sure" | "lead" | "team"
            | "call" | "line" | "voice" | "check" | "lander" | "release" | "status" | "accounts"
            | "gemini" | "claude" | "codex" | "today" | "tonight" | "right" | "now" | "here"
    )
}

fn is_stopword(w: &str) -> bool {
    matches!(
        w,
        "the" | "and" | "for" | "with" | "that" | "this" | "from" | "about" | "what" | "whats"
            | "open" | "are" | "was" | "were" | "did" | "any" | "anybody" | "has" | "have"
    )
}

fn single_line(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn clip_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        s.to_owned()
    } else {
        let kept: String = s.chars().take(max_chars.saturating_sub(1)).collect();
        format!("{kept}…")
    }
}

fn clip_bytes(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_owned();
    }
    let mut end = max_bytes.saturating_sub(3);
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...", &s[..end])
}

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

fn now_epoch_s() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    // danger: reached-people: active projects in registry.json are reported unknown or misheard words wake the wrong lead
    #[test]
    fn resolve_project_name_matches_short_aliases_sound_and_clarifies_ambiguous_or_common() {
        let mut projects = BTreeMap::new();
        for name in [
            "fleet",
            "project-a-platform",
            "project-b-inc",
            "project-b-support",
            "alpha-api",
            "alpha-web",
            "wren",
        ] {
            projects.insert(name.to_owned(), ProjectInfo { name: name.to_owned(), ..Default::default() });
        }
        assert_eq!(resolve_project_name(&projects, "all").unwrap(), None);
        assert_eq!(resolve_project_name(&projects, "project-a").unwrap().as_deref(), Some("project-a-platform"));
        assert_eq!(resolve_project_name(&projects, "ProjectA").unwrap().as_deref(), Some("project-a-platform"));
        assert_eq!(resolve_project_name(&projects, "the project-a lead").unwrap().as_deref(), Some("project-a-platform"));
        // Spoken exact match picks project-b-inc even when project-b-support is also active.
        assert_eq!(resolve_project_name(&projects, "project-b").unwrap().as_deref(), Some("project-b-inc"));
        // Ambiguous prefix asks "Did you mean ...?".
        assert_eq!(
            match_project_name(&projects, "alpha"),
            ProjectMatch::Ambiguous(vec!["alpha-api".into(), "alpha-web".into()])
        );
        // Common word 1 edit from "wren" never auto-resolves; asks "Did you mean wren?".
        assert_eq!(match_project_name(&projects, "when"), ProjectMatch::Maybe("wren".into()));
        assert_eq!(
            match_project_name(&projects, "when").clarification().as_deref(),
            Some("Did you mean wren?")
        );
        assert!(resolve_project_name(&projects, "nonexistent-proj").is_err());
    }

    // danger: reached-people: live global registry.json projects map is skipped so spoken project names fail lookup
    #[test]
    fn discover_projects_reads_global_registry_projects_map_and_skips_shelf() {
        let root = std::env::temp_dir().join(format!("voice-discover-reg-{}-{}", std::process::id(), now_epoch_ms()));
        let global = root.join("_global");
        let chat_dir = global.join("chat");
        std::fs::create_dir_all(&chat_dir).unwrap();
        std::fs::write(
            global.join("registry.json"),
            json!({
                "version": 1,
                "projects": {
                    "project-a-platform": {"name": "project-a-platform", "status": "active"},
                    "project-b-inc": {"name": "project-b-inc", "status": "active"},
                    "project-b-support": {"name": "project-b-support", "status": "active"},
                    "old-app": {"name": "old-app", "status": "shelf"}
                }
            })
            .to_string(),
        )
        .unwrap();
        let store = ChatStore::new(&chat_dir, &global);
        let projects = discover_projects(&store, "lead-seat");
        assert_eq!(resolve_project_name(&projects, "ProjectA").unwrap().as_deref(), Some("project-a-platform"));
        assert_eq!(resolve_project_name(&projects, "project-b").unwrap().as_deref(), Some("project-b-inc"));
        assert!(resolve_project_name(&projects, "old-app").is_err(), "shelf projects must stay inactive");
        let _ = std::fs::remove_dir_all(&root);
    }

    // danger: false-green: "what landed on fleet" is answered with nothing, for the landings stand under the project's longer name
    #[test]
    fn one_spoken_name_finds_every_project_it_stands_for() {
        let project = |name: &str, leads: &[&str]| {
            (name.to_owned(), ProjectInfo { name: name.to_owned(), leads: leads.iter().map(|l| (*l).to_owned()).collect(), retired: false })
        };
        let projects = BTreeMap::from([
            project("alpha", &["alpha-lead"]), project("alpha-platform", &[]), project("alpha-next", &["alpha-lead"]), project("beta", &[]), project("gamma", &[]),
        ]);
        for name in ["alpha", "alpha-platform", "alpha-next"] {
            assert!(same_project(&projects, "alpha", name), "{name}");
        }
        assert!(!same_project(&projects, "alpha", "beta") && !same_project(&projects, "beta", "gamma"));
    }

    // danger: stuck: a task list that never answers leaves him with "let me check" and then nothing
    #[test]
    fn a_look_up_that_never_comes_back_is_told_as_a_failure() {
        let root = std::env::temp_dir().join(format!("voice-look-hang-{}-{}", std::process::id(), now_epoch_ms()));
        std::fs::create_dir_all(root.join("chat")).unwrap();
        let store = ChatStore::new(root.join("chat"), &root);
        let (hold, held) = std::sync::mpsc::channel::<()>();
        let held = std::sync::Mutex::new(held);
        let lookups = VoiceLookups {
            tasks: Some(Arc::new(move || {
                let _ = held.lock().unwrap().recv();
                Ok(Vec::new())
            })),
            statuses: None,
            replaced_alive: None,
        };
        let cmds = [LookCmd { kind: LookKind::Tasks, arg: "lander".into() }];
        let got = run_lookups_within(&store, &lookups, "", &cmds, "", Duration::from_millis(50));
        assert!(!got[0].ok && told_plainly(&got) == "I could not read the tasks just now.", "{got:?}");
        drop(hold);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn look_said_never_searches_private_dm_lanes() {
        let root = std::env::temp_dir().join(format!("voice-look-said-{}-{}", std::process::id(), now_epoch_ms()));
        let chat_dir = root.join("chat");
        std::fs::create_dir_all(&chat_dir).unwrap();
        std::fs::write(
            chat_dir.join("main.jsonl"),
            json!({"id": "m1", "ts": "2026-12-24T21:00:00Z", "from": "lead-seat", "text": "voice line failed on first message due to cold prompt"}).to_string() + "\n",
        )
        .unwrap();
        std::fs::write(
            chat_dir.join("dm-secret-seat.jsonl"),
            json!({"id": "d1", "ts": "2026-12-24T21:01:00Z", "from": "secret-seat", "text": "private secret-token-xyz about voice line"}).to_string() + "\n",
        )
        .unwrap();
        std::fs::write(
            chat_dir.join("dm-voice-front.jsonl"),
            json!({"id": "d2", "ts": "2026-12-24T21:02:00Z", "from": "owner", "text": "private owner-dm-token about voice line"}).to_string() + "\n",
        )
        .unwrap();

        let store = ChatStore::new(&chat_dir, &root);
        let (ok, text, _) = look_said(&store, "voice line", &AskedTime::of(&store, ""));
        assert!(ok, "{text}");
        assert!(text.contains("cold prompt"), "{text}");
        assert!(!text.contains("secret-token-xyz") && !text.contains("owner-dm-token"), "DMs leaked into @look said: {text}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn look_tasks_works_across_all_projects_and_returns_ready_sentence_on_failure() {
        let root = std::env::temp_dir().join(format!("voice-look-tasks-{}-{}", std::process::id(), now_epoch_ms()));
        std::fs::create_dir_all(root.join("chat")).unwrap();
        let store = ChatStore::new(root.join("chat"), &root);
        let lookups = VoiceLookups {
            tasks: Some(Arc::new(|| {
                Ok(vec![
                    json!({"id": "task/101", "project": "fleet", "priority": "P1", "state": "open", "owner": "land-expert", "title": "Fix lander retry queue"}),
                    json!({"id": "pa/42", "project": "project-a-platform", "priority": "P1", "state": "active", "owner": "pa-lead", "title": "Ship invite mail template"}),
                ])
            })),
            statuses: None,
            replaced_alive: None,
        };
        let (ok1, text1, _) = look_tasks(&store, &lookups, "lander", &AskedTime::of(&store, ""));
        assert!(ok1 && text1.contains("task/101") && text1.contains("lander"), "{text1}");
        let (ok2, text2, _) = look_tasks(&store, &lookups, "project-a-platform", &AskedTime::of(&store, ""));
        assert!(ok2 && text2.contains("pa/42") && text2.contains("invite mail"), "{text2}");

        let failing = VoiceLookups {
            tasks: Some(Arc::new(|| Err("task store unavailable".into()))),
            statuses: None,
            replaced_alive: None,
        };
        let (ok3, text3, _) = look_tasks(&store, &failing, "lander", &AskedTime::of(&store, ""));
        assert!(!ok3 && text3.contains("Answer with this and nothing from memory:"), "{text3}");
        let _ = std::fs::remove_dir_all(&root);
    }

    // danger: reached-people: @look lead / agents fails for an agent whose project has another name
    #[test]
    fn look_lead_and_agents_match_agent_name_before_project() {
        let root = std::env::temp_dir().join(format!("voice-look-agent-first-{}-{}", std::process::id(), now_epoch_ms()));
        let global = root.join("_global");
        let chat_dir = global.join("chat");
        std::fs::create_dir_all(global.join("seats")).unwrap();
        std::fs::create_dir_all(&chat_dir).unwrap();
        std::fs::write(
            global.join("seats/gpu-ai-claude.json"),
            json!({"seat": "gpu-ai-claude", "project": "cellar", "role": "lead"}).to_string(),
        )
        .unwrap();
        std::fs::write(
            global.join("seats/cellar-claude.json"),
            json!({"seat": "cellar-claude", "project": "cellar", "role": "lead"}).to_string(),
        )
        .unwrap();
        std::fs::write(
            chat_dir.join("cellar.jsonl"),
            json!({"id": "h1", "ts": "2026-12-25T00:00:00Z", "from": "gpu-ai-claude", "text": "Serving at 180 tok/s."}).to_string() + "\n",
        )
        .unwrap();
        let store = ChatStore::new(&chat_dir, &global);
        let lookups = VoiceLookups::default();
        for spoken in ["gpu ai", "gpu-ai", "the gpu AI lead"] {
            let (ok, text, _) = look_lead(&store, &lookups, "lead-seat", spoken, &AskedTime::of(&store, ""));
            assert!(ok && text.contains("180 tok/s"), "look_lead({spoken}) => ok={ok} text={text}");
            let (ok_a, text_a, _) = look_agents(&store, &lookups, "lead-seat", spoken, &AskedTime::of(&store, ""));
            assert!(ok_a && text_a.contains("gpu-ai-claude"), "look_agents({spoken}) => ok={ok_a} text={text_a}");
        }
        let _ = std::fs::remove_dir_all(&root);
    }
}
