//! Every look-up is read-only, bounded to <= 8 s and <= 6 KB, runs in parallel for multi-look turns,
//! prefers in-process console readers, and never invokes a shell or passes user words as CLI flags.
//! Failed or empty look-ups return an explicit anti-hallucination ready sentence (Contract §0e #1).

use crate::pages_people_trace::Seen;
use crate::voice_call::now_epoch_ms;
use crate::voice_stream::{compact_alnum, LookCmd, LookKind};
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
const ROOM_FIRST_BYTES: u64 = 32 * 1024;
/// What a look-up with nothing to tell begins with. It is for the model and never spoken.
pub(crate) const READY: &str = "Answer with this and nothing from memory: ";
/// Bounded read cap for individual seat files.
const META_MAX_BYTES: u64 = 64 * 1024;

/// Callback signature for reading transcript ACL status lines for a slice of `(seat, program, face)`.
pub type StatusReader = Arc<dyn Fn(&[(&str, &str, &str)]) -> Vec<Value> + Send + Sync>;
type AgentsReader = Arc<dyn Fn() -> Option<(Vec<Seen>, u64)> + Send + Sync>;

/// In-process console readers optionally bound onto `ChatPage` / `VoiceFront` so look-ups and
/// project headlines use what the console already holds without spawning subprocesses.
#[derive(Clone, Default)]
pub struct VoiceLookups {
    /// All-projects open task rows (`fab task list --json --all-projects`), bound from `Console::tasks`.
    pub tasks: Option<crate::home_work::TaskRows>,
    /// The rows of the same record by id, ended ones too: the titles of what landed.
    pub named: Option<crate::home_work::TasksById>,
    /// Transcript ACL status reader (`BackingStore::statuses`), bound from `Console`.
    pub statuses: Option<StatusReader>,
    /// The agents as the Agents page's held read draws them, and that read's age in seconds; `None` inside when it holds none.
    pub(crate) agents: Option<AgentsReader>,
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
    span: std::borrow::Cow<'static, str>,
    /// How many hours back, when he named them: a count is then of these and of no others.
    hours: Option<i64>,
    /// Whether he named it himself. Without a word of his the last day counts as now.
    named: bool,
    /// He asked for counts: every project's is then told, not only the two busiest.
    every_project: bool,
    /// He asked for the last or newest thing: it is told by its time, not by its weight.
    newest: bool,
}

/// The hours of "the last 12 hours", "past twenty-four hours", "half a day", "last day"; none named: None.
fn asked_hours(words: &str) -> Option<i64> {
    if words.contains(" half a day ") {
        return Some(12);
    }
    if words.contains(" last day ") || words.contains(" past day ") {
        return Some(24);
    }
    let words: Vec<&str> = words.split_whitespace().collect();
    words.iter().enumerate().filter(|(_, w)| matches!(**w, "last" | "past")).find_map(|(at, _)| {
        let rest = &words[at + 1..];
        let end = rest.iter().take(3).position(|w| matches!(*w, "hour" | "hours"))?;
        if end == 0 {
            return (rest[0] == "hour").then_some(1);
        }
        number(&rest[..end].concat())
    })
    // "12h", as he or the model writes it short.
    .or_else(|| words.iter().find_map(|w| number(w.strip_suffix('h')?)))
}

/// "since 9 pm", "since 930", "since noon": the last time the clock stood there, and how it is said.
fn asked_since(words: &str, zone: &Zone, now: i64) -> Option<(i64, String)> {
    let mut rest = words.split_whitespace().skip_while(|w| *w != "since").skip(1);
    let (word, next) = (rest.next()?, rest.next().unwrap_or(""));
    let digits: String = word.chars().take_while(char::is_ascii_digit).collect();
    let half = [&word[digits.len()..], next].into_iter().find(|w| matches!(*w, "am" | "pm"));
    let (hour, minute) = match word {
        "noon" => (12, 0),
        "midnight" => (0, 0),
        _ => {
            let n: i64 = digits.parse().ok()?;
            if digits.len() > 2 { (n / 100, n % 100) } else { (n, 0) }
        }
    };
    if hour > 23 || minute > 59 {
        return None;
    }
    // Without "am" or "pm" it is the later of the two that has passed.
    let hours = match half {
        Some("am") => vec![hour % 12],
        Some("pm") => vec![hour % 12 + 12],
        None if (1..=12).contains(&hour) && word != "noon" => vec![hour % 12, hour % 12 + 12],
        _ => vec![hour],
    };
    let (y, m, d) = zone.date_at(now);
    let midnight = zone.wall_to_utc(days_from_civil(y, m, d) * 86_400);
    let at = hours.into_iter().map(|h| midnight + h * 3600 + minute * 60).map(|at| if at > now { at - 86_400 } else { at }).max()?;
    Some((at, format!("since {}", zone.clock_12h(at))))
}

/// What stands where a project's name goes, without the span written around it: "all 12h" -> "all".
fn without_span(raw: &str) -> String {
    const SPAN: &[&str] = &[
        "in", "over", "during", "for", "of", "the", "past", "last", "since", "hour", "hours", "hr", "hrs", "day", "half", "a", "today",
        "tonight", "overnight", "yesterday", "night", "morning", "afternoon", "evening", "this", "week", "am", "pm", "noon", "midnight", "or", "so",
    ];
    let spans = |word: &&str| {
        let word = crate::voice_call::normalize_sentence(word);
        let digits = word.trim_start_matches(|c: char| c.is_ascii_digit());
        SPAN.contains(&word.as_str()) || number(&word).is_some() || (digits.len() < word.len() && matches!(digits, "" | "h" | "hr" | "hrs" | "am" | "pm"))
    };
    let words: Vec<&str> = raw.split_whitespace().collect();
    let from = words.iter().position(|w| !spans(w)).unwrap_or(words.len());
    let to = words.iter().rposition(|w| !spans(w)).map_or(from, |at| at + 1);
    words[from..to].join(" ")
}

