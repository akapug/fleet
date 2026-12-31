//! Every look-up is read-only, bounded to <= 8 s and <= 6 KB, runs in parallel for multi-look turns,
//! prefers in-process console readers, and never invokes a shell or passes user words as CLI flags.
//! Failed or empty look-ups return an explicit anti-hallucination ready sentence (Contract §0e #1).

use crate::backing::whole_tail_lines;
use crate::pages_people_trace::Seen;
use super::asked_time::{asked_time, now_epoch_s, row_time, status_time, AskedTime, TIME_WORDS};
use super::landed::look_landed;
use super::names::compact_alnum;
use super::parser::{LookCmd, LookKind};
use super::projects::{discover_projects, is_project_name, resolve_project_name, same_project, spoken_project_name, ProjectInfo};
use super::text::{clip_bytes, clip_chars, read_json_bounded, single_line};
use fleetd_chat::render::{truthy, Row};
use fleetd_chat::rows::parse as parse_rows;
use fleetd_chat::store::ChatStore;
use fleetd_infra::time::parse_ts_epoch;
use serde_json::Value;
use std::collections::BTreeSet;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Per-lookup wall-clock cap (Contract §3: 8 s at most each).
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(8);
/// Per-lookup text cap (Contract §3: 6 KB at most each).
const LOOKUP_MAX_BYTES: usize = 6 * 1024;
/// How much of a room's end a look-up reads: the busiest room is 35 MB, and there are hundreds.
const ROOM_TAIL_BYTES: u64 = 256 * 1024;
const ROOM_FIRST_BYTES: u64 = 32 * 1024;
/// What a look-up with nothing to tell begins with. It is for the model and never spoken.
pub(crate) const READY: &str = "Answer with this and nothing from memory: ";

/// Callback signature for reading transcript ACL status lines for a slice of `(seat, program, face)`.
pub type StatusReader = Arc<dyn Fn(&[(&str, &str, &str)]) -> Vec<Value> + Send + Sync>;
type ComputersReader = Arc<dyn Fn() -> Value + Send + Sync>;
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
    /// The Machines page's own document, from its held read; `Null` inside when it could not be read.
    pub(crate) computers: Option<ComputersReader>,
    /// Runs the fixed commands of a `@find`; `None` runs them on this machine.
    pub commands: Option<crate::voice::find::CommandReader>,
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
                    LookKind::Computers => "the computers",
                    LookKind::Find => "that",
                }),
                source: "lookup".into(),
            })
        })
        .collect()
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
        LookKind::Computers => look_computers(lookups, &cmd.arg),
        // It has its own time and its own model: `look_rounds::find_out` runs it.
        LookKind::Find => (false, ready_failure("that"), "find".into()),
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

pub(crate) fn ready_empty(msg: &str) -> String {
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
                clip_chars(&crate::voice::her_words::clean_spoken_talk(&plain.join("\n")), 480)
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
        // A mid-file tail's torn first line goes by the one shared rule.
        let torn = bytes.len() - whole_tail_lines(&bytes, from > 0).len();
        bytes.drain(..torn);
        Ok((bytes, from > 0))
    };
    // fail-open-allow: a room that does not read is not searched; the others are
    let look = |tail: u64| read(tail).map_or((Vec::new(), false), |(bytes, cut)| (parse_rows(&bytes).refs().into_iter().rev().take(keep).cloned().collect(), cut));
    match look(ROOM_FIRST_BYTES) {
        (rows, true) if rows.len() < keep => look(ROOM_TAIL_BYTES).0,
        (rows, _) => rows,
    }
}

pub(crate) fn look_tasks(store: &ChatStore, lookups: &VoiceLookups, raw_words: &str, time: &AskedTime) -> (bool, String, String) {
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
    let word = compact_alnum(&crate::voice::names::strip_spoken_seat_qualifiers(trimmed));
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
    if let Some(hit) = crate::voice::names::match_seat_by_sound(trimmed, &seats) {
        return Some(hit);
    }
    // If multiple seats share the prefix (e.g. `harbor-claude` lead + `harbor-neon` worker) and the
    // owner asked for "... lead", prefer a unique lead seat matching that name.
    if lower.ends_with(" lead") && !lead_seats.is_empty() {
        if let Some(hit) = crate::voice::names::match_seat_by_sound(trimmed, &lead_seats) {
            return Some(hit);
        }
    }
    None
}

