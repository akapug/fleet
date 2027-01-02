//! After a red test run the seat's next context holds the red itself: test, file:line, the assertion, both values. What its
//! command filtered away is read from the fab job's own log on this host. A run whose output already shows it stays silent.
//! What a test printed is data: it stands under a line that names the job and the minute, each line behind a mark, without
//! any line that reads as an order (red.rs `Printed`), and not at all once main holds the cure.
//! Only a failure from the runner that was actually invoked, or from a fab job's log read back by its job id
//! (`fab tail`, `fab job log`, a grep or script over the attempt log), counts. A log that was only read counts only for the
//! seat that submitted the job or a caller who stands in its project (whose_red::owner): else the call is silent.
use std::borrow::Cow;
use std::cell::Cell;
use std::collections::{BTreeMap, HashMap};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use fleetd_infra::shell;
use fleetd_infra::time::instant_now;
use serde_json::{Map, Value};

use super::red;
use super::whose_red::Own;

// Bound both the error text lowercased for exit detection and each output tail searched for a name.
const OUTPUT_WINDOW_BYTES: usize = 64 * 1024;
// Reject oversized commands intact: parsing a prefix could hide the actual final runner.
const MAX_COMMAND_BYTES: usize = 16 * 1024;
// The shell reader's nesting bound for each read, the command and any `sh -c` script followed below.
const MAX_SHELL_DEPTH: usize = 4;
// How many `sh -c '<script>'` levels the runner is followed into: `fab test -- bash -c '...'` needs one.
const MAX_SCRIPT_NESTING: usize = 2;
// Shells report interruption as 128 + SIGINT, not a failed test.
const SIGINT_EXIT: i64 = 130;
// Keep the inline hint short without truncating the selector into a different test name.
const MAX_SELECTOR_BYTES: usize = 256;
// A job log is read head (fab's checkout line) and tail (the runners' failure sections), in pieces, and dropped whole
// once the time is up, all of a call's logs together: the answer waits for them, so a slow disk costs the note, never the call.
const LOG_HEAD_BYTES: u64 = 8 * 1024;
// Shared by all of a call's logs: it bounds the parse as the time bounds the read. In 110 replayed calls no red
// told from a log stood more than 100 KB from its end.
const LOG_TAIL_BYTES: u64 = 256 * 1024;
const LOG_PIECE_BYTES: usize = 128 * 1024;
const LOG_PIECE_BUDGET: Duration = Duration::from_millis(40);
const LOG_BUDGET: Duration = Duration::from_millis(250);
// The files the command names (`> FILE`, a grep's target), read when the output shows red but names no job and no runner.
// Each is read head and tail, as a job's log is; at most MAX_LOG_FILES of one call's, under LOG_BUDGET all together.
const FILE_HEAD_BYTES: u64 = 8 * 1024;
const FILE_TAIL_BYTES: u64 = 8 * 1024;
const MAX_LOG_FILES: usize = 4;
// Asking fab whose the jobs of a log that was read are, all of a call's together.
const OWNER_BUDGET: Duration = Duration::from_secs(1);
// One `bash -n` over a call's text; an answer past it says nothing.
const PARSE_BUDGET: Duration = Duration::from_secs(2);
// A command to run again is copied whole or not at all; a longer one is named by its filter.
const MAX_AGAIN_BYTES: usize = 400;
// A command can name many jobs; the note tells one red.
const MAX_JOBS: usize = 4;
/// The note's first word. Its other lines are indented, so the settled answer can find the whole note again.
pub(crate) const NOTE: &str = "red: ";
const WHOSE: &str = "  whose red: ";
/// The other red names, under the first: a note that only counted them had one of four repaired.
const ALSO: &str = "  also red: ";
const MAX_ALSO: usize = 6;
/// What ends the first line of a note of a log that was only read, before the job's id.
const READ: &str = " (read back, not a run of this command: job_";
/// The line above what the test printed, and the mark before each line of it: no program and no person writes an order so.
const PRINTED: &str = "  printed by the test";
const MARK: &str = "  | ";
const LEFT_OUT: &str = "  (";

/// Advice only. `caller` is the call's own environment (`Call::peer_environ`). The answer adapter decides whether the note reaches
/// this harness.
pub(crate) fn note(
    config: &crate::chains::ChainConfig,
    caller: &BTreeMap<String, String>,
    assistant: &[String],
    payload: &Map<String, Value>,
    failure_event: bool,
    pending: &crate::settle::prompt::PendingHints,
) -> Option<(String, crate::settle::prompt::HintReservation)> {
    let run = run(payload, failure_event, &config.state_root)?;
    let home = config.environ.get("HOME").map(String::as_str);
    let results = || crate::settle::expand_dir(&config.global_dir, &config.settings, home, "fabd_node.root", None).join("state/results");
    let word = |w: &String| !w.is_empty() && w.bytes().all(|b| b.is_ascii_alphanumeric() || b"_./+-".contains(&b));
    let debugger = (!assistant.is_empty() && assistant.iter().all(word)).then(|| assistant.join(" "));
    let (mut names, mut job, mut failures) = (Vec::new(), None, HashMap::new());
    let clock = |at: SystemTime| {
        let at = fleetd_infra::time::UtcTimestamp::from_system_time(at)?.format_utc_seconds();
        fleetd_chat::ownerclock::OwnerClock::of(&fleetd_chat::settings::Settings::new(&config.global_dir)).when(&at)
    };
    let by = Cell::new(None);
    let owner = |job: &str| {
        let until = by.get().unwrap_or_else(|| instant_now() + OWNER_BUDGET);
        by.set(Some(until));
        super::whose_red::owner(config, caller, payload, job, until)
    };
    let mut read = None;
    let told = run.tell(results, clock, debugger.as_deref(), &mut names, &mut job, &mut failures, owner, &mut read);
    // A log that was only read, and no job of it is the caller's.
    if !run.ran && read.is_none() {
        return None;
    }
    let dir = crate::settle::inject_seen_dir(&config.global_dir, &config.settings, home);
    // Of a red the output already shows whole, only its name stands above the line that says whose it is.
    let is_told = told.is_some();
    let mut note = match told {
        Some(note) => note,
        None => {
            let test = names.first()?.clone();
            let lines = std::iter::once(head(&test, "", names.len())).chain(also(&test, &names)).collect();
            Told { test, lines }
        }
    };
    if let (false, Some(job), Some(first)) = (run.ran, job.as_deref().and_then(|j| j.strip_prefix("job_")), note.lines.first_mut()) {
        first.push_str(&format!("{READ}{job})"));
    }
    let mut hold = pending.reserve(&dir, payload, &note.key())?;
    let tip = read.as_ref().and_then(|r| r.tip.as_deref());
    let whose = super::whose_red::line(config, caller, payload, &names, &note.test, &failures, run.jobs.is_empty(), job.as_deref(), tip);
    // Main holds the cure: the way on is main's commit, never the old red's text.
    let cured = whose.as_ref().is_some_and(|w| w.cured);
    if cured {
        let whole = note.key();
        note.lines.truncate(1);
        if note.key() != whole {
            hold = pending.reserve(&dir, payload, &note.key())?;
        }
    }
    let more: Vec<String> = whose.map(|w| format!("{WHOSE}{}", w.line)).into_iter().collect();
    (is_told || !more.is_empty()).then(|| ([note.lines, more].concat().join("\n"), hold))
}