/// One to forty-eight, in figures or in words ("fortyeight": the hyphen is gone by now).
fn number(word: &str) -> Option<i64> {
    const ONES: [&str; 19] = ["one", "two", "three", "four", "five", "six", "seven", "eight", "nine", "ten", "eleven", "twelve", "thirteen", "fourteen", "fifteen", "sixteen", "seventeen", "eighteen", "nineteen"];
    let one = |w: &str| ONES.iter().position(|o| *o == w).map(|at| at as i64 + 1);
    let tens = [("twenty", 20), ("thirty", 30), ("forty", 40)].iter().find_map(|(ten, n)| {
        let rest = word.strip_prefix(ten)?;
        if rest.is_empty() { Some(*n) } else { one(rest).filter(|o| *o < 10).map(|o| n + o) }
    });
    word.parse().ok().or_else(|| one(word)).or(tens).filter(|n| (1..=48).contains(n))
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
        if let Some(hours) = asked_hours(&words) {
            let span = if hours == 1 { "the last hour".into() } else { format!("the last {hours} hours").into() };
            return Self { zone: Arc::new(zone), now, since: now - hours * 3600, span, hours: Some(hours), named: true, every_project: false, newest: false };
        }
        if let Some((since, span)) = asked_since(&words, &zone, now) {
            return Self { zone: Arc::new(zone), now, since, span: span.into(), hours: None, named: true, every_project: false, newest: false };
        }
        let (since, span) = if says(&["overnight", "last night"]) {
            (evening(1), "last night")
        } else if says(&["tonight"]) {
            (evening(i64::from(now < midnight + 12 * 3600)).min(now - 6 * 3600), "tonight")
        } else if says(&["yesterday"]) {
            (midnight - 86_400, "yesterday or today")
        } else if says(&["this morning", "this afternoon", "today"]) {
            (midnight, "today")
        } else if says(&["right now", "currently", "at the moment"]) {
            (now - 12 * 3600, "the last hours")
        } else if says(&["this week", "last week", "past week", "last few days", "monday", "tuesday", "wednesday", "thursday", "friday", "saturday", "sunday"]) {
            (midnight - 13 * 86_400, "the last two weeks")
        } else if says(&["ever"]) {
            (0, "any day")
        } else {
            return Self { zone: Arc::new(zone), now, since: now - 86_400, span: "the last day".into(), hours: None, named: false, every_project: false, newest: false };
        };
        Self { zone: Arc::new(zone), now, since, span: span.into(), hours: None, named: true, every_project: false, newest: false }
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
            let time = asked_time(&store, asked, &cmd.arg);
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
        LookKind::Landed => look_landed(store, lookups, lead_seat, &cmd.arg, time, false),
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
                // A transcript is an agent's words to itself: it is never read out as it stands.
                let plain: Vec<&str> = r
                    .text
                    .lines()
                    .filter(|l| !l.contains(" (transcript): "))
                    .take(3)
                    .map(|l| l.split_once(" Say that first;").map_or(l, |(head, _)| head))
                    .collect();
                clip_chars(&crate::voice_stream::clean_spoken_talk(&plain.join("\n")), 480)
            }
        })
        .collect();
    said.join(" ")
}