fn look_lead(
    store: &ChatStore,
    lookups: &VoiceLookups,
    default_fleet_demomc: &str,
    raw_project: &str,
    time: &AskedTime,
) -> (bool, String, String) {
    // First hold the spoken name against active agents' own names, only then against projects.
    let projects = discover_projects(store, default_fleet_demomc);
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
    let tokens = topic_words(raw_words);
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

pub(crate) fn look_agents(store: &ChatStore, lookups: &VoiceLookups, lead_seat: &str, raw_project: &str, time: &AskedTime) -> (bool, String, String) {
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

fn look_computers(lookups: &VoiceLookups, asked: &str) -> (bool, String, String) {
    let doc = lookups.computers.as_ref().map_or(Value::Null, |read| read());
    let (ok, text) = computers_said(&doc, asked, now_epoch_s());
    (ok, text, "computers".into())
}

/// Search gets the same reading as speech, plus every name, from a single snapshot.
pub(crate) fn computer_search(lookups: &VoiceLookups, asked: &str) -> Option<String> {
    let doc = lookups.computers.as_ref()?();
    let now = now_epoch_s();
    let (ok, mut text) = computers_said(&doc, asked, now);
    if !ok || text.starts_with(READY) {
        return None;
    }
    for row in doc["nodes"].as_array()? {
        text.push_str(&format!("\n{}: {}.", computer_name(row), computer_state(row, &doc, now)));
    }
    Some(text)
}

/// A plain question on the computers, or on one by its name alone: the code answers it. The model knows no computer by
/// name, and reads "is one very busy" as a question on the projects.
pub(crate) fn computer_answer(lookups: &VoiceLookups, words: &str) -> Option<String> {
    let said = crate::voice::text::normalize_sentence(&words.replace('-', " "));
    let said = ["hey ", "and ", "so ", "okay ", "ok "].iter().fold(said.as_str(), |s, head| s.strip_prefix(head).unwrap_or(s));
    if asks_of_the_computers(said) {
        let sleep = said.split_whitespace().any(|w| matches!(w, "asleep" | "sleeping"));
        return Some(said_aloud(&lookups.computers.as_ref()?(), if sleep { "sleeping" } else { "all" }));
    }
    let rest = ["how is ", "how s ", "hows "].iter().find_map(|head| said.strip_prefix(head))?;
    let mut words: Vec<&str> = rest.split(' ').collect();
    while words.last().is_some_and(|w| matches!(*w, "doing" | "today" | "right" | "now")) {
        words.pop();
    }
    let subject = words.join(" ");
    let subject = subject.strip_prefix("the ").unwrap_or(&subject);
    let doc = lookups.computers.as_ref()?();
    let spoken = |n: &str| crate::voice::text::normalize_sentence(&n.replace('-', " "));
    let name = doc["nodes"].as_array()?.iter().flat_map(|row| [row["host"].as_str(), row["also"].as_str()]).flatten().filter(|n| *n != "local").map(spoken).find(|n| {
        // Its name alone, or with what it is before or after it: "the box-a computer".
        ["", "computer ", "box ", "machine ", "server "].iter().any(|noun| subject.strip_prefix(noun) == Some(n.as_str()))
            || [" computer", " box", " machine", " server"].iter().any(|noun| subject.strip_suffix(noun) == Some(n.as_str()))
    })?;
    Some(said_aloud(&doc, &name))
}

/// [`computers_said`] for his ear: without the words that tell the model how to use a reading that told nothing.
fn said_aloud(doc: &Value, asked: &str) -> String {
    computers_said(doc, asked, now_epoch_s()).1.trim_start_matches(READY).trim_start().to_owned()
}

/// The computers all together are named, something is asked, and every other word is a plain one; a thing, a name or
/// an order leaves it to the model.
fn asks_of_the_computers(said: &str) -> bool {
    const NAMED: &str = "computers boxes machines servers nodes";
    const ONE: &str = "computer box machine server node";
    const PLAIN: &str = "a an the of on is are how what which about and or so all any one them our my your there anything doing going running \
        very too busy busiest up down off awake asleep sleeping home well alright status right now today tonight this morning please can could you tell me give";
    let words: Vec<&str> = said.split_whitespace().collect();
    let is = |list: &str, word: &str| list.split_whitespace().any(|w| w == word);
    // Said as a question: "the server is down" is news of a fault, and goes on to the model.
    // One of them unnamed is a question on all: "which node is asleep".
    let unnamed = words.iter().any(|w| is("which any", w));
    let named = |w: &str| is(NAMED, w) || unnamed && is(ONE, w);
    words.first().is_some_and(|w| is("how hows is are any what which can could tell give", w))
        && words.iter().any(|w| named(w))
        && words.iter().all(|w| named(w) || is(PLAIN, w) || w.ends_with("lab"))
}

fn computer_name(row: &Value) -> String {
    match row["also"].as_str().filter(|n| !n.is_empty()).or_else(|| row["host"].as_str()) {
        Some("local" | "") | None => "this computer".to_owned(),
        Some(name) => name.to_owned(),
    }
}

/// Fab omits probes for down and sleeping boxes. A live UP reading, unlike a hold,
/// needs a dated probe as well as a current document.
fn computer_state(row: &Value, doc: &Value, now: f64) -> &'static str {
    use crate::node_history::STALE_S;
    let Some(at) = doc["at"].as_f64() else { return "unknown" };
    if now - at > STALE_S {
        return "old";
    }
    if let Some(change) = crate::nodes_page::held_power(row) {
        return change;
    }
    let stale = row["probe"]["stale_s"].as_f64();
    match row["state"].as_str() {
        Some("MAINT") => "in maintenance",
        Some("VISITED") => "only visited",
        _ if stale.is_some_and(|s| s + (now - at).max(0.0) > STALE_S) => "old",
        Some("UP") if stale.is_some_and(|s| s >= 0.0) => "up",
        Some("DOWN") => "down",
        Some("SLEEPING") => "asleep",
        _ => "unknown",
    }
}

/// At most three sentences on the computers in the Machines page's document, or on the one `asked` names. A reading
/// older than the page calls current is said with its age. Only a reading that told nothing begins with [`READY`].
fn computers_said(doc: &Value, asked: &str, now: f64) -> (bool, String) {
    use crate::node_history::STALE_S;
    if doc["off"].as_str().is_some_and(|off| !off.is_empty()) {
        return (true, ready_empty("Fleet reads no build computers here."));
    }
    let rows = doc["nodes"].as_array().map_or(&[][..], Vec::as_slice);
    if rows.is_empty() {
        return (false, ready_failure("the computers"));
    }
    let name = computer_name;
    let state = |row: &Value| computer_state(row, doc, now);
    let age = |s: f64| ago(s.max(0.0) as u64);
    let load = |row: &Value| {
        let load = row["probe"]["load"].as_f64().or_else(|| row["probe"]["load"].as_str()?.parse().ok())?;
        let threads = row["online_cpus"].as_f64().or_else(|| row["threads"].as_f64()).filter(|n| *n > 0.0)?;
        Some((load / threads * 100.0).round())
    };
    // Memory, then graphics card memory, nine tenths taken or more.
    let full = |row: &Value| {
        let memory = row["ram"]["free_gb"].as_f64().zip(row["ram"]["total_gb"].as_f64()).is_some_and(|(free, total)| free < total / 10.0);
        let card = row["gpu_cards"].as_array().into_iter().flatten().any(|c| c["mem_used_mb"].as_f64().zip(c["mem_total_mb"].as_f64()).is_some_and(|(used, total)| total > 0.0 && used >= total * 0.9));
        [memory.then_some("memory"), card.then_some("graphics card")].into_iter().flatten().collect::<Vec<_>>()
    };
    let head = match doc["at"].as_f64() {
        Some(at) if now - at <= STALE_S => String::new(),
        Some(at) => format!("This is an old reading, from {}: ", age(now - at)),
        None => "How old this reading is was not read: ".to_owned(),
    };
    // Memory and cards come from another read, with its own time.
    let vitals = doc["vitals_at"].as_f64().map(|at| now - at);
    let said = crate::voice::text::normalize_sentence(&asked.replace('-', " "));
    if said == "sleeping" {
        let mut changes = Vec::new();
        for row in rows {
            let status = state(row);
            if matches!(status, "asleep" | crate::nodes_page::PUTTING_TO_SLEEP) {
                changes.push(format!("{} is {status}.", name(row)));
            }
        }
        if changes.is_empty() {
            changes.push("I have no current reading showing a computer asleep or being put to sleep.".to_owned());
        }
        return (true, head + &changes.join(" "));
    }
    let named = rows.iter().find(|row| {
        [row["host"].as_str(), row["also"].as_str()].into_iter().flatten().filter(|n| *n != "local").any(|n| {
            format!(" {said} ").contains(&format!(" {} ", crate::voice::text::normalize_sentence(&n.replace('-', " "))))
        })
    });
    let mut out = Vec::new();
    if let Some(row) = named {
        let who = name(row);
        out.push(match state(row) {
            "old" => format!("{who} has only an old reading."),
            "unknown" => format!("The current state of {who} is unknown."),
            "up" => match load(row) {
                Some(p) => format!("{who} is up, at {p} percent processor load."),
                None => format!("{who} is up, and its load was not read."),
            },
            status => format!("{who} is {status}."),
        });
        if state(row) == "up" {
            match (vitals, full(row)) {
                (None, _) => out.push("Its memory and graphics card were not read.".to_owned()),
                (Some(s), _) if s > STALE_S => out.push(format!("Its memory and graphics card were last read {}.", age(s))),
                (_, full) if !full.is_empty() => out.push(format!("Its {} is nearly full.", full.join(" and "))),
                _ => {}
            }
        }
    } else {
        let states: Vec<_> = rows.iter().map(|row| (row, state(row))).collect();
        let names = |status: &str| {
            let all: Vec<String> = states.iter().filter(|(_, s)| *s == status).map(|(row, _)| name(row)).collect();
            let shown = all.iter().take(3).cloned().collect::<Vec<_>>().join(" and ");
            let more = if all.len() > 3 { format!(" and {} more", all.len() - 3) } else { String::new() };
            (all.len(), shown + &more)
        };
        let current = || states.iter().filter_map(|&(row, s)| (s == "up").then_some(row));
        let up = current().count();
        let mut first = match up { 0 => "No computer is confirmed up".to_owned(), 1 => "One computer is up".to_owned(), n => format!("{n} computers are up") };
        for (status, one, many) in [
            ("down", "is down", "are down"),
            ("in maintenance", "is in maintenance", "are in maintenance"),
            ("asleep", "is asleep", "are asleep"),
            ("only visited", "is only visited", "are only visited"),
            ("unknown", "has an unknown state", "have unknown states"),
            ("old", "has only an old reading", "have only old readings"),
        ] {
            let (n, who) = names(status);
            if n > 0 {
                first.push_str(&format!(", {who} {}", if n == 1 { one } else { many }));
            }
        }
        for &(row, change) in &states {
            if crate::nodes_page::held_power(row) == Some(change) {
                first.push_str(&format!(", {} is {change}", name(row)));
            }
        }
        out.push(first + ".");
        match current().filter_map(|r| load(r).map(|p| (p, r))).max_by(|a, b| a.0.total_cmp(&b.0)) {
            Some((p, row)) => out.push(format!("The busiest is {}, at {p} percent processor load.", name(row))),
            None if up > 0 => out.push("How busy they are was not read.".to_owned()),
            None => {}
        }
        // Not the cards here: one that serves a model is always full.
        let tight: Vec<String> = current().filter(|r| full(r).contains(&"memory")).map(|r| format!("the memory of {}", name(r))).take(3).collect();
        match vitals {
            None => out.push("Memory was not read.".to_owned()),
            Some(s) if s > STALE_S => out.push(format!("Memory was last read {}.", age(s))),
            _ if !tight.is_empty() => out.push(format!("Nearly full: {}.", tight.join(" and "))),
            _ => {}
        }
    }
    (true, head + &out.join(" "))
}

/// Whom "is X still working" or "what is X doing" speaks of, a trailing "on COMPUTER" kept; true: only somebody is awake.
fn asked_about(words: &str) -> Option<(String, bool)> {
    let said = crate::voice::text::normalize_sentence(&words.replace('-', " "));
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
    let key = compact_alnum(&crate::voice::names::strip_spoken_seat_qualifiers(&subject));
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
        let hit = crate::voice::names::match_seat_by_sound(&subject, &names);
        fit = seen.iter().filter(|a| hit.as_ref() == Some(&a.seat)).collect();
    }
    // A name heard a little wrong ("harbor qn2" for harbor-qwen-2): the nearest one, and what was heard is said with it. The model would guess.
    let part_of_a_name = subject.split(' ').any(|w| w.len() > 3 && !NAME_PARTS.contains(&w) && seen.iter().any(|a| format!("{}-{}", a.seat, a.project).split('-').any(|p| p.eq_ignore_ascii_case(w))));
    let mut heard = String::new();
    let called = subject.trim_start_matches("the ").trim_end_matches(" agent");
    if fit.is_empty() && (agentish || someone || part_of_a_name) {
        let far = |a: &Seen| crate::voice::names::levenshtein(&compact_alnum(&a.seat), &key);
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

/// The words that name what is searched for, in lower case, a plural by its one: "nodes" finds the row that says "node".
pub(super) fn topic_words(raw: &str) -> Vec<String> {
    raw.split(|c: char| !c.is_ascii_alphanumeric() && c != '-' && c != '_')
        .map(str::to_ascii_lowercase)
        .filter(|t| t.len() >= 2 && !is_stopword(t) && !TIME_WORDS.contains(&t.as_str()))
        .map(|t| if t.len() > 4 && t.ends_with('s') && !t.ends_with("ss") { t[..t.len() - 1].to_owned() } else { t })
        .collect()
}

fn is_stopword(w: &str) -> bool {
    matches!(
        w,
        "the" | "and" | "for" | "with" | "that" | "this" | "from" | "about" | "what" | "whats"
            | "open" | "are" | "was" | "were" | "did" | "any" | "anybody" | "has" | "have"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::voice::call_record::now_epoch_ms;
    use serde_json::json;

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
            computers: None,
            commands: None,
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
            computers: None,
            commands: None,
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
            computers: None,
            commands: None,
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
        // The computers look-up: busy, one down, an old reading, none.
        let box_at = |host: &str, state: &str, load: f64, free: f64, stale: f64| json!({"host": host, "state": state, "online_cpus": 10, "probe": {"load": load, "stale_s": stale}, "ram": {"free_gb": free, "total_gb": 100}});
        let mut doc = json!({"at": 10_000.0, "vitals_at": 10_000.0, "nodes": [box_at("box-a", "UP", 2.0, 50.0, 1.0), box_at("box-b", "UP", 12.0, 5.0, 1.0), box_at("box-c", "DOWN", 0.0, 50.0, 1.0)]});
        assert_eq!(computers_said(&doc, "all", 10_005.0), (true, "2 computers are up, box-c is down. The busiest is box-b, at 120 percent processor load. Nearly full: the memory of box-b.".to_owned()));
        assert_eq!(computers_said(&doc, "box a", 10_005.0).1, "box-a is up, at 20 percent processor load.");
        // A full graphics card is told of the computer asked about, never among all of them.
        doc["nodes"][0]["gpu_cards"] = json!([{"mem_used_mb": 99, "mem_total_mb": 100}]);
        assert_eq!(computers_said(&doc, "box a", 10_005.0).1, "box-a is up, at 20 percent processor load. Its graphics card is nearly full.");
        assert!(!computers_said(&doc, "all", 10_005.0).1.contains("graphics"));
        let old = computers_said(&doc, "all", 10_000.0 + 7200.0).1;
        assert!(old.starts_with("This is an old reading, from 2 hours ago: ") && old.contains("last read 2 hours ago"), "{old}");
        doc["nodes"][1]["probe"]["stale_s"] = json!(3600.0);
        let one_old = computers_said(&doc, "all", 10_005.0).1;
        assert!(one_old.contains("box-b has only an old reading") && one_old.contains("busiest is box-a") && !one_old.contains("Nearly full"), "{one_old}");
        for none in [Value::Null, json!({"nodes": []})] {
            assert_eq!(computers_said(&none, "all", 10_005.0), (false, ready_failure("the computers")));
        }
        for said in ["@look computers", "@look boxes", "@look servers box-a"] {
            assert!(matches!(crate::voice::parser::parse_directive_line(said), Some(crate::voice::parser::Directive::Look(c)) if c.kind == LookKind::Computers), "{said}");
        }
        doc["nodes"][2] = json!({"host":"box-c", "state":"MAINT", "holds":[{"reason":"private note"}]});
        doc["nodes"].as_array_mut().unwrap().push(json!({"host":"box-d", "state":"MAINT", "holds":[{"reason":r#"node-power:{"mode":"sleep"}"#}]}));
        doc["at"] = json!(now_epoch_s());
        let lookups = VoiceLookups { computers: Some(Arc::new(move || doc.clone())), ..Default::default() };
        let got = run_lookups_parallel(&store, &lookups, "", &[LookCmd { kind: LookKind::Computers, arg: "all".into() }], "how are the boxes");
        assert!(got[0].ok && got[0].text.contains("One computer is up"), "{}", got[0].text);
        for asked in ["How is box-a?", "Hey, how's the box a computer doing?"] {
            assert!(computer_answer(&lookups, asked).is_some_and(|said| said.contains("box-a is up")), "{asked}");
        }
        for asked in ["How are the computers, is one of them very busy?", "How are the boxes doing? Is one of them very busy.", "Are all the machines up?"] {
            assert!(computer_answer(&lookups, asked).is_some_and(|said| said.contains("One computer is up")), "{asked}");
        }
        for asked in ["Which home lab node is sleeping right now.", "Is any computer asleep?"] {
            assert_eq!(computer_answer(&lookups, asked).as_deref(), Some("box-d is being put to sleep."), "{asked}");
        }
        assert!(!computer_search(&lookups, "all").unwrap().contains("private note"));
        let unread = VoiceLookups { computers: Some(Arc::new(|| Value::Null)), ..Default::default() };
        assert_eq!(computer_answer(&unread, "Are all the machines up?").as_deref(), Some("I could not read the computers just now."));
        for left in ["The server is down.", "Can you restart the servers?", "How are the boxes of photos?", "How is the computer?", "Which computer should I buy?"] {
            assert!(computer_answer(&lookups, left).is_none(), "{left}");
        }
        assert!(computer_answer(&lookups, "How is the release going?").is_none() && computer_answer(&lookups, "How is box a's disk project?").is_none());
        // A reading is not the sentence of a look that found nothing, and is heard whole when the model says nothing.
        assert!(!got[0].text.starts_with(READY) && told_plainly(&got).contains("The busiest is box-a"), "{}", told_plainly(&got));
        for spoken in ["gpu ai", "gpu-ai", "the gpu AI lead"] {
            let (ok, text, _) = look_lead(&store, &lookups, "lead-seat", spoken, &AskedTime::of(&store, ""));
            assert!(ok && text.contains("180 tok/s"), "look_lead({spoken}) => ok={ok} text={text}");
            let (ok_a, text_a, _) = look_agents(&store, &lookups, "lead-seat", spoken, &AskedTime::of(&store, ""));
            assert!(ok_a && text_a.contains("gpu-ai-claude"), "look_agents({spoken}) => ok={ok_a} text={text_a}");
        }
        let _ = std::fs::remove_dir_all(&root);
    }
}