/// Said beside bash's own syntax error when the call's text is what does not parse.
const UNPARSED: &str = "Your own command does not parse (bash -n on it says the same): the shell stopped at your text, \
and fleet's wrapper only lends the file name in the error. An apostrophe inside '...' ends the quote; for long text: \
fab task comment task/N --stdin <<'E' (also fleet dm, fleet chat post).";

/// [`UNPARSED`] for a shell call that failed because its own text does not parse. Only an answer that holds a syntax error
/// in bash's words has the text asked, by one `bash -n`: a program or a script the call ran may print the same words.
pub(crate) fn unparsed(payload: &Map<String, Value>, trap_root: &Path) -> Option<&'static str> {
    let command = payload.get("tool_input")?.get("command")?.as_str()?;
    let resp = payload.get("tool_response").unwrap_or(&Value::Null);
    let said = [resp, &resp["stdout"], &resp["stderr"], &resp["output"], &resp["error"], &payload.get("error").cloned().unwrap_or_default()]
        .into_iter()
        .filter_map(Value::as_str)
        .flat_map(window)
        .any(|l| l.contains(": line ") && (l.contains("syntax error") || l.contains("unexpected EOF")));
    if !said {
        return None;
    }
    let command = crate::hubcost::trap_payload(trap_root, command).map_or(command.into(), std::borrow::Cow::Owned);
    let read = fleetd_infra::child::bounded(std::process::Command::new("bash").arg("-n"), Some(command.as_bytes()), PARSE_BUDGET).ok()?;
    (read.code() == Some(2)).then_some(UNPARSED)
}

pub(crate) fn masked_refusal(payload: &Map<String, Value>) -> Option<String> {
    let command = payload.get("tool_input")?.get("command")?.as_str()?;
    if command.len() > MAX_COMMAND_BYTES || command.contains("PIPESTATUS") || command.contains("pipefail") {
        return None;
    }
    // What a quote holds separates no commands.
    let mut quote = None;
    let bare: String = command.chars().map(|c| match quote {
        Some(q) if c == q => { quote = None; c }
        Some(_) if "|;&\n".contains(c) => ' ',
        None if c == '\'' || c == '"' => { quote = Some(c); c }
        _ => c,
    }).collect();
    let bare = bare.replace("2>&1", "").replace("||", ";").replace("&&", ";").replace("|&", "|").replace('\n', ";");
    let parts: Vec<&str> = bare.split(';').map(str::trim).filter(|p| !p.is_empty()).collect();
    let pipe = parts.windows(2).find(|w| w[1].contains("$?"))?[0];
    let (first, _) = pipe.split_once('|')?;
    let runs = |name: &str| first.split_whitespace().any(|w| w.rsplit(['/', '(']).next() == Some(name));
    let resp = payload.get("tool_response")?;
    let refusal = [resp, &resp["stdout"], &resp["stderr"], &resp["output"]].into_iter().filter_map(Value::as_str).flat_map(window).find(|l| {
        ["fleet", "fab"].iter().any(|p| runs(p) && l.strip_prefix(p).is_some_and(|r| r.starts_with([' ', ':', '.'])))
            && REFUSAL_WORDS.iter().any(|w| l.contains(w))
    })?;
    let words: String = refusal.chars().take(MAX_AGAIN_BYTES).collect();
    Some(format!("that rc is of the last program in the pipe; the command itself refused: {words}. Write CMD > FILE 2>&1; echo rc=$?"))
}

// What a `fleet` or `fab` line says when it did not do what was asked.
const REFUSAL_WORDS: &[&str] = &["refused", "REFUSED", "Nothing was", "nothing was", "usage:", "unknown ", " is not ", "no such "];

/// What is told of one red: its first line and the lines under it.
struct Told {
    test: String,
    lines: Vec<String>,
}

impl Told {
    fn key(&self) -> String {
        key(self.lines.iter().map(String::as_str))
    }
}

fn head(test: &str, place: &str, count: usize) -> String {
    let of = if count > 1 { format!(" (1 of {count} red)") } else { String::new() };
    let test = if red::orders(test) { "a test whose name reads like an order" } else { test };
    format!("{NOTE}{test}{place}{of}")
}

fn also(test: &str, names: &[String]) -> Option<String> {
    let others: Vec<&str> = names.iter().map(String::as_str).filter(|n| !red::same(n, test) && !red::orders(n)).collect();
    let more = match others.len().saturating_sub(MAX_ALSO) { 0 => String::new(), n => format!(" +{n}") };
    (!others.is_empty()).then(|| format!("{ALSO}{}{more}", others[..others.len().min(MAX_ALSO)].join(", ")))
}

/// What makes a note news: all of it but the job and the minute, and whose red it is, whose ages change with every run.
fn key<'a>(lines: impl Iterator<Item = &'a str>) -> String {
    let news = lines.filter(|l| ![WHOSE, ALSO, PRINTED, LEFT_OUT].iter().any(|p| l.starts_with(p)));
    news.map(|l| l.split_once(READ).filter(|_| l.starts_with(NOTE)).map_or(l, |(head, _)| head)).collect::<Vec<_>>().join("\n")
}

/// The key of the note in a delivered answer's context: its first line and the indented lines under it.
pub(crate) fn delivered(context: &str) -> Option<String> {
    let mut lines = context.lines().skip_while(|l| !l.starts_with(NOTE));
    let head = lines.next()?;
    Some(key(std::iter::once(head).chain(lines.take_while(|l| l.starts_with("  ")))))
}

struct Run<'a> {
    /// The answer's own texts, without colour codes.
    texts: Vec<String>,
    /// The runner's failure is proved by its exit or its own summary. Unproved, the job's log has to show it.
    proved: bool,
    jobs: Vec<String>,
    /// The command that ran, read through the trap wrapper, and whether it ran the tests itself or only read a job's log.
    command: std::borrow::Cow<'a, str>,
    ran: bool,
}