/// The newest `keep` rows of a room, newest first, from its end alone: more of it is read only where the first look holds
/// fewer. Never held: a redaction rewrites a room, and a word taken out must be gone from the next look.
pub(crate) fn recent_rows(store: &ChatStore, room: &str, keep: usize) -> Vec<Row> {
    use std::io::{Read, Seek, SeekFrom};
    let read = |tail: u64| -> std::io::Result<(Vec<u8>, bool)> {
        let mut file = fleetd_infra::fs::open_no_follow(&store.room_path(room), std::fs::OpenOptions::new().read(true), true)?;
        let from = file.metadata()?.len().saturating_sub(tail);
        file.seek(SeekFrom::Start(from))?;
        let mut bytes = Vec::new();
        file.take(tail).read_to_end(&mut bytes)?;
        if from > 0 {
            let whole = bytes.iter().position(|b| *b == b'\n').map_or(bytes.len(), |at| at + 1);
            bytes.drain(..whole);
        }
        Ok((bytes, from > 0))
    };
    // fail-open-allow: a room that does not read is not searched; the others are
    let look = |tail: u64| read(tail).map_or((Vec::new(), false), |(bytes, cut)| (parse_rows(&bytes).refs().into_iter().rev().take(keep).cloned().collect(), cut));
    match look(ROOM_FIRST_BYTES) {
        (rows, true) if rows.len() < keep => look(ROOM_TAIL_BYTES).0,
        (rows, _) => rows,
    }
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

/// A look at a project nobody has, by a name that speaks of him or his decisions, asks what waits for him.
pub(crate) fn means_what_waits(store: &ChatStore, lead_seat: &str, cmd: &LookCmd) -> bool {
    const OF_HIM: &[&str] = &["owner", "owners", "owner's", "decide", "decision", "decisions"];
    matches!(cmd.kind, LookKind::Landed | LookKind::Lead | LookKind::Agents)
        && cmd.arg.to_ascii_lowercase().split_whitespace().any(|w| OF_HIM.contains(&w))
        && resolve_project_name(&discover_projects(store, lead_seat), &cmd.arg).is_err()
}

/// Active spoken + raw project names for receiver matching (`classify_pass_policy`).
pub(crate) fn active_project_receivers(store: &ChatStore, default_fleet_demojc: &str) -> Vec<String> {
    let projects = discover_projects(store, default_fleet_demojc);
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
pub(crate) fn active_project_spoken_names(store: &ChatStore, default_fleet_demojc: &str) -> Vec<String> {
    let projects = discover_projects(store, default_fleet_demojc);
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
pub(crate) fn spoken_seat_label(store: &ChatStore, default_fleet_demojc: &str, seat: &str) -> String {
    let seat_trim = seat.trim();
    if seat_trim.is_empty() {
        return "The lead".to_owned();
    }
    if !default_fleet_demojc.is_empty() && seat_trim.eq_ignore_ascii_case(default_fleet_demojc) {
        return "The fleet lead".to_owned();
    }
    let projects = discover_projects(store, default_fleet_demojc);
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

/// The registered projects and their authored leads ([`crate::said::population`]); one retired or on the shelf is
/// left out of what the voice names.
pub(crate) fn discover_projects(store: &ChatStore, default_fleet_demojc: &str) -> BTreeMap<String, ProjectInfo> {
    let mut projects: BTreeMap<String, ProjectInfo> = crate::said::population(store)
        .into_iter()
        .map(|p| {
            let leads = p.lead.ok().flatten().into_iter().collect();
            (p.name.clone(), ProjectInfo { name: p.name, leads, retired: p.retired || p.shelved })
        })
        .collect();

    // The configured fleet lead ensures `fleet` is known, and leads it where no authored team does.
    if !default_fleet_demojc.is_empty() {
        let info = projects
            .entry("fleet".to_owned())
            .or_insert_with(|| ProjectInfo { name: "fleet".to_owned(), ..Default::default() });
        if info.leads.is_empty() {
            info.leads.push(default_fleet_demojc.to_owned());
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
    let mut found = match_project_name(projects, raw);
    let mut said = raw.to_owned();
    if !matches!(found, ProjectMatch::All | ProjectMatch::Found(_)) && without_span(raw) != raw.trim() {
        said = without_span(raw);
        found = match_project_name(projects, &said);
    }
    match found {
        ProjectMatch::All => Ok(None),
        ProjectMatch::Found(id) => Ok(Some(id)),
        other => Err(other.clarification().unwrap_or_else(|| format!("I do not know a project named {said}."))),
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

/// The newest landings of a span whose subjects are read to choose what is told.
const WEIGHED: usize = 1000;

/// What a landing does, to be heard: no lane name, no task number, nothing in brackets.
fn spoken_what(raw: &str) -> String {
    let (mut depth, mut out) = (0_usize, String::new());
    for c in raw.chars() {
        match c {
            '(' | '[' => depth += 1,
            ')' | ']' => depth = depth.saturating_sub(1),
            c if depth == 0 => out.push(c),
            _ => {}
        }
    }
    let words: Vec<&str> = out.split_whitespace().filter(|w| !w.contains("lane/") && !w.starts_with("task/")).collect();
    let all = words.join(" ");
    // Its first sentence; of a long one the part up to a comma, else whole words.
    let first = all.split(". ").next().and_then(|s| s.split("; ").next()).unwrap_or_default();
    let mut said = String::new();
    for word in first.split(' ') {
        if said.len() + word.len() > 90 {
            said.truncate(said.rfind(", ").unwrap_or(said.len()));
            break;
        }
        said.push_str(word);
        said.push(' ');
    }
    said.trim_end_matches([' ', '.', ',', ':', ';']).to_owned()
}

/// The tasks he asked for, each with the gist of what he asked (`.state/his-asks.jsonl`; a later row of an ask wins).
pub(crate) fn his_asked(global: &Path) -> BTreeMap<String, String> {
    // fail-open-allow: with no record of his asks, the priority of a task alone says what is major
    let text = std::fs::read_to_string(global.join(crate::his_asks::FILE)).unwrap_or_default();
    let record = fleetd_infra::ownerwords::record_path(global, None, None);
    let Ok(gone) = fleetd_chat::owner_words_withdrawn(&record) else { return BTreeMap::new() };
    let rows: BTreeMap<String, Value> = text
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter_map(|row| Some((row.get("id")?.as_str()?.to_owned(), row)))
        .collect();
    rows.values()
        .filter(|row| !crate::his_asks::withdrawn_row(row, &gone))
        .filter_map(|row| Some((row.get("task")?.as_str()?.to_owned(), row.get("gist").and_then(Value::as_str).unwrap_or("").to_owned())))
        .collect()
}

/// A lane's name as words: no `lane/`, no numbers.
fn lane_words(branch: &str) -> String {
    let name = branch.rsplit('/').next().unwrap_or(branch);
    let words: Vec<&str> = name.split(['-', '_', '~']).filter(|w| *w != "task" && !w.chars().all(|c| c.is_ascii_digit())).collect();
    words.join(" ")
}

/// The task a lane or a subject names: `task/7`, `task-7`.
fn named_task(text: &str) -> Option<String> {
    ["task/", "task-"].iter().find_map(|head| {
        let number: String = text.split_once(head)?.1.chars().take_while(char::is_ascii_digit).collect();
        (!number.is_empty()).then(|| format!("task/{number}"))
    })
}

/// A thing that landed, to be heard.
struct Thing {
    at: u64,
    project: String,
    what: String,
    /// Whether its task has ended; None with no task.
    ended: Option<bool>,
}

/// What stands before a thing: "Finished: " or "Work went on at: " where a group begins.
fn group_head(before: Option<bool>, ended: Option<bool>) -> &'static str {
    match ended {
        _ if before == ended => "",
        Some(true) => "Finished: ",
        Some(false) => "Work went on at: ",
        None => "",
    }
}

/// A landing that changed only notes, by the paths on its record; where they are none or cut, by its subject.
fn only_notes(paths: &fleetd_land::kinds::Names, subject: &str) -> bool {
    if (1..8).contains(&paths.len()) {
        paths.iter().all(|p| p.ends_with(".md") || p.split('/').any(|d| matches!(d, "docs" | "journal" | "results")))
    } else {
        subject.starts_with("docs")
    }
}

/// Up to three of `lands` (newest first) as what they do: the title of the task a landing names (else what he asked for), else the subject of its commit.
fn things_landed(store: &ChatStore, lookups: &VoiceLookups, projects: &BTreeMap<String, ProjectInfo>, logs: &[String], lands: &[(u64, &str, &std::sync::Arc<fleetd_land::lands::Land>)], newest: bool) -> Vec<Thing> {
    let lands: Vec<_> = lands.iter().filter(|(.., l)| l.out.is_none()).take(WEIGHED).collect();
    let asked: Vec<_> = lands.iter().map(|(_, project, l)| (*project, &***l)).collect();
    let subjects = crate::veto::first_lines(store.fleet_global(), &asked);
    let lands: Vec<_> = lands.into_iter().map(|(at, project, l)| {
        let subject = subjects.get(crate::veto::tip_of(l)).map_or("", String::as_str);
        (at, project, subject, named_task(&l.branch).or_else(|| named_task(subject)), l)
    }).collect();
    let ids: Vec<String> = lands.iter().filter_map(|l| l.3.clone()).collect();
    let tasks = lookups.named.as_ref().and_then(|read| read(&ids).ok()).unwrap_or_default();
    let tasks: BTreeMap<&str, &Value> = tasks.iter().filter_map(|t| Some((t.get("id")?.as_str()?, t))).collect();
    let his = his_asked(store.fleet_global());
    let mut weighed: Vec<(u8, Thing)> = Vec::new();
    for (at, project, subject, id, land) in lands {
        let lower = subject.to_ascii_lowercase();
        if lower.starts_with("take out ") || lower.starts_with("revert") {
            continue;
        }
        let task = id.as_deref().and_then(|id| tasks.get(id).copied());
        let gist = id.as_deref().and_then(|id| his.get(id));
        // A dropped task is neither finished nor work that goes on; notes name no task.
        let row = task.and_then(Value::as_object);
        let done = row.is_some_and(|r| fleetd_tasks::record::state_word(r) == Some("done") || matches!(fleetd_tasks::record::s(r, "status"), "done" | "completed"));
        if (!done && row.is_some_and(fleetd_tasks::record::closed)) || (id.is_some() && only_notes(&land.paths, &lower)) {
            continue;
        }
        let title = task.and_then(|t| t.get("title")?.as_str()).map(spoken_what).filter(|t| !t.is_empty());
        let title = title.or_else(|| gist.map(|g| spoken_what(g)).filter(|g| !g.is_empty()));
        // A merge or a landing's own commit says nothing of what changed: the lane's name does.
        let unsaid = lower.starts_with("merge ") || lower.starts_with("land ");
        let (weight, what) = match title {
            Some(title) => match task.and_then(|t| t.get("priority")?.as_str()) {
                _ if gist.is_some() => (6, title),
                Some("P0") => (5, title),
                Some("P1") => (4, title),
                _ => (3, title),
            },
            None if unsaid => (1, lane_words(&land.branch)),
            None => {
                let clean_up = ["test", "chore", "docs", "refactor", "ci", "build", "style", "ledger"];
                let kind = lower.split(['(', ':', '!']).next().unwrap_or("");
                (u8::from(!clean_up.contains(&kind)), spoken_what(&crate::veto::plain_subject(subject)))
            }
        };
        if !what.is_empty() && !weighed.iter().any(|w| w.1.what == what) {
            let own = task.and_then(|t| t.get("project")?.as_str()).filter(|p| !p.is_empty());
            let own = own.map(|p| logs.iter().find(|log| same_project(projects, p, log)).map_or(p, String::as_str));
            let ended = (weight > 2).then_some(done);
            weighed.push((weight, Thing { at: *at, project: own.unwrap_or(project).to_owned(), what, ended }));
        }
    }
    if newest {
        return weighed.into_iter().map(|w| w.1).max_by_key(|t| t.at).into_iter().collect();
    }
    // Of one group, the major ones first and other projects before a second of one.
    let pick = |mut group: Vec<(u8, Thing)>, room: usize| -> Vec<Thing> {
        let least = match group.iter().map(|w| w.0).max() {
            Some(4..) => 4,
            Some(3) => 3,
            _ => 0,
        };
        group.retain(|w| w.0 >= least);
        group.sort_by_key(|(weight, thing)| std::cmp::Reverse((*weight, thing.at)));
        let mut seen = BTreeSet::new();
        let (mut told, rest): (Vec<_>, Vec<_>) = group.into_iter().partition(|(weight, t)| *weight > 0 && seen.insert(spoken_project_name(&t.project)));
        told.truncate(room);
        told.extend(rest.into_iter().take(room - told.len()));
        told.into_iter().map(|w| w.1).collect()
    };
    let (done, mut open): (Vec<_>, Vec<_>) = weighed.into_iter().partition(|w| w.1.ended == Some(true));
    // With a task to tell, a bare commit is none; with two finished, an open one only if he asked for it.
    if !done.is_empty() || open.iter().any(|w| w.1.ended.is_some()) {
        open.retain(|w| w.1.ended.is_some() && (done.len() < 2 || w.0 == 6));
    }
    let mut told = pick(done, 3 - usize::from(open.iter().any(|w| w.0 == 6)));
    let room = 3 - told.len();
    told.extend(pick(open, room));
    told
}

/// "3 had alpha" said as a sentence or two: the two busiest of more projects, all when he asks for counts.
fn spoken_by_project(by: &[(usize, String)], every: bool) -> String {
    let had: Vec<String> = by.iter().map(|(n, name)| format!("{name} had {n}")).collect();
    match had.as_slice() {
        [] | [_] => String::new(),
        [first, second] => format!(" {} and {second}.", capitalized(first)),
        [first @ .., last] if every => format!(" {} and {last}.", capitalized(&first.join(", "))),
        _ => format!(" The busiest were {} with {} and {} with {}.", by[0].1, by[0].0, by[1].1, by[1].0),
    }
}

fn capitalized(text: &str) -> String {
    let mut said = text.to_owned();
    if let Some(first) = said.get_mut(..1) {
        first.make_ascii_uppercase();
    }
    said
}

/// The answer to "what landed" or a status over a span, said by code: what was done, then how many, with the span he asked about.
pub(crate) fn landed_answer(store: &ChatStore, lookups: &VoiceLookups, lead_seat: &str, asked: &str) -> Option<String> {
    let (ok, text, _) = look_landed(store, lookups, lead_seat, "all", &asked_time(store, asked, asked), true);
    (ok && !text.starts_with(READY)).then_some(text)
}

/// The time of a look-up: a span he named in this sentence wins over one the model wrote.
fn asked_time(store: &ChatStore, asked: &str, written: &str) -> AskedTime {
    let mut time = Some(AskedTime::of(store, asked)).filter(|t| t.named).unwrap_or_else(|| AskedTime::of(store, written));
    let said = format!(" {} ", crate::voice_call::normalize_sentence(asked));
    const LAST: &[&str] = &[" latest ", " newest ", " most recent ", " last thing ", " last one ", " last landing ", " landed last ", " the last to land "];
    time.newest = LAST.iter().any(|w| said.contains(w));
    time.every_project = [" how many ", " count ", " counts ", " numbers ", " each project ", " per project "].iter().any(|w| said.contains(w));
    time
}

/// `spoken`: the answer as he hears it, else the lines the model tells it from.
fn look_landed(store: &ChatStore, lookups: &VoiceLookups, lead_seat: &str, raw_project: &str, time: &AskedTime, spoken: bool) -> (bool, String, String) {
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
    let logs: Vec<String> = all.iter().map(|p| p.name.clone()).collect();
    let filtered: Vec<_> = all
        .into_iter()
        .filter(|p| target.as_deref().is_none_or(|t| same_project(&projects_map, t, &p.name)))
        .collect();
    if filtered.is_empty() {
        // No log is no zero: a project that lands another way has none here.
        let what = target.as_deref().map(spoken_project_name).unwrap_or_else(|| "any project".to_owned());
        return (true, ready_empty(&format!("I have no landing log for {what}, so I cannot say what landed there.")), "lands".into());
    }
    // Who landed how much since then, the busiest first.
    let by_since = |since: u64| -> (usize, Vec<(usize, String)>) {
        let mut by: Vec<(usize, &str)> = filtered
            .iter()
            .map(|p| (p.said.landed.iter().filter(|l| l.at_ms >= since).count(), p.name.as_str()))
            .filter(|(n, _)| *n > 0)
            .collect();
        by.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(b.1)));
        (by.iter().map(|(n, _)| *n).sum(), by.into_iter().map(|(n, name)| (n, spoken_project_name(name))).collect())
    };
    let count_since = |since: u64| -> String {
        let (total, by) = by_since(since);
        if total == 0 {
            return "0".to_owned();
        }
        let each: Vec<String> = by.iter().take(if time.every_project { by.len() } else { 2 }).map(|(n, name)| format!("{name} {n}")).collect();
        format!("{total} ({})", each.join(", "))
    };
    let mut newest: Vec<_> = filtered
        .iter()
        .flat_map(|p| p.said.landed.iter().map(move |l| (l.at_ms, p.name.as_str(), l)))
        .collect();
    newest.sort_by_key(|(at, ..)| std::cmp::Reverse(*at));
    let hours_ago = |hours: u64| now_ms.saturating_sub(hours * 3_600_000);
    // "when": the span as it is said after "landed".
    let (since, when) = match time.hours {
        Some(hours) => (hours_ago(hours.unsigned_abs()), format!("in {}", time.span)),
        // "today", "since 9 PM": of exactly that time. "right now" names none.
        None if time.named && time.span != "the last hours" => {
            let span = match time.span.as_ref() {
                "last night" => "since last night".to_owned(),
                "any day" => "in all".to_owned(),
                span if span.starts_with("the ") => format!("in {span}"),
                span => span.to_owned(),
            };
            (time.since.unsigned_abs() * 1000, span)
        }
        None => (hours_ago(24), "in the last 24 hours".to_owned()),
    };
    let unnamed = time.hours.is_none() && (!time.named || time.span == "the last hours");
    let counts = if unnamed {
        format!("Landed in the last hour: {}; in the last 24 hours: {}", count_since(hours_ago(1)), count_since(since))
    } else {
        format!("Landed {when}: {}", count_since(since))
    };
    // What was done comes before how much, and the voice says them in this order.
    let within = newest.partition_point(|(at, ..)| *at >= since);
    let things = things_landed(store, lookups, &projects_map, &logs, &newest[..within], false);
    // Nothing in the span: the last thing before it, with its day, so that it is not told as news.
    let before = if within == 0 { things_landed(store, lookups, &projects_map, &logs, &newest, false).into_iter().next() } else { None };
    let at_s = |at: u64| i64::try_from(at / 1000).unwrap_or_default();
    let latest = time.newest.then(|| things_landed(store, lookups, &projects_map, &logs, &newest, true).pop()).flatten();
    if let Some(t) = latest {
        let (when, project) = (time.told(at_s(t.at)), spoken_project_name(&t.project));
        let said = format!("The newest landing was on {when}: {}, in {project}.", t.what);
        return (true, if spoken { said } else { format!("{said} Say that one, with its time.\n{counts}") }, "lands".into());
    }
    if spoken {
        let one = |head: &str, t: &Thing| format!("{head}{}, in {}.", capitalized(&t.what), spoken_project_name(&t.project));
        let mut last = None;
        let mut said: Vec<String> = things.iter().map(|t| one(group_head(std::mem::replace(&mut last, t.ended), t.ended), t)).collect();
        let (total, by) = by_since(since);
        said.push(if total == 0 {
            format!("Nothing landed {when}.")
        } else {
            let head = capitalized(&when);
            let last_hour = if unnamed { by_since(hours_ago(1)).0 } else { 0 };
            let recent = if last_hour > 0 { format!(", {last_hour} of them in the last hour") } else { String::new() };
            let plural = if total == 1 { "" } else { "s" };
            format!("{head} {total} thing{plural} landed{recent}.{}", spoken_by_project(&by, time.every_project))
        });
        if let Some(t) = before {
            said.push(format!("The last one before that was on {}. {}", time.told(at_s(t.at)), one(group_head(None, t.ended), &t)));
        }
        return (true, said.join(" "), "lands".into());
    }
    let mut out = Vec::new();
    if !things.is_empty() {
        let mut last = None;
        let each: Vec<String> = things
            .iter()
            .map(|t| format!("{}{} ({})", group_head(std::mem::replace(&mut last, t.ended), t.ended), t.what, spoken_project_name(&t.project)))
            .collect();
        out.push(format!("Landed, the weightiest first, not by time: {}", each.join("; ")));
    }
    out.push(counts);
    if let Some(t) = before {
        out.push(format!("The last before that: {}{}{} ({})", time.before_row(Some(at_s(t.at))), group_head(None, t.ended), t.what, spoken_project_name(&t.project)));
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
    // Whole words, a plural as its singular.
    let words = |text: &str| -> Vec<String> {
        text.split(|c: char| !c.is_ascii_alphanumeric()).filter(|w| w.len() >= 2).map(|w| w.to_ascii_lowercase().trim_end_matches('s').to_owned()).collect()
    };
    let tokens: Vec<String> = raw_words
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|w| w.len() >= 2)
        .map(str::to_ascii_lowercase)
        .filter(|t| !is_stopword(t) && !["a", "an", "in", "is", "of", "on", "to", "task", "tasks"].contains(&t.as_str()))
        .map(|t| t.trim_end_matches('s').to_owned())
        .collect();

    // How well it fits, its line, its title.
    let mut matches: Vec<(usize, String, String)> = Vec::new();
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
        // Of the project he names, or with every word he said somewhere on it.
        let of_project = resolved_proj.as_deref().is_some_and(|rp| proj.eq_ignore_ascii_case(rp));
        let hay = words(&format!("{id} {proj} {owner} {title} {next}"));
        let all_said = if tokens.is_empty() { resolved_proj.is_none() } else { tokens.iter().all(|t| hay.contains(t)) };
        if !of_project && !all_said {
            continue;
        }
        let in_title = words(title);
        let score = 3 * usize::from(of_project) + tokens.iter().filter(|t| in_title.contains(t)).count();
        // An open task stands today however old it is: it carries its day, and no OLD.
        let changed = status_time(r).or_else(|| r.get("ts").and_then(Value::as_str).and_then(parse_ts_epoch).map(|t| t as i64)).map(|at| format!(", last changed {}", time.told(at))).unwrap_or_default();
        let line = format!(
            "{id} [{} {prio} {state} owner={owner}{changed}]: {}",
            spoken_project_name(proj),
            clip_chars(&single_line(title), 120)
        );
        matches.push((score, line, single_line(title).split(' ').take(8).collect::<Vec<_>>().join(" ")));
    }
    matches.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    if matches.is_empty() {
        return (
            true,
            ready_empty(&format!("No open task has all of these words: {raw_words}.")),
            "tasks".into(),
        );
    }
    let total = matches.len();
    let titles: Vec<&str> = matches.iter().take(3).map(|m| m.2.as_str()).filter(|t| !t.is_empty()).collect();
    let more = match total - titles.len() {
        0 => String::new(),
        n => format!(", and {n} more, {total} in all"),
    };
    let mut lines = vec![format!("{}{more}. Say that first; these are the open tasks:", titles.join("; "))];
    for (_, line, _) in matches.into_iter().take(15) {
        lines.push(format!("- {line}"));
    }
    (true, lines.join("\n"), "tasks".into())
}

/// One everyday word that is only a part of a name ("the front", "support", "next") names no agent.
const NAME_PARTS: &[&str] = &["front", "door", "next", "builder", "builders", "control", "mission", "support", "api", "local", "harness", "dev"];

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
    let word = compact_alnum(&crate::voice_stream::strip_spoken_seat_qualifiers(trimmed));
    if NAME_PARTS.contains(&word.as_str()) {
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
    default_fleet_demojc: &str,
    raw_project: &str,
    time: &AskedTime,
) -> (bool, String, String) {
    // First hold the spoken name against active agents' own names, only then against projects.
    let projects = discover_projects(store, default_fleet_demojc);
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
    // Of one project its lead's own sentence comes first, while it is news.
    if let Some(target) = target.as_deref() {
        let rows = crate::said::read(store).map(|said| said.rows).unwrap_or_default();
        if let Some(row) = rows.iter().find(|r| r["old"] == false && r["project"].as_str().is_some_and(|p| same_project(&projects, target, p))) {
            // "by" is who wrote it: a lead before, or an agent allowed to, is not quoted as today's lead.
            let own = row["by"].as_str().zip(row["lead"].as_str()).is_some_and(|(by, lead)| by.eq_ignore_ascii_case(lead));
            let whose = if own { "its lead's own word" } else { "what was last said of it" };
            lines.push(format!("{} Say that first; it is {whose}.", crate::said::spoken(row)));
        }
    }

    // Then the transcript headlines, for the model alone, via console's own statuses reader when bound.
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

/// Whom "is X still working" or "what is X doing" speaks of, a trailing "on COMPUTER" kept; true: only somebody is awake.
fn asked_about(words: &str) -> Option<(String, bool)> {
    let said = crate::voice_call::normalize_sentence(&words.replace('-', " "));
    let said = ["hey ", "and ", "so ", "okay ", "ok "].iter().fold(said.as_str(), |s, head| s.strip_prefix(head).unwrap_or(s));
    let doing = said.strip_prefix("what is ").or_else(|| said.strip_prefix("whats "));
    let mut words: Vec<&str> = doing.or_else(|| said.strip_prefix("is "))?.split(' ').collect();
    let verbs: &[&str] = if doing.is_some() { &["doing"] } else { &["working", "awake", "asleep", "resting", "running", "alive"] };
    let at = words.iter().rposition(|w| verbs.contains(w))?;
    let after: Vec<&str> = words.split_off(at).into_iter().skip(1).filter(|w| !matches!(*w, "right" | "now")).collect();
    let someone = matches!(said.split(' ').find(|w| verbs.contains(w)), Some("awake" | "asleep"));
    words.retain(|w| *w != "still");
    if !(after.is_empty() || after[0] == "on" && after.len() <= 3) { return None; }
    words.extend(&after);
    let first = *words.first()?;
    (!matches!(first, "a" | "an" | "any" | "every" | "each" | "some" | "which" | "you" | "it" | "that" | "this" | "he" | "she" | "they" | "anyone" | "anybody" | "everyone" | "everybody" | "everything" | "something"))
        .then(|| (words.join(" "), someone))
}

/// One true sentence on the agent he asks about, from the Agents page's own rows; no model words it. `None`: his words
/// are not such a question, or name no agent and nothing says they meant one.
pub(crate) fn agent_answer(lookups: &VoiceLookups, words: &str) -> Option<String> {
    let (subject, someone) = asked_about(words)?;
    let agentish = subject.split(' ').any(|w| matches!(w, "agent" | "worker" | "lead" | "seat"));
    let (seen, held_s) = lookups.agents.as_ref()?()?;
    if seen.is_empty() {
        return agentish.then(|| format!("What {subject} is doing is not known: the Agents page could not read the agents."));
    }
    let names: Vec<String> = seen.iter().map(|a| a.seat.clone()).collect();
    let key = compact_alnum(&crate::voice_stream::strip_spoken_seat_qualifiers(&subject));
    // One everyday word that is a part of a name ("the front", "support") names no agent.
    if !agentish && NAME_PARTS.contains(&key.as_str()) {
        return None;
    }
    let mut fit: Vec<&Seen> = seen.iter().filter(|a| compact_alnum(&a.seat) == key).collect();
    if fit.is_empty() {
        let rest: Vec<&str> = subject.split(' ').filter(|w| !matches!(*w, "the" | "a" | "our" | "my" | "agent" | "on" | "of" | "for" | "in" | "project" | "computer" | "lead")).collect();
        let lead = subject.split(' ').any(|w| w == "lead");
        let on_machine = seen.iter().any(|a| rest.iter().any(|w| compact_alnum(&a.machine) == *w));
        if !rest.is_empty() && (agentish || on_machine) {
            fit = seen.iter().filter(|a| {
                let own = format!("{} {} {}", a.seat, a.project, a.machine).to_ascii_lowercase().replace('-', " ");
                (!lead || a.role.eq_ignore_ascii_case("lead")) && rest.iter().all(|w| own.split(' ').any(|o| o == *w))
            }).collect();
        }
    }
    if fit.is_empty() {
        let hit = crate::voice_stream::match_seat_by_sound(&subject, &names);
        fit = seen.iter().filter(|a| hit.as_ref() == Some(&a.seat)).collect();
    }
    // A name heard a little wrong ("harbor qn2" for harbor-qwen-2): the nearest one, and what was heard is said with it. The model would guess.
    let part_of_a_name = subject.split(' ').any(|w| w.len() > 3 && !NAME_PARTS.contains(&w) && seen.iter().any(|a| format!("{}-{}", a.seat, a.project).split('-').any(|p| p.eq_ignore_ascii_case(w))));
    let mut heard = String::new();
    let called = subject.trim_start_matches("the ").trim_end_matches(" agent");
    if fit.is_empty() && (agentish || someone || part_of_a_name) {
        let far = |a: &Seen| crate::voice_stream::levenshtein(&compact_alnum(&a.seat), &key);
        if let Some(least) = seen.iter().filter(|a| far(a) * 3 <= a.seat.len()).map(far).min() {
            fit = seen.iter().filter(|a| far(a) == least).collect();
            heard = format!("I heard {called}. ");
        }
    }
    let spoken = |name: &str| name.replace('-', " ");
    let state = |a: &Seen| match a.word.as_str() {
        "Not read" => "was not read, so its state is not known".to_owned(),
        fleetd_seats::state::ELSEWHERE => format!("runs on {}, so its state is not known from here", if a.machine.is_empty() { "another computer" } else { &a.machine }),
        word => format!("is {}", word.to_lowercase()),
    };
    let sentence = match fit.as_slice() {
        // "the lead" alone is the model's to place: it knows whose lead is meant.
        [] if (agentish || someone) && !matches!(subject.as_str(), "the lead" | "lead" | "the agent") => format!("I know no agent called {called}."),
        [] => return None,
        [one] => {
            let mut head = format!("{} {}", spoken(&one.seat), state(one));
            if let Some(first) = head.get_mut(..1) {
                first.make_ascii_uppercase();
            }
            format!("{head}; {}.", last_said(lookups, one, 40usize.saturating_sub(head.split(' ').count())))
        }
        many => {
            let named: Vec<String> = many.iter().take(3).map(|a| format!("{} {}", spoken(&a.seat), state(a))).collect();
            let (last, first) = named.split_last()?;
            let more = match many.len() - named.len() { 0 => String::new(), n => format!(", with {n} more") };
            let count = if many.len() == 2 { "Two".to_owned() } else { many.len().to_string() };
            format!("{count} agents fit: {}, and {last}{more}.", first.join(", "))
        }
    };
    // A read this old is no answer about now unless its age is said.
    Some(if held_s < 120 { heard + &sentence } else { format!("{heard}As it stood {}: {sentence}", ago(held_s)) })
}

fn ago(s: u64) -> String {
    if s < 60 { return "just now".to_owned(); }
    let (n, unit) = match s { 0..=3599 => (s / 60, "minute"), 3600..=86_399 => (s / 3600, "hour"), _ => (s / 86_400, "day") };
    format!("{n} {unit}{} ago", if n == 1 { "" } else { "s" })
}

fn last_said(lookups: &VoiceLookups, agent: &Seen, room: usize) -> String {
    let asked = [(agent.seat.as_str(), agent.program.as_str(), agent.face.as_str())];
    let said = lookups.statuses.as_ref().and_then(|read| read(&asked).into_iter().next()).unwrap_or_default();
    let words = said["status"].as_str().map(str::to_owned).or_else(|| crate::chat::answer_line(&serde_json::json!({"said": said})).map(|(line, _)| line));
    let Some(words) = words else { return agent.turn_s.map_or_else(|| "what it said last was not read".to_owned(), |s| format!("its last turn was {}", ago(s))) };
    let when = said["at"].as_f64().map(|at| format!(", {}", ago((now_epoch_s() - at).max(0.0) as u64)));
    let words: Vec<&str> = words.split_whitespace().collect();
    let cut = words.len().min(room.saturating_sub(7));
    let words = words[..cut].join(" ");
    format!("it last said{}: {}", when.unwrap_or_else(|| " at a time not read".to_owned()), words.trim_end_matches(['.', '!', '?', ',', ';', ':']))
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

/// For each of `names`, whether `text` names it; a word two of them share names neither.
pub(crate) fn named_in_text(names: &[&str], text: &str) -> Vec<bool> {
    let norm = crate::voice_call::normalize_sentence(text);
    let words: Vec<&str> = norm.split_whitespace().collect();
    // A name of several words is one key: "local ai" is `localai`.
    let said: std::collections::HashSet<String> = (1..=3).flat_map(|n| words.windows(n).map(|run| run.concat())).collect();
    let keys: Vec<Vec<String>> = names.iter().map(|name| project_match_keys(name)).collect();
    let own = |i: usize, key: &String| {
        *key == compact_alnum(&spoken_project_name(names[i])) || *key == compact_alnum(names[i]) || keys.iter().filter(|k| k.contains(key)).count() == 1
    };
    (0..names.len()).map(|i| keys[i].iter().any(|key| said.contains(key) && own(i, key))).collect()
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
    let end = s.floor_char_boundary(max_bytes.saturating_sub(3));
    format!("{}...", &s[..end])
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
                    "old-app": {"name": "old-app", "status": "active"},
                    "mill": {"name": "mill", "status": "shelf"}
                }
            })
            .to_string(),
        )
        .unwrap();
        let team = json!({"v": 1, "members": [{"seat": "mill-lead", "family": "claude", "role": "lead"}]});
        std::fs::write(global.join("registry-authored.json"), json!({"projects": {"mill": {"team": team}}}).to_string()).unwrap();
        std::fs::create_dir_all(global.join("seats")).unwrap();
        for project in ["project-a-platform", "project-b-inc", "project-b-support"] {
            std::fs::write(global.join(format!("seats/{project}-builder.json")), json!({"seat": format!("{project}-builder"), "project": project}).to_string()).unwrap();
        }
        let store = ChatStore::new(&chat_dir, &global);
        let projects = discover_projects(&store, "lead-seat");
        assert_eq!(resolve_project_name(&projects, "ProjectA").unwrap().as_deref(), Some("project-a-platform"));
        assert_eq!(resolve_project_name(&projects, "project-b").unwrap().as_deref(), Some("project-b-inc"));
        assert!(resolve_project_name(&projects, "old-app").is_err(), "a project with no lead and no seat is on the shelf, whatever the scan says");
        assert_eq!(resolve_project_name(&projects, "mill").unwrap().as_deref(), Some("mill"), "a lead keeps it open, whatever the scan says");
        let _ = std::fs::remove_dir_all(&root);

        // One population for every surface: another state root, a launch tree that stood still, a renamed
        // project and a lead the authored layer changed.
        let root = root.with_extension("one");
        let global = root.join("_global");
        let state = root.join("other-state");
        std::fs::create_dir_all(&global).unwrap();
        let rec = |name: &str| json!({"name": name, "path": root.join(name)});
        std::fs::write(global.join("registry.json"), json!({"projects": {"alpha": rec("alpha"), "new-name": rec("new-name"), "worked": rec("worked"), "gone": rec("gone")}}).to_string()).unwrap();
        let led = |seat: &str| json!({"team": {"v": 1, "members": [{"seat": seat, "family": "claude", "role": "lead"}]}});
        let mut gone = led("gone-lead");
        gone["retired"] = json!(true);
        std::fs::write(global.join("registry-authored.json"), json!({"projects": {"alpha": led("new-lead"), "new-name": led("name-lead"), "gone": gone}}).to_string()).unwrap();
        for (tree, seat, project) in [(&global, "old-lead", "old-name"), (&state, "old-lead", "alpha"), (&state, "builder", "worked")] {
            std::fs::create_dir_all(tree.join("seats")).unwrap();
            let role = if seat == "old-lead" { "lead" } else { "builder" };
            std::fs::write(tree.join(format!("seats/{seat}.json")), json!({"seat": seat, "project": project, "role": role}).to_string()).unwrap();
        }
        let voice = discover_projects(&ChatStore::new(root.join("chat"), &state).with_settings_root(&global), "");
        let active: Vec<&str> = voice.values().filter(|p| !p.retired).map(|p| p.name.as_str()).collect();
        let settings = crate::ConsoleSettings::default();
        let console = crate::BackingStore::new(&state, crate::ReadLimits::from_settings(&settings)).with_global_root(&global);
        let rows: Vec<Value> = ["alpha", "new-name", "worked", "gone"].iter().map(|n| { let mut r = rec(n); r["project"] = json!(n); r }).collect();
        let home = crate::projects::home_counts(&console, &json!({"rows": rows}));
        let auth = fleetd_store::registry_read::read_layer(&global.join("registry-authored.json")).unwrap();
        let reg = fleetd_store::registry_read::merge(&fleetd_store::registry_read::read_layer(&global.join("registry.json")).unwrap(), &auth).unwrap();
        let said = crate::said::list(&reg, &auth, &state, &global, 24.0).unwrap();
        assert_eq!(home["total"], 3, "{home}");
        assert_eq!(active, ["alpha", "new-name", "worked"], "voice lookups name the population Home counts");
        assert_eq!(said.leadless, ["worked"], "the lead words ask the same seats");
        assert_eq!(voice["alpha"].leads, ["new-lead"], "the authored team says who leads");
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

    // danger: reached-people: the counts of a day were told to him as those of the twelve hours he asked about
    #[test]
    fn a_count_carries_the_hours_he_asked_for() {
        let root = std::env::temp_dir().join(format!("voice-look-hours-{}-{}", std::process::id(), now_epoch_ms()));
        std::fs::create_dir_all(root.join("land")).unwrap();
        let rows: String = [2, 13, 30].iter().enumerate().map(|(seq, hours)| {
            let landed = json!({"change": format!("lane/{seq}"), "author": "seat-a", "place": {"commit": "a".repeat(40), "tree": "d".repeat(40), "parent": "e".repeat(40)},
                "touched": {"paths": [], "parts": [], "dangers": []}, "asked_at_ms": 1});
            format!("{}\n", json!({"seq": seq + 1, "at_ms": now_epoch_ms() - hours * 3_600_000, "event": {"landed": landed}}))
        }).collect();
        std::fs::write(root.join("land/alpha.jsonl"), rows).unwrap();
        let store = ChatStore::new(root.join("chat"), &root);
        let counts = |asked: &str| look_landed(&store, &VoiceLookups::default(), "", "all", &AskedTime::of(&store, asked), false).1;
        for (asked, said) in [("over the last twelve hours", "12 hours: 1 ("), ("the past 48 hours", "48 hours: 3 ("), ("the last forty-eight hours", "48 hours: 3 ("), ("in half a day", "12 hours: 1 ("), ("what landed", "24 hours: 2 (")] {
            let text = counts(asked);
            assert!(text.contains(&format!("in the last {said}")), "{asked}: {text}");
        }
        assert!(!counts("over the last twelve hours").contains("24 hours"));
        for (asked, arg, said) in [("and then", "all 12h", "Landed in the last 12 hours: 1 ("), ("and today", "all 48h", "Landed today: "), ("in the last 48h", "12h", "Landed in the last 48 hours: 3 (")] {
            let got = run_lookups_parallel(&store, &VoiceLookups::default(), "", &[LookCmd { kind: LookKind::Landed, arg: arg.into() }], asked);
            assert!(got[0].ok && got[0].text.lines().any(|l| l.starts_with(said)), "{asked} / {arg}: {}", got[0].text);
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    // danger: reached-people: a report over half a day opened with counts and lane names, and no word of what was done
    #[test]
    fn a_report_tells_what_landed_before_it_counts_and_names_no_lane() {
        let root = std::env::temp_dir().join(format!("voice-look-things-{}-{}", std::process::id(), now_epoch_ms()));
        let subjects = [
            ("alpha", vec![("lane/task-7-kettle", "fix: k (task/7)"), ("lane/teapot", "feat(tea): the teapot pours without dripping"), ("lane/sweep", "chore: sweep the shed"), ("lane/task-8-door", "fix: d (task/8)"), ("lane/task-9-log", "docs: j (task/9)")]),
            ("beta", vec![("lane/gate", "fix(gate): the garden gate shuts by itself"), ("lane/gone", "take out lane/gate: seat-b said so")]),
            ("gamma", vec![("lane/brush", "docs: a note on brushes"), ("lane/rake", "feat: the rake stays sharp|Merge branch 'main' into lane/rake"), ("lane/old-mill", "land lane/old-mill")]),
        ];
        for (project, lands) in &subjects {
            let repo = root.join("land").join(project);
            std::fs::create_dir_all(&repo).unwrap();
            let git = |args: &[&str]| {
                let out = std::process::Command::new("git").arg("-C").arg(&repo).args(["-c", "user.name=t", "-c", "user.email=t@t"]).args(args).env("GIT_CONFIG_GLOBAL", "/dev/null").output().unwrap();
                assert!(out.status.success(), "git {args:?}");
                String::from_utf8(out.stdout).unwrap().trim().to_owned()
            };
            git(&["init", "-q"]);
            let rows: String = lands.iter().enumerate().map(|(seq, (change, subject))| {
                subject.split('|').for_each(|s| drop(git(&["commit", "-q", "--allow-empty", "-m", s])));
                let landed = json!({"change": change, "author": "seat-a", "place": {"commit": git(&["rev-parse", "HEAD"]), "tree": "d".repeat(40), "parent": "e".repeat(40)},
                    "touched": {"paths": [], "parts": [], "dangers": []}, "asked_at_ms": 1});
                format!("{}\n", json!({"seq": seq + 1, "at_ms": now_epoch_ms() - (100 - seq as u64) * 60_000, "event": {"landed": landed}}))
            }).collect();
            std::fs::write(root.join(format!("land/{project}.jsonl")), rows).unwrap();
        }
        // The project its agents belong to is said by the name it lands under: they have one lead.
        let led = json!({"team": {"v": 1, "members": [{"role": "lead", "seat": "seat-l", "family": "claude"}]}});
        std::fs::write(root.join("registry.json"), json!({"projects": {"zeta-hands": {}, "gamma": {}}}).to_string()).unwrap();
        std::fs::write(root.join("registry-authored.json"), json!({"projects": {"zeta-hands": led, "gamma": led}}).to_string()).unwrap();
        let store = ChatStore::new(root.join("chat"), &root);
        let lookups = VoiceLookups {
            named: Some(Arc::new(|_| Ok(vec![
                json!({"id": "task/7", "state": "open", "priority": "P0", "title": "The kettle stops itself (seen twice)"}),
                json!({"id": "task/8", "state": "done", "priority": "P1", "project": "zeta-hands", "title": "The door latches"}),
                json!({"id": "task/9", "state": "done", "priority": "P0", "title": "The journal is written"}),
            ]))),
            ..VoiceLookups::default()
        };
        let ask = |asked: &str| run_lookups_parallel(&store, &lookups, "", &[LookCmd { kind: LookKind::Landed, arg: "all".into() }], asked)[0].text.clone();
        let text = ask("a status of all projects over the last twelve hours");
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines, [
            // Changes with no task are only counted beside a task. Ended first, in its task's project; an open task is work that goes on; notes name no task.
            "Landed, the weightiest first, not by time: Finished: The door latches (gamma); Work went on at: The kettle stops itself (alpha)",
            "Landed in the last 12 hours: 10 (alpha 5, gamma 3)",
        ]);
        let newest = || run_lookups_parallel(&store, &lookups, "", &[LookCmd { kind: LookKind::Landed, arg: "gamma".into() }], "what is the last thing that landed in gamma?")[0].text.clone();
        let (by_name, _) = (newest(), std::fs::write(root.join("land/gamma.jsonl"), std::fs::read_to_string(root.join("land/gamma.jsonl")).unwrap().lines().take(2).map(|l| format!("{l}\n")).collect::<String>()).unwrap());
        assert!(by_name.contains("old mill"), "a landing by a landing's own commit is its lane: {by_name}");
        let by_subject = newest();
        assert!(by_subject.contains("the rake stays sharp"), "a lane that ends in a merge of main is its own newest work: {by_subject}");
        let _ = std::fs::remove_dir_all(&root);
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
            named: None,
            statuses: None,
            agents: None,
            replaced_alive: None,
        };
        let cmds = [LookCmd { kind: LookKind::Tasks, arg: "lander".into() }];
        let got = run_lookups_within(&store, &lookups, "", &cmds, "", Duration::from_millis(50));
        assert!(!got[0].ok && told_plainly(&got) == "I could not read the tasks just now.", "{got:?}");
        let found = LookResult { what: "lead".into(), ms: 0, ok: true, source: "lead".into(), text: "today harbor lead x (transcript): ZEBRA\ntoday harbor in #alpha: the pier is open".into() };
        assert_eq!(told_plainly(&[found]), "today harbor in #alpha: the pier is open");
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
            named: None,
            statuses: None,
            agents: None,
            replaced_alive: None,
        };
        let (ok1, text1, _) = look_tasks(&store, &lookups, "lander", &AskedTime::of(&store, ""));
        assert!(ok1 && text1.contains("task/101") && text1.contains("lander"), "{text1}");
        let (ok2, text2, _) = look_tasks(&store, &lookups, "project-a-platform", &AskedTime::of(&store, ""));
        assert!(ok2 && text2.contains("pa/42") && text2.contains("invite mail"), "{text2}");
        let (ok_open, text_open, _) = look_tasks(&store, &lookups, "what tasks are open?", &AskedTime::of(&store, ""));
        assert!(ok_open && text_open.contains("task/101") && text_open.contains("pa/42"), "trailing punctuation must not leak a stopword as a required token: {text_open}");

        let failing = VoiceLookups {
            tasks: Some(Arc::new(|| Err("task store unavailable".into()))),
            named: None,
            statuses: None,
            agents: None,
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