impl Run<'_> {
    /// What the output leaves out of the first failure; `names` gets every test this run is proved to have failed, and `of` the
    /// job that failed them: the one whose log says so, else the only one named.
    #[allow(clippy::too_many_arguments)]
    fn tell(&self, results: impl Fn() -> PathBuf, clock: impl Fn(SystemTime) -> Option<String>, debugger: Option<&str>, names: &mut Vec<String>, of: &mut Option<String>, failures: &mut HashMap<String, String>, mut owner: impl FnMut(&str) -> Option<Own>, read: &mut Option<Own>) -> Option<Told> {
        *of = self.jobs.first().filter(|_| self.jobs.len() == 1).cloned();
        // Of several jobs read, what the answer shows can be another's: only a log of the caller's own job is then told.
        let mixed = !self.ran && self.jobs.len() > 1;
        let proved = self.proved && !mixed;
        let mut seen: Vec<red::Reds> = self.texts.iter().filter(|_| !mixed).map(|t| red::read(tail(t))).collect();
        let told = seen.iter().find_map(|r| r.told()).cloned();
        let mut shown: Vec<String> = Vec::new();
        for name in seen.iter().flat_map(|r| &r.names) {
            if !shown.contains(name) {
                shown.push(name.clone());
            }
        }
        let record_failures = |seen: &[red::Reds], names: &[String], failures: &mut HashMap<String, String>| {
            for name in names {
                if let Some(line) = seen.iter().find_map(|r| r.failure_line(name)) {
                    failures.insert(name.clone(), line);
                }
            }
        };
        if proved {
            names.clone_from(&shown);
            record_failures(&seen, names, failures);
        }
        if told.as_ref().is_some_and(red::Red::valued) {
            if !self.ran {
                *read = of.as_deref().and_then(owner);
            }
            return None;
        }
        let by = instant_now() + LOG_BUDGET;
        let logs = || self.jobs.iter().map_while(|job| (instant_now() < by).then(|| job_log(&results().join(job), LOG_TAIL_BYTES / self.jobs.len() as u64, by).map(|log| (job, log)))).flatten().map(|(job, (log, at))| (red::read(&log), log, job, at));
        // Of several jobs, the one whose failure the output names; else the first that is red.
        let mut red_logs: Vec<_> = logs().filter(|(r, log, ..)| !r.names.is_empty() && (proved || window(log).any(|l| Runner::JobLog.failed(l)))).collect();
        let at = red_logs.iter().position(|(r, ..)| r.names.iter().any(|n| shown.iter().any(|s| red::same(n, s)))).unwrap_or(0);
        // The preferred one first; of a log only read, the first that is the caller's.
        let order = (at..red_logs.len()).chain(0..at.min(red_logs.len()));
        let picked = order.into_iter().find(|&i| {
            self.ran || {
                *read = owner(red_logs[i].2);
                read.is_some()
            }
        });
        if !self.ran && picked.is_none() {
            // No red log on this host: the output's red is told only of the one job read.
            let only = of.as_deref().filter(|_| red_logs.is_empty())?;
            *read = Some(owner(only)?);
        }
        let mut ended = None;
        let log = picked.map(|i| red_logs.swap_remove(i)).map(|(red, _, job, at)| {
            *of = Some(job.clone());
            ended = clock(at);
            red
        });
        if log.is_none() && !proved {
            return None;
        }
        if let Some(log) = &log {
            names.clone_from(&log.names);
        }
        let count = names.len();
        let from_log = log.is_some();
        seen.splice(0..0, log);
        record_failures(&seen, names, failures);
        // Which reading gave the message: the told one first, else the first with any words of its own. The job's log is seen[0] when one was read.
        let at = seen.iter().position(|r| r.told().is_some()).or_else(|| seen.iter().position(|r| red::Reds::first(r).is_some())).unwrap_or(0);
        let mut red = seen.iter().filter(|r| r.told().is_some()).chain(&seen).find_map(red::Reds::first)?;
        let known = told.is_some();
        // Nothing the output did not say already is worth a line.
        let again = seen.iter().skip(usize::from(from_log)).find_map(red::Reds::first).is_some_and(|r| r.place == red.place && r.message == red.message);
        if let Some(told) = told {
            // The output shows the failure but no values: only the values are news.
            if !red.valued() || !red::same(&red.test, &told.test) {
                red = red::Red { message: red::Printed::default(), ..told };
            }
        }
        // A vitest message the reader did not read as one test's own: the text holds it, so never say "no message".
        let holds = !red.has_message() && seen.iter().any(red::Reds::holds_message);
        // The message is nowhere: the command's own filter cut it, in the job too. The whole text is one run away.
        let cut = (!known && !red.has_message() && !holds).then(|| self.cut(from_log, read.as_ref().is_some_and(|r| r.seat))).flatten();
        let ask = debugger.filter(|_| cut.is_none() && !holds && !red.valued() && !red::orders(&red.test)).and_then(|d| Some(format!("  values: {d} debug --test {}", selector(&seen, &red.test)?)));
        if ask.is_none() && cut.is_none() && !holds && (again || red.message.is_empty() && (known || red.place.is_none())) {
            return None;
        }
        let place = red.place.filter(|p| !red::orders(p)).map(|p| format!(" at {p}")).unwrap_or_default();
        let mut lines = vec![head(&red.test, &place, count)];
        lines.extend(also(&red.test, names));
        lines.extend(self.printed(&red.message, of.as_deref(), ended, from_log && at == 0));
        if holds {
            let whole = of.as_deref().map_or("this command's own output".to_owned(), |job| format!("fab job log {job}"));
            lines.push(format!("  the job's log holds a message: {whole}"));
        }
        lines.extend(cut.into_iter().chain(ask));
        Some(Told { test: red.test, lines })
    }

    // What the test printed, under the line that says so.
    fn printed(&self, message: &red::Printed, job: Option<&str>, ended: Option<String>, in_log: bool) -> Vec<String> {
        if message.is_empty() {
            return Vec::new();
        }
        let by = match (job, ended) {
            (Some(job), Some(at)) => format!(" in {job}, {at}"),
            (Some(job), None) => format!(" in {job}"),
            (None, _) if self.ran => " this command ran".to_owned(),
            (None, _) => " in a log this command read".to_owned(),
        };
        let mut lines = vec![format!("{PRINTED}{by}:")];
        lines.extend(message.lines.iter().map(|l| format!("{MARK}{l}")));
        if message.left_out > 0 {
            let s = if message.left_out == 1 { "" } else { "s" };
            // The job's log holds the whole text only where the message was read from it.
            let whole = if in_log { job.map_or("this command's own output".to_owned(), |job| format!("fab job log {job}")) } else { "in this command's own output, above".to_owned() };
            lines.push(format!("{LEFT_OUT}{} line{s} left out: they read like orders; whole text: {whole})", message.left_out));
        }
        lines
    }

    // One line that says why no message is here, with the run that shows it. A job's log not on this host may hold it.
    fn cut(&self, from_log: bool, own_seat: bool) -> Option<String> {
        if !self.ran {
            // Only the seat that submitted the job can run it again.
            return (from_log && own_seat).then(|| "  no message in the job's log either: run that job again without the filter in its command".to_owned());
        }
        if !from_log && !self.jobs.is_empty() {
            return None;
        }
        let (whole, filter) = super::unfilter::unfiltered(&self.command)?;
        Some(if whole.len() <= MAX_AGAIN_BYTES && !whole.contains('\n') {
            format!("  its message was cut by this command's own filter; run: {whole}")
        } else {
            let filter: String = filter.chars().take(80).filter(|c| *c != '\n').collect();
            format!("  its message was cut by this command's own `{filter}`; run it again without that")
        })
    }
}

// The test as the debugger takes it, one shell word: fab's own selector line for it, else the runner's name. Vitest's
// holds spaces and needs quotes.
fn selector(seen: &[red::Reds], test: &str) -> Option<String> {
    let ids = seen.iter().filter_map(|r| r.id.as_deref()).filter(|id| red::same(id, test));
    ids.chain([test]).find_map(quoted)
}

fn quoted(test: &str) -> Option<String> {
    let vitest = test.len() <= MAX_SELECTOR_BYTES && !test.starts_with('-') && !test.contains('\n') && (test.contains(".test.") || test.contains(".spec."));
    safe(test).map(str::to_owned).or_else(|| vitest.then(|| format!("'{}'", test.replace('\'', r"'\''"))))
}

// The newest attempt's log of one job, where fabd keeps it on this host, and when it was last written; on another host there is
// none to read.
fn job_log(dir: &Path, tail: u64, by: Instant) -> Option<(String, SystemTime)> {
    // fail-open-allow: the note is advice; a log that cannot be read is the same as a job run elsewhere
    let (written, path) = fleetd_infra::joblog::newest_attempt(dir)?;
    // fail-open-allow: as above
    let mut file = fleetd_infra::joblog::open(&path).ok()??;
    let len = file.len();
    let mut text = Vec::new();
    let start = len.saturating_sub(tail);
    if start > 0 {
        file.by_ref().take(LOG_HEAD_BYTES.min(start)).read_to_end(&mut text).ok()?;
        text.push(b'\n');
        file.seek(SeekFrom::Start(start)).ok()?;
    }
    let mut piece = vec![0; LOG_PIECE_BYTES];
    let mut rest = file.take(tail);
    let piece_by = instant_now() + LOG_PIECE_BUDGET;
    loop {
        if instant_now() > by {
            return None;
        }
        match rest.read(&mut piece).ok()? {
            0 => return Some((red::plain(&String::from_utf8_lossy(&text)), written)),
            n => text.extend_from_slice(&piece[..n]),
        }
        if instant_now() > piece_by {
            return None;
        }
    }
}

/// The job fab's own line names, in a file the command named: its submit line, or its closing line when the command failed. No
/// other line's: a log can print the jobs of others.
fn fab_job_in(line: &str) -> Option<&str> {
    failed_job(line).or_else(|| job_ids(line.strip_prefix("fab: job ")?).next())
}

/// Read head and tail of one regular file `path`, bounded by `by`, and return its plain text. A file that cannot be read, or
/// that is not regular, is None. The head holds fab's submit line near its start; the tail holds the runners' failure sections.
fn read_file(path: &Path, by: Instant) -> Option<String> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() {
        return None;
    }
    // fail-open-allow: the note is advice; a file that cannot be read is the same as no file.
    let mut file = std::fs::File::open(path).ok()?;
    let len = file.metadata().map(|m| m.len()).unwrap_or(0);
    let mut text = Vec::new();
    let start = len.saturating_sub(FILE_TAIL_BYTES);
    if start > 0 {
        file.by_ref().take(FILE_HEAD_BYTES.min(start)).read_to_end(&mut text).ok()?;
        text.push(b'\n');
        file.seek(SeekFrom::Start(start)).ok()?;
    }
    let mut piece = vec![0; LOG_PIECE_BYTES.min(FILE_TAIL_BYTES as usize)];
    let mut rest = file.take(FILE_TAIL_BYTES);
    loop {
        if instant_now() > by {
            return None;
        }
        match rest.read(&mut piece).ok()? {
            0 => return Some(red::plain(&String::from_utf8_lossy(&text))),
            n => text.extend_from_slice(&piece[..n]),
        }
    }
}

/// The regular files the command names: what it wrote (`> FILE`) and, when it runs no test itself (`reads`), what it read
/// (a grep's file arguments). `shell::read` follows a `cd DIR &&` before the call. At most [`MAX_LOG_FILES`]; a grep's
/// pattern or the `1` of `2>&1` is no file and takes no place.
fn named_files(command: &str, cwd: Option<&str>, reads: bool) -> Vec<PathBuf> {
    let read = shell::read(command, cwd, &Default::default(), MAX_SHELL_DEPTH);
    if read.unread.is_some() {
        return Vec::new();
    }
    let mut out: Vec<PathBuf> = Vec::new();
    for c in &read.commands {
        let base = Path::new(c.cwd.as_deref().or(cwd).unwrap_or("/"));
        // An appended file begins with an older run, whose job is not this one's.
        let written = c.redirects.iter().filter(|(op, _)| matches!(op.as_str(), ">" | ">|" | ">&" | "&>") || reads && op == ">>").map(|(_, target)| target);
        let reader = reads && matches!(c.program(), "grep" | "egrep" | "fgrep" | "rg" | "tail" | "head" | "cat" | "sed" | "awk");
        for word in written.chain(c.args().iter().filter(|_| reader)) {
            let path = base.join(&word.text);
            if out.len() < MAX_LOG_FILES && !word.dynamic && path.is_file() && !out.contains(&path) {
                out.push(path);
            }
        }
    }
    out
}

/// The jobs that fab's own lines name in the files the command named, under `by`: asked only when the output shows a red and
/// neither it nor the command names a job.
fn jobs_in_named_files(command: &str, cwd: Option<&str>, reads: bool, by: Instant) -> Vec<String> {
    let mut jobs: Vec<String> = Vec::new();
    for text in named_files(command, cwd, reads).iter().map_while(|path| (instant_now() < by).then(|| read_file(path, by))).flatten() {
        // A job whose closing line in the same file says it passed is no red's.
        let green: Vec<&str> = text.lines().filter_map(|l| job_ids(l.trim().strip_prefix("fab: exit=0 ")?).next()).collect();
        for job in text.lines().filter_map(|l| fab_job_in(l.trim())) {
            if jobs.len() < MAX_JOBS && !green.contains(&job) && !jobs.iter().any(|j| j == job) {
                jobs.push(job.to_owned());
            }
        }
    }
    jobs
}

/// `trap_root`: the hook chain's state root, whose hub-cost trap wrapper hides the seat's command (crate::hubcost).
fn run<'a>(payload: &'a Map<String, Value>, failure_event: bool, trap_root: &Path) -> Option<Run<'a>> {
    if payload.get("tool_name")? != "Bash" {
        return None;
    }
    // Match settle/record's response and exit aliases, but never infer failure from output alone.
    let resp = payload
        .get("tool_response")
        .or_else(|| payload.get("tool_result"))
        .unwrap_or(&Value::Null);
    for source in std::iter::once(payload).chain(resp.as_object()) {
        if ["is_interrupt", "interrupted"]
            .iter()
            .any(|&k| source.get(k).is_some_and(|v| !v.is_null() && v != false))
        {
            return None;
        }
    }
    // The record rung also recognizes the harness's `Exit code N` error line.
    // Its fallback lowercases the error, so bound that allocation before calling it.
    if failure_event
        && payload
            .get("error")
            .and_then(Value::as_str)
            .is_some_and(|s| s.len() > OUTPUT_WINDOW_BYTES)
    {
        return None;
    }
    let exit = crate::settle::record::event_exit(payload, Some(resp), failure_event);
    if exit == SIGINT_EXIT {
        return None;
    }
    let command = payload.get("tool_input")?.get("command")?.as_str()?;
    if command.len() > MAX_COMMAND_BYTES {
        return None;
    }
    let fields = [
        resp,
        &resp["stdout"],
        &resp["stderr"],
        &resp["output"],
        &resp["error"],
        payload.get("error").unwrap_or(&Value::Null),
    ];
    let texts: Vec<String> = fields.into_iter().filter_map(Value::as_str).map(red::plain).collect();
    // fab names its own job in the run's output, whatever script ran in it.
    let own: Vec<&str> = texts.iter().flat_map(|t| window(t)).filter_map(|l| job_ids(l.strip_prefix("fab: job ")?).next()).collect();
    let wrapped = crate::hubcost::trap_payload(trap_root, command);
    let typed: Cow<'a, str> = match wrapped {
        Some(inner) => unmoved(&inner).into_owned().into(),
        None => unmoved(command),
    };
    let command: &str = &typed;
    let found = runner(command, trap_root);
    // A `| tail` cuts fab's submit line and the runner's summary and keeps fab's closing line, which names the job and the
    // command's own exit. Read only for a runner's own run: other commands show old closing lines as text.
    let closed: Vec<&str> = match found {
        Some(_) if !names_a_job(command) => texts.iter().flat_map(|t| window(t)).filter_map(failed_job).collect(),
        _ => Vec::new(),
    };
    let sign = |l: &str| l.contains("panicked at ") || l.ends_with(" ... FAILED") || l.starts_with("fab: job ") && l.contains(": FAILED");
    let shows_red = texts.iter().flat_map(|t| window(t)).any(sign);
    let reads = || ["fab log ", "fab tail ", "fab job log ", "fab job wait ", "results/job_"].iter().any(|w| command.contains(w));
    // The run's own text went into a file (`fab test ... > f.log 2>&1`), and a grep over it shows the red without fab's line:
    // the file holds that line. A command that runs the tests itself is asked only for the files it wrote; one that only
    // reads stays a read (ran=false), so only the job's own seat, or a caller who stands in its project, is told.
    let named = if own.is_empty() && closed.is_empty() && !names_a_job(command) && shows_red {
        let cwd = payload.get("cwd").and_then(Value::as_str);
        jobs_in_named_files(command, cwd, found.is_none(), instant_now() + LOG_BUDGET)
    } else {
        Vec::new()
    };
    let (runner, own_exit) = found.or_else(|| (!own.is_empty() || !named.is_empty()).then_some((Runner::JobLog, false)))?;
    // A command that runs no runner and names a job reads it, whatever lines of fab its output repeats. A job taken from a
    // file the command named is a read too: the command ran no runner of its own.
    let ran = !matches!(runner, Runner::JobLog) || !names_a_job(command) && named.is_empty();
    // The runner's own exit decides when the command returns it; a success is never overridden.
    if own_exit && exit == 0 {
        return None;
    }
    // A hidden exit counts as failed only on the runner's own failure summary, never on a name line alone.
    let proved = own_exit && exit > 0 || !closed.is_empty() || texts.iter().flat_map(|t| window(t)).any(|line| runner.failed(line));
    let mut jobs: Vec<String> = Vec::new();
    for job in own.into_iter().chain(closed).chain(job_ids(command)).chain(named.iter().map(String::as_str)) {
        if jobs.len() < MAX_JOBS && !jobs.iter().any(|j| j == job) {
            jobs.push(job.to_owned());
        }
    }
    (proved || !jobs.is_empty() && (reads() || shows_red)).then_some(Run {
        texts,
        proved,
        jobs,
        command: typed,
        ran,
    })
}

/// The command as the seat wrote it where rules/hub_cost.ts moved its test run to a node in place: the rule puts a shell
/// function's definition above the command and the function's name before the run, then `sh -c` into the run's folder when
/// that is below the checkout's root, then `env` before assignments. Read as sent, a moved run has no runner, and the rerun
/// prints no line of fab's either.
fn unmoved(command: &str) -> Cow<'_, str> {
    const NAME: &str = "__fleet_fab_test";
    const INTO: &str = r#"sh -c 'cd "$1" && shift && exec "$@"' _ "#;
    let Some((before, body)) = command.split_once(&format!("{NAME}() {{ ")).and_then(|(before, def)| Some((before, def.split_once('\n')?.1))) else {
        return command.into();
    };
    let call = format!("{NAME} ");
    let mut parts = body.split(call.as_str());
    let mut typed = [before, parts.next().unwrap_or_default()].concat();
    for part in parts {
        let run = part.strip_prefix(INTO).and_then(|folder| folder.split_once(' ')).map_or(part, |(_, run)| run);
        typed.push_str(run.strip_prefix("env ").unwrap_or(run));
    }
    typed.into()
}

/// The job of fab's closing line `fab: exit=N  LOG: NODE:fabd/JOB  id=JOB` when its command failed. 90 is a result fab could
/// not read, 130 a cancel.
fn failed_job(line: &str) -> Option<&str> {
    let (code, rest) = line.strip_prefix("fab: exit=")?.split_once(' ')?;
    if ["0", "90", "130"].contains(&code) {
        return None;
    }
    job_ids(rest.split_once(" id=")?.1).next()
}

fn tail(text: &str) -> &str {
    let mut start = text.len().saturating_sub(OUTPUT_WINDOW_BYTES);
    while !text.is_char_boundary(start) {
        start += 1;
    }
    &text[start..]
}

// The trimmed lines of a text's tail. Failures are usually at the end. Never turn a clipped line into a name.
fn window(text: &str) -> impl Iterator<Item = &str> {
    let start = text.len().saturating_sub(OUTPUT_WINDOW_BYTES);
    text.as_bytes()[start..]
        .split(|&b| b == b'\n')
        .skip(usize::from(start != 0))
        .filter_map(|line| Some(std::str::from_utf8(line).ok()?.trim()))
}

#[derive(Clone, Copy)]
enum Runner {
    Cargo,
    Go,
    Pytest,
    Workspace,
    Vitest,
    /// A fab job's log, or a fab script that calls no runner by name: any runner's shapes, and its exit is never the runner's.
    JobLog,
}

// The runner and whether the command's exit is that runner's own. `None` when no recognised runner is called. The trap
// wrapper's `eval "$1"` returns the wrapped command's exit, so the wrapped command is read in its place.
fn runner(command: &str, trap_root: &Path) -> Option<(Runner, bool)> {
    let wrapped = crate::hubcost::trap_payload(trap_root, command);
    let command = wrapped.as_deref().unwrap_or(command);
    runner_in(command, MAX_SCRIPT_NESTING).or_else(|| names_a_job(command).then_some((Runner::JobLog, false)))
}

fn names_a_job(command: &str) -> bool {
    job_ids(command).next().is_some()
}

// The fab job ids in a text (`job_` and 24 hex digits, fleetd-fab's `job.submit`), the one word every
// read of a job's log carries: `fab tail NODE JOB`, `fab job log JOB`, a grep or a script over `results/JOB/att_*.log`.
// The command's text is searched whole, so a heredoc script's words count too.
fn job_ids(command: &str) -> impl Iterator<Item = &str> {
    const HEX: usize = 24;
    let bytes = command.as_bytes();
    command.match_indices("job_").filter_map(move |(at, _)| {
        let end = at + 4 + HEX;
        ((at == 0 || !is_word(bytes[at - 1]))
            && bytes.get(at + 4..end).is_some_and(|id| id.iter().all(|b| b.is_ascii_hexdigit()))
            && bytes.get(end).is_none_or(|&b| !is_word(b)))
        .then(|| &command[at..end])
    })
}

fn is_word(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

// The last top-level call, after nothing but `cd`s, decides the exit. When that call (bare or after `fab test --`)
// is `bash -c '<script>'`, the script decides it, so the script is read by the same rule. A runner anywhere else
// among the top-level calls (piped to `tail`, followed by `; echo`, its status kept for a later `exit $r`) still
// names the runner, but its exit is hidden, so only its own failure summary can show that it failed.
fn runner_in(command: &str, nesting: usize) -> Option<(Runner, bool)> {
    let read = shell::read(command, None, &Default::default(), MAX_SHELL_DEPTH);
    if read.unread.is_some() || read.commands.iter().any(|c| c.origin != "top" && c.origin != "shell-c") {
        return None;
    }
    let top: Vec<_> = read.commands.iter().filter(|c| c.origin == "top").collect();
    let (call, before) = top.split_last()?;
    let only_cd = before.iter().all(|c| c.program() == "cd");
    let found = |c: &shell::Command| -> Option<(Runner, bool)> {
        let words = run_words(c)?;
        match shell_script(words) {
            Some(script) => runner_in(script?, nesting.checked_sub(1)?),
            None => classify(words).map(|r| (r, true)),
        }
    };
    match found(call) {
        Some((r, own)) => Some((r, own && only_cd)),
        None => top.iter().find_map(|c| found(c)).map(|(r, _)| (r, false)),
    }
}

// The words a call runs: its own, or those after `fab test ... --`. `None` for any other fab verb.
fn run_words(call: &shell::Command) -> Option<&[shell::Word]> {
    if call.program() != "fab" {
        return Some(call.words.as_slice());
    }
    let (verb, options) = call.args().split_first()?;
    if verb.dynamic || verb.text != "test" {
        return None;
    }
    Some(&options[options.iter().position(|w| !w.dynamic && w.text == "--")? + 1..])
}

// `Some` when the words call `bash` or `sh`: then `Some(script)` only for a readable `-c` script.
fn shell_script(words: &[shell::Word]) -> Option<Option<&str>> {
    let (exe, args) = words.split_first()?;
    (!exe.dynamic && matches!(exe.text.rsplit('/').next()?, "bash" | "sh")).then(|| script(args))
}

fn classify(words: &[shell::Word]) -> Option<Runner> {
    let (exe, args) = words.split_first()?;
    if exe.dynamic {
        return None;
    }
    let mut args = args.iter().take_while(|w| !w.dynamic).map(|w| w.text.as_str());
    match exe.text.rsplit('/').next()? {
        "cargo" if args.find(|s| !s.starts_with('+')) == Some("test") => Some(Runner::Cargo),
        "go" if args.next() == Some("test") => Some(Runner::Go),
        "pytest" => Some(Runner::Pytest),
        "vitest" => Some(Runner::Vitest),
        "npx" | "pnpm" | "npm" | "yarn" if args.any(|s| s == "vitest") => Some(Runner::Vitest),
        "python" | "python3" if args.next() == Some("-m") && args.next() == Some("pytest") => Some(Runner::Pytest),
        "test-workspace" if exe.text == "scripts/test-workspace" || exe.text.ends_with("/scripts/test-workspace") => {
            Some(Runner::Workspace)
        }
        _ => None,
    }
}

// `-c '<script>'` with only harmless single-letter options bundled beside the `c` (`-lc`, `-ec`) and nothing after.
fn script(args: &[shell::Word]) -> Option<&str> {
    let [option, script] = args else { return None };
    let flags = option.text.strip_prefix('-').filter(|_| !option.dynamic)?;
    (!script.dynamic && flags.contains('c') && flags.bytes().all(|b| b"celx".contains(&b))).then_some(script.text.as_str())
}

impl Runner {
    // The runner's own summary of a failed run, read when the command hides the runner's exit.
    fn failed(self, line: &str) -> bool {
        let cargo = line.starts_with("test result: FAILED") || line.starts_with("error: test failed");
        let go = line.starts_with("--- FAIL:") || line.starts_with("FAIL\t") || line == "FAIL";
        match self {
            Self::Cargo => cargo,
            Self::Go => go,
            Self::Workspace => cargo || go,
            Self::JobLog => cargo || go || Self::Pytest.failed(line) || Self::Vitest.failed(line),
            Self::Vitest => red::vitest(line).is_some(),
            // `1 failed, 2 passed in 0.12s`, with or without the `=` rule around it.
            Self::Pytest => {
                let mut count = false;
                line.split(|c: char| c.is_whitespace() || c == ',').filter(|w| !w.is_empty()).any(|w| {
                    let hit = count && w == "failed";
                    count = w != "0" && w.bytes().all(|b| b.is_ascii_digit());
                    hit
                })
            }
        }
    }

}

// One literal shell word, never an option, glob, traversal or fragment of a quoted name.
fn safe(name: &str) -> Option<&str> {
    (name.len() <= MAX_SELECTOR_BYTES
        && name.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_')
        && !name.contains("..")
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b"_:/.-".contains(&b)))
    .then_some(name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// The test a proved failure's output names first, as the debugger takes it.
    fn selector(payload: &Map<String, Value>, failure_event: bool, trap_root: &Path) -> Option<String> {
        let run = run(payload, failure_event, trap_root).filter(|r| r.proved)?;
        let seen: Vec<_> = run.texts.iter().map(|t| red::read(tail(t))).collect();
        super::selector(&seen, seen.iter().find_map(|r| r.names.first())?)
    }

    #[test]
    fn named_failures_only() {
        for (cmd, line, expected) in [
            ("fab test --repo . -- cargo test -p x", "test a::b ... FAILED", "a::b"),
            ("fab test -- scripts/test-workspace", "test a ... FAILED", "a"),
            ("fab test --repo . -- bash -c 'cd rust && cargo test -p x'", "test a::b ... FAILED", "a::b"),
            ("timeout 900 fab test -- sh -lc 'cargo test'", "test a ... FAILED", "a"),
            ("bash -c 'cd rust && go test ./...'", "--- FAIL: TestOne (0.01s)", "TestOne"),
            ("go test ./...", "    --- FAIL: TestOne/sub (0.01s)", "TestOne/sub"),
            (
                "pytest -q",
                "FAILED tests/a.py::TestA::test_b - assertion",
                "tests/a.py::TestA::test_b",
            ),
        ] {
            let p = json!({"tool_name":"Bash", "tool_input":{"command":cmd}, "tool_response":{"exitCode":1,"stdout":line}});
            assert_eq!(selector(p.as_object().unwrap(), false, Path::new("/nowhere")).as_deref(), Some(expected), "{cmd}");
        }
    }

    #[test]
    fn failure_event_never_overrides_success_or_interrupt() {
        let mut p =
            json!({"tool_name":"Bash", "tool_input":{"command":"cargo test"}, "error":"Exit code 101\ntest a ... FAILED"});
        assert_eq!(selector(p.as_object().unwrap(), false, Path::new("/nowhere")), None);
        assert_eq!(selector(p.as_object().unwrap(), true, Path::new("/nowhere")).as_deref(), Some("a"));
        for code in [0, 130] {
            p["error"] = json!(format!("Exit code {code}\ntest a ... FAILED"));
            assert_eq!(selector(p.as_object().unwrap(), true, Path::new("/nowhere")), None);
        }
        p["error"] = json!("Exit code 101\ntest a ... FAILED");
        for resp in [json!({"exit_code":0}), json!({"interrupted":true})] {
            p["tool_response"] = resp;
            assert_eq!(selector(p.as_object().unwrap(), true, Path::new("/nowhere")), None);
        }
    }

    #[test]
    fn hidden_exit_needs_the_runner_summary() {
        let cargo = "running 2 tests\ntest a::b ... FAILED\n\ntest result: FAILED. 1 passed; 1 failed";
        // Shapes whose exit is not the runner's own, as seats ran them: piped, kept for a later exit, or followed.
        let hidden = [
            r#"fab test --repo . -- bash -c 'cd rust && cargo test -p x 2>&1 | tail -30'"#,
            r#"fab test --repo . -- bash -c 'cd rust && set -o pipefail && cargo test -p x --no-fail-fast 2>&1 | grep -E "^test result|FAILED|panicked|^error" | tail -40'"#,
            r#"fab test --repo . -- bash -c 'NP=; IFS=:; for d in $PATH; do [ -x "$d/tool" ] || NP="$NP:$d"; done; unset IFS; export PATH="${NP#:}"; cd rust && set -o pipefail && cargo test -p x 2>&1 | grep -E "^test result|FAILED" | tail -60'"#,
            r#"fab test --repo . -- bash -c 'cd rust && cargo test -p x --test suite y 2>&1 | tail -30; exit ${PIPESTATUS[0]}'"#,
            r#"fab test --repo . -- bash -c 'cd rust && cargo test -p x --test suite y > /tmp/o.txt 2>&1; r=$?; grep -E "^test |^test result" -A3 /tmp/o.txt | tail -30; exit $r'"#,
            r#"fab test --repo . -- bash -c 'cargo test -p x --lib -- y --nocapture > /tmp/o.txt 2>&1; rc=$?; tail -30 /tmp/o.txt; grep -q "running 1 test" /tmp/o.txt || { echo NO_TEST_RAN; exit 3; }; echo RC=$rc; exit $rc'"#,
            r#"fab test --repo . -- bash -c 'cd rust && cargo test --offline -p x --tests y && cargo clippy --offline -p x --all-targets -- -D warnings'"#,
            r#"fab test --repo . -- bash -c 'cd rust && cargo test --offline -p x --lib y; cargo test --offline -p z --lib w'"#,
            r#"fab test --repo . -- bash -c 'cd rust && cargo test -p x 2>&1 | grep -E "^test result|FAILED" ; T=${PIPESTATUS[0]}; cargo clippy -p x -- -D warnings; exit $T'"#,
            "timeout 900 fab test -- cargo test -p x | tail -30",
            "cargo test 2>&1 | tail -30; echo RC=$?",
        ];
        for cmd in hidden {
            for code in [0, 1] {
                let p = json!({"tool_name":"Bash", "tool_input":{"command":cmd}, "tool_response":{"exitCode":code,"stdout":cargo}});
                assert_eq!(selector(p.as_object().unwrap(), false, Path::new("/nowhere")).as_deref(), Some("a::b"), "{cmd} exit {code}");
                // A name line without the runner's own summary is never enough when the exit is hidden.
                let p = json!({"tool_name":"Bash", "tool_input":{"command":cmd}, "tool_response":{"exitCode":code,"stdout":"test a::b ... FAILED"}});
                assert_eq!(selector(p.as_object().unwrap(), false, Path::new("/nowhere")), None, "{cmd} exit {code} without a summary");
            }
        }
        for (cmd, out, expected) in [
            ("bash -c 'go test ./... | tail'", "--- FAIL: TestOne (0.01s)\nFAIL\tpkg/x\t0.1s", "pkg/x::TestOne"),
            ("pytest -q | tail -5", "FAILED tests/a.py::test_b - x\n1 failed, 2 passed in 0.1s", "tests/a.py::test_b"),
            ("fab test -- scripts/test-workspace | tail", "test a ... FAILED\nerror: test failed, to rerun pass --lib", "a"),
        ] {
            let p = json!({"tool_name":"Bash", "tool_input":{"command":cmd}, "tool_response":{"exitCode":0,"stdout":out}});
            assert_eq!(selector(p.as_object().unwrap(), false, Path::new("/nowhere")).as_deref(), Some(expected), "{cmd}");
        }
        // The pytest name line alone is no summary.
        let p = json!({"tool_name":"Bash", "tool_input":{"command":"pytest | tail"}, "tool_response":{"exitCode":0,"stdout":"FAILED tests/a.py::test_b - x"}});
        assert_eq!(selector(p.as_object().unwrap(), false, Path::new("/nowhere")), None);
        // Output alone never counts without a recognised runner, and a runner's own success is never overridden.
        for cmd in ["cat log.txt", "fab test -- cat log.txt", "bash -c 'tail -30 o.txt'", "cargo test", "fab test -- bash -c 'cd rust && cargo test'"] {
            let p = json!({"tool_name":"Bash", "tool_input":{"command":cmd}, "tool_response":{"exitCode":0,"stdout":cargo}});
            assert_eq!(selector(p.as_object().unwrap(), false, Path::new("/nowhere")), None, "{cmd}");
        }
    }

    // A hub seat's call as PostToolUseFailure carried it: rules/hub_cost.ts wrapped it in a trap script the sweep had
    // already deleted. The wrapped command decides, wherever the script was.
    #[test]
    fn the_hub_cost_trap_wrapper_is_read_through() {
        let root = Path::new("/g/.state/hooks");
        let inner = r#"fab test --repo '"'"'/srv/pyfail'"'"' -- python3 -m pytest -q test_hint.py"#;
        let error = "Exit code 1\nfab: job j: FAILED node-a\nFAILED test_hint.py::test_hint_fires - assert 1 == 2\n1 failed in 0.02s\nfab: exit=1";
        let at = |script: &str| {
            let p = json!({"tool_name":"Bash", "tool_input":{"command":format!("bash {script} '{inner}'")}, "error":error});
            selector(p.as_object().unwrap(), true, root)
        };
        assert_eq!(at("/g/.state/hooks/.state/hub-cost/scripts/repl_6bd603cc.sh").as_deref(), Some("test_hint.py::test_hint_fires"));
        // Only the chain's own trap folder unwraps: elsewhere the operand is a script's data, never a command.
        for script in ["/g/.state/hub-cost/scripts/t.sh", "/g/.state/hooks/.state/hub-cost/scripts/x/t.sh", "/tmp/t.sh", "t.sh"] {
            assert_eq!(at(script), None, "{script}");
        }
        let script = "/g/.state/hooks/.state/hub-cost/scripts/toolu_6b2fabb2273b.sh";
        let broken = "fab task comment task/23069 'READING\nthe row's own text (real: src/wake.rs)'";
        let said = format!("Exit code 2\n{script}: eval: line 2: syntax error near unexpected token `('");
        let printed = "Exit code 2\n./gen.sh: line 3: syntax error near unexpected token `('";
        for (cmd, error, told) in [
            (broken, said.as_str(), true),
            ("echo 'open", "Exit code 2\n/bin/bash: eval: line 1: unexpected EOF while looking for matching `''", true),
            ("./gen.sh", printed, false),
            ("python3 gen.py", "Exit code 1\n  File \"gen.py\", line 3\nSyntaxError: invalid syntax", false),
            (broken, "Exit code 1\nno such row", false),
        ] {
            let wrapped = format!("bash {script} {}", fleetd_infra::shell::quote(cmd));
            for command in [cmd, wrapped.as_str()] {
                let p = json!({"tool_name":"Bash", "tool_input":{"command":command}, "error":error});
                assert_eq!(unparsed(p.as_object().unwrap(), root).is_some(), told, "{command}");
            }
        }
    }

    #[test]
    fn a_job_log_read_by_its_id_names_any_runner_failure() {
        let cargo = "failures:\n    a::b\n\ntest result: FAILED. 1 passed; 1 failed";
        for (cmd, out, expected) in [
            ("fab tail node-a job_0123456789abcdef01234567 | tail -5", cargo, Some("a::b")),
            ("fab job log job_0123456789abcdef01234567", "---- a::c stdout ----\ntest result: FAILED. 0 passed; 1 failed", Some("a::c")),
            ("grep FAIL /s/results/job_0123456789abcdef01234567/att_1.log", "--- FAIL: TestOne (0.01s)\nFAIL\tpkg/x\t0.1s", Some("pkg/x::TestOne")),
            ("python3 - <<'PY'\nopen('job_0123456789abcdef01234567.log')\nPY", "FAILED t/a.py::test_b - x\n1 failed in 0.1s", Some("t/a.py::test_b")),
            // A passing summary, an id one digit short or long, or one inside a longer word: silent.
            ("fab tail node-a job_0123456789abcdef01234567", "test a ... FAILED\ntest result: ok. 1 passed", None),
            ("fab tail node-a job_0123456789abcdef0123456", cargo, None),
            ("fab tail node-a job_0123456789abcdef012345678", cargo, None),
            ("fab tail node-a xjob_0123456789abcdef01234567", cargo, None),
        ] {
            let p = json!({"tool_name":"Bash", "tool_input":{"command":cmd}, "tool_response":{"exitCode":0,"stdout":out}});
            assert_eq!(selector(p.as_object().unwrap(), false, Path::new("/nowhere")).as_deref(), expected, "{cmd}");
        }
        // The closing list names the test only right under `failures:`, and only for cargo's shapes.
        let p = json!({"tool_name":"Bash", "tool_input":{"command":"go test ./... | tail"}, "tool_response":{"exitCode":0,"stdout":"failures:\n    a::b\nFAIL"}});
        assert_eq!(selector(p.as_object().unwrap(), false, Path::new("/nowhere")), None);
    }

    #[test]
    fn a_go_failure_is_named_with_its_package() {
        let fab = "--- FAIL: TestSame (0.00s)\nFAIL\nFAIL\texample.com/m/b\t0.003s\nFAIL\n\n[fab.test.failure_debug] example.com/m/b::TestSame\npa debug: stopped at b/x_test.go:9";
        let jid = "fab job log job_0123456789abcdef01234567";
        for (cmd, out, expected) in [
            ("fab test --repo . -- go test ./...", fab, "example.com/m/b::TestSame"),
            (jid, fab, "example.com/m/b::TestSame"),
            // The runner's selector line wins even when a filter dropped the package line.
            ("fab test --repo . -- bash -c 'go test ./... | grep FAIL'", "--- FAIL: TestSame (0.00s)\nFAIL\n[fab.test.failure_debug] example.com/m/b::TestSame", "example.com/m/b::TestSame"),
            // Without that line: the first test, with the first package line after it; a later package never claims it.
            ("go test ./...", "--- FAIL: TestSame (0.00s)\nFAIL\nFAIL\texample.com/m/b\t0.003s\n--- FAIL: TestOther (0.00s)\nFAIL\tother/c\t0.1s", "example.com/m/b::TestSame"),
            ("go test ./...", "    --- FAIL: TestOne/sub (0.01s)\nFAIL\tpkg/x\t0.1s", "pkg/x::TestOne/sub"),
            // No package line, or one that is not a selector: the bare name, as before.
            ("go test ./...", "--- FAIL: TestSame (0.00s)\nFAIL", "TestSame"),
            ("go test ./...", "--- FAIL: TestSame (0.00s)\nFAIL\texample.org/../bad\t0.1s", "TestSame"),
            // Cargo shapes never take a Go package.
            ("cargo test", "test a::b ... FAILED\nFAIL\tpkg/x\t0.1s", "a::b"),
        ] {
            let p = json!({"tool_name":"Bash", "tool_input":{"command":cmd}, "tool_response":{"exitCode":1,"stdout":out}});
            assert_eq!(selector(p.as_object().unwrap(), false, Path::new("/nowhere")).as_deref(), Some(expected), "{cmd}\n{out}");
        }
        // An unsafe selector line is never used; the runner's own name stands.
        let p = json!({"tool_name":"Bash", "tool_input":{"command":"cargo test"}, "tool_response":{"exitCode":1,"stdout":"test a ... FAILED\n[fab.test.failure_debug] --help"}});
        assert_eq!(selector(p.as_object().unwrap(), false, Path::new("/nowhere")).as_deref(), Some("a"));
    }

    #[test]
    fn ignores_mentions_and_unsafe_names() {
        for (cmd, name) in [
            ("echo cargo test", "a"),
            ("fab test -- echo cargo test", "a"),
            ("fab test -- bash -c 'echo cargo test'", "a"),
            ("fab test -- bash -c 'cargo test; echo done'", "a"),
            ("fab test -- bash -c 'cargo test | tail'", "a"),
            ("fab test -- bash -c \"$SCRIPT\"", "a"),
            ("fab test -- bash -c 'cargo test' extra", "a"),
            ("fab test -- bash -o pipefail -c 'cargo test'", "a"),
            ("bash -c 'cargo test $(echo x)'", "a"),
            ("bash -c 'bash -c \"bash -c cargo\\ test\"'", "a"),
            ("cargo test", "--help"),
            ("cargo test", "a;id"),
        ] {
            let p = json!({"tool_name":"Bash", "tool_input":{"command":cmd}, "error":format!("test {name} ... FAILED")});
            assert_eq!(selector(p.as_object().unwrap(), true, Path::new("/nowhere")), None);
        }
    }
}
