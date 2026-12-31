//! The one bound on a hook answer's text: no answer passes the size at which its harness files it away.
//!
//! THE CURE. [`fit`] runs where a judgment becomes an answer (`HooksDuty::handle_policy`), after every lane has spoken.
//! Notes go out in the order they were written while they fit; the rest wait, whole, in `<front state>/hook-carry/
//! <session>[.<agent>].held.txt` for the session's next prompt or tool answer with room. A note longer than a whole
//! answer goes out in pieces, cut at line ends. An answer that was past the bound counts one friction row
//! ([`GUARD`]), which the friction autopilot files and posts once it repeats.
//!
//! The bound is `hooks.answer_max_chars`, HARNESS=characters rows; a harness with no row has no known bound.

use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde_json::{json, Value};

use crate::effects::ValidatedEffect;
use crate::{Event, Judgment, Object, Verdict};

/// The harness whose hook calls arrive with no adapter.
pub(crate) const CLAUDE: &str = "claude";
/// Default character bound Claude Code keeps of one hook answer's `additionalContext`.
pub(crate) const CLAUDE_MAX_CHARS: usize = 10_000;
/// The guard an answer past its bound is counted under in the friction ledger.
pub const GUARD: &str = "hook-answer";
/// The held notes an answer took: they wait again when it never reached the seat ([`settle`]).
pub(crate) const HELD: &str = "answer_held";

const HELD_SUFFIX: &str = ".held.txt";
/// The most a session's held file is read back at.
const HELD_MAX_BYTES: u64 = 1024 * 1024;

/// The notices that only explain what fleet did to a call, by name and opening. Each is one line, said once in a
/// context and again after a compaction. A line with a fact of its own call (a job, a number, a refusal) is not listed.
const EXPLAINS: [(&str, &str); 1] = [
    ("cv-frozen", "[fleet] `cv search` runs index-only on the hub "),
];
/// The mark a compaction leaves: how many a context has is part of every said mark, so each notice is said anew.
const COMPACTED: &str = "said.compacted.";

/// Leave out of `judgment`'s notes each line of [`EXPLAINS`] this context (the session, or its one helper) has heard.
/// The memory is the `mark_scope_note` record, marked only when the answer is delivered.
pub(crate) fn explain_once(state_root: &Path, event: Event, payload: &Object, judgment: &mut Judgment, after: &mut Vec<ValidatedEffect>) {
    let text = |k: &str| payload.get(k).and_then(Value::as_str).filter(|s| !s.is_empty());
    let (Some(session), agent) = (text("session_id"), text("agent_id")) else { return };
    let mark = |steer: String| ValidatedEffect::from_value(&json!({"op": "mark_scope_note", "args": {"session": session, "agent": agent, "steer": steer}})).ok();
    if event == Event::PostCompact || event == Event::SessionStart && text("source") == Some("compact") {
        after.extend(mark(format!("{COMPACTED}{}", epoch())));
        return;
    }
    let explains = |line: &str| EXPLAINS.iter().find(|(_, opening)| line.starts_with(opening)).map(|(name, _)| *name);
    if !matches!(judgment.verdict, Verdict::Allow { .. }) || !judgment.notes.iter().any(|n| n.lines().any(|l| explains(l).is_some())) {
        return;
    }
    let compactions = crate::facts::lane_stop::scope_count(state_root, session, agent, COMPACTED);
    let mut heard = Vec::new();
    for note in &mut judgment.notes {
        let kept: Vec<&str> = note
            .split('\n')
            .filter(|line| {
                let Some(name) = explains(line) else { return true };
                let steer = format!("said.{compactions}.{name}");
                if heard.contains(&steer) || crate::facts::lane_stop::scope_spent(state_root, session, agent, &steer) {
                    return false;
                }
                after.extend(mark(steer.clone()));
                heard.push(steer);
                true
            })
            .collect();
        *note = kept.join("\n");
    }
    judgment.notes.retain(|n| !n.is_empty());
}

/// Two answers of one session (parallel tool calls) never take or keep the same notes.
static HOLDING: Mutex<()> = Mutex::new(());

/// The characters `harness` keeps of one answer's context; None when the harness has no known bound.
pub(crate) fn limit(override_max: Option<usize>, harness: &str) -> Option<usize> {
    if harness.eq_ignore_ascii_case(CLAUDE) {
        Some(override_max.unwrap_or(CLAUDE_MAX_CHARS)).filter(|n| *n > 0)
    } else {
        None
    }
}

/// A text's length as Claude Code measures it: JavaScript's, UTF-16 units.
pub(crate) fn len(text: &str) -> usize {
    text.encode_utf16().count()
}

fn separator(event: Event) -> usize {
    if event == Event::PreToolUse { 1 } else { 2 }
}

/// An event whose notes leave on its own answer: a prompt, or a tool call's answer. A turn's end is not one, so
/// what a Stop's rules wrote waits in the carry for the next of those to hand over.
fn takes_held(event: Event) -> bool {
    matches!(event, Event::UserPromptSubmit | Event::PostToolUse | Event::PostToolUseFailure)
}

/// Beside a helper's held notes: when an answer took its brief after a compaction, and how often it was told again
/// ([`brief_owed`]).
const BRIEF_SUFFIX: &str = ".brief.json";
/// A brief is told again this often after one compaction, each time only because the last telling is not in the chat.
const AGAIN_MAX: u64 = 2;

fn brief_mark(held: &Path) -> PathBuf {
    let name = held.file_name().map(|n| n.to_string_lossy().trim_end_matches(HELD_SUFFIX).to_owned()).unwrap_or_default();
    held.with_file_name(name + BRIEF_SUFFIX)
}

fn epoch() -> f64 {
    fleetd_infra::time::UtcTimestamp::now().map_or(0.0, |t| t.as_unix_f64())
}

/// SINCE: the helper's start after its compaction. AT: when an answer last took its brief, none while it waits.
fn write_mark(mark: &Path, since: f64, at: Option<f64>, again: u64) {
    let text = json!({"since": since, "at": at, "again": again}).to_string();
    // fail-open-allow: with no mark the brief is told once, as before
    let _ = fleetd_infra::fs::replace_atomic(mark, text.as_bytes(), fleetd_infra::fs::ReplaceOptions { mode: 0o600 });
}

pub(crate) fn brief_owed(state_root: Option<&Path>, event: Event, payload: &Object, arrived: impl Fn(f64, f64) -> Option<bool>) -> bool {
    let Some(held) = state_root.filter(|_| takes_held(event)).and_then(|root| held_path(root, payload)) else { return false };
    let mark = brief_mark(&held);
    if !mark.exists() { return false; }
    // Two calls ending at once: the second reads the mark the first wrote.
    let _holding = HOLDING.lock().unwrap_or_else(|e| e.into_inner());
    let row = marked(&mark);
    // It still waits, or an answer that never left gave it back.
    if read(&held).is_ok_and(|waiting| waiting.iter().any(|n| n.starts_with(crate::history::BRIEF_HEAD))) || row["at"].is_null() && row["since"].is_f64() {
        return false;
    }
    let (since, at, again) = (row["since"].as_f64().unwrap_or(0.0), row["at"].as_f64(), row["again"].as_u64().unwrap_or(0));
    match at.map(|at| arrived(since, at)) {
        Some(None) => false,
        Some(Some(false)) if again < AGAIN_MAX => {
            write_mark(&mark, since, Some(epoch()), again + 1);
            true
        }
        _ => {
            let _ = fs::remove_file(&mark);
            false
        }
    }
}

fn marked(mark: &Path) -> Value {
    // fail-open-allow: no mark, or none that reads: no telling is open
    fleetd_infra::fs::read_no_follow(mark, 4096, false).ok().and_then(|(b, _)| serde_json::from_slice(&b).ok()).unwrap_or(Value::Null)
}

/// An answer that holds a helper's brief opens a telling; the count of tellings stands until the next compaction.
fn told_brief(held: &Path, payload: &Object, said: &[String]) {
    if payload.contains_key("agent_id") && said.iter().any(|n| n.starts_with(crate::history::BRIEF_HEAD)) {
        let mark = brief_mark(held);
        let row = marked(&mark);
        write_mark(&mark, row["since"].as_f64().unwrap_or(0.0), Some(epoch()), row["again"].as_u64().unwrap_or(0));
    }
}

/// The file a session's held notes wait in: its main chain's, or one subagent's own.
fn held_path(state_root: &Path, payload: &Object) -> Option<PathBuf> {
    let text = |k: &str| payload.get(k).and_then(Value::as_str).filter(|s| !s.is_empty());
    let mut key = text("session_id")?.to_owned();
    if let Some(agent) = text("agent_id") {
        key = format!("{key}.{agent}");
    }
    crate::powercompact::fallback::valid_session(&key)
        .then(|| crate::powercompact::fallback::folder(state_root).join(format!("{key}{HELD_SUFFIX}")))
}

fn read(path: &Path) -> std::io::Result<Vec<String>> {
    match fleetd_infra::fs::read_no_follow(path, HELD_MAX_BYTES, false) {
        Ok((bytes, false)) => fleetd_infra::json::decode(&bytes).map_err(std::io::Error::other),
        Ok((_, true)) => Err(std::io::Error::other("held notes past their bound")),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e),
    }
}

fn write(path: &Path, notes: &[String]) -> std::io::Result<()> {
    if notes.is_empty() {
        return match fs::remove_file(path) {
            Err(e) if e.kind() != ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        };
    }
    let bytes = json!(notes).to_string().into_bytes();
    if bytes.len() as u64 > HELD_MAX_BYTES {
        return Err(std::io::Error::other("held notes past their bound"));
    }
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    fleetd_infra::fs::replace_atomic(path, &bytes, fleetd_infra::fs::ReplaceOptions { mode: 0o600 }).map_err(std::io::Error::other)
}

/// `note` in pieces of at most `limit` characters, cut at the last line end inside each (mid-line only when one line is longer).
fn pieces(note: String, limit: usize) -> Vec<String> {
    if note.len() <= limit || len(&note) <= limit {
        return vec![note];
    }
    let (mut out, mut rest) = (Vec::new(), note.as_str());
    while len(rest) > limit {
        let mut used = 0;
        let end = rest
            .char_indices()
            .find(|(_, c)| {
                used += c.len_utf16();
                used > limit
            })
            .map_or(rest.len(), |(at, _)| at.max(1));
        let end = if rest.is_char_boundary(end) { end } else { rest.chars().next().map_or(rest.len(), char::len_utf8) };
        let cut = rest[..end].rfind('\n').filter(|at| *at > 0).unwrap_or(end);
        out.push(rest[..cut].to_owned());
        rest = rest[cut..].strip_prefix('\n').unwrap_or(&rest[cut..]);
    }
    if !rest.is_empty() {
        out.push(rest.to_owned());
    }
    out
}

/// Hold `judgment`'s notes to `limit`, keeping back what does not fit and adding what an earlier answer kept back.
/// `staged` carries planned multi-answer notes (e.g. a compacting helper's lead updates, rules, and verbatim brief):
/// each fits into whatever room `judgment.notes` leaves inside `limit`, and any remainder waits in the same carry file
/// WITHOUT counting as an unexpected `over-limit` friction row.
/// Returns the characters `judgment.notes` alone ran past the bound, 0 when they did not. Without a bound front state
/// root, or when the held file will not read or write, the notes stay as they were and the answer is still counted.
pub(crate) fn fit(state_root: Option<&Path>, event: Event, payload: &Object, judgment: &mut Judgment, staged: Vec<String>, limit: usize) -> (usize, Option<ValidatedEffect>) {
    if !matches!(judgment.verdict, Verdict::Allow { .. }) {
        return (0, None);
    }
    let gap = separator(event);
    let bytes: usize = judgment.notes.iter().map(|n| n.len() + gap).sum();
    let past = if bytes <= limit {
        0
    } else {
        let total: usize = judgment.notes.iter().map(|n| len(n) + gap).sum();
        total.saturating_sub(gap).saturating_sub(limit)
    };
    let all_fit = if staged.is_empty() {
        past == 0
    } else {
        let total: usize = judgment.notes.iter().chain(staged.iter()).map(|n| len(n) + gap).sum();
        total.saturating_sub(gap) <= limit
    };
    let Some(path) = state_root.and_then(|root| held_path(root, payload)) else {
        judgment.notes.extend(staged);
        return (past, None);
    };
    let (takes, renders) = (takes_held(event), event.renders_notes());
    let has_agent = payload.get("agent_id").and_then(Value::as_str).is_some_and(|s| !s.trim().is_empty());
    // A helper's SessionStart (or any SessionStart carrying staged compaction/standing-order notes) has no
    // client-side parent-carry fallback and does not take held notes. Emit `answer_held` with `said` so an
    // undelivered answer (`!delivered` in `settle::answered`) prepends `said` ahead of any overflow in
    // `.held.txt` for the next PostToolUse/UserPromptSubmit; when delivered, `settle` does not run.
    let rollback_said = event == Event::SessionStart && (!staged.is_empty() || has_agent);
    if event == Event::SessionStart && staged.iter().any(|n| n.starts_with(crate::history::BRIEF_HEAD)) {
        if let Some(dir) = path.parent() {
            let _ = fs::create_dir_all(dir);
        }
        write_mark(&brief_mark(&path), epoch(), None, 0);
    }
    let rollback_effect = |notes: &[String]| {
        (!notes.is_empty())
            .then(|| ValidatedEffect::from_value(&json!({"op": HELD, "args": {"file": path.to_string_lossy(), "said": notes}})).ok())
            .flatten()
    };
    // Nothing to cap and nothing to hand over: an event with nothing to hold writes nothing and touches no lock. A
    // note that fits is already what its answer renders; what waits is handed over only by an event that takes it.
    if past == 0 && all_fit && (renders || (judgment.notes.is_empty() && staged.is_empty())) && !(takes && path.exists()) {
        judgment.notes.extend(staged);
        told_brief(&path, payload, &judgment.notes);
        let effect = rollback_said.then(|| rollback_effect(&judgment.notes)).flatten();
        return (0, effect);
    }
    let _holding = HOLDING.lock().unwrap_or_else(|e| e.into_inner());
    let Ok(waiting) = read(&path) else {
        judgment.notes.extend(staged);
        return (past, None);
    };
    // A bound lowered since a note was held would leave it longer than any answer, and everything behind it unsaid.
    let waiting: Vec<String> = waiting.into_iter().flat_map(|note| pieces(note, limit)).collect();
    let (mut said, mut held, mut used) = (Vec::new(), Vec::new(), 0usize);
    let mut add = |note: String, blocked: &mut bool| {
        let size = len(&note) + if said.is_empty() { 0 } else { gap };
        if *blocked || used + size > limit {
            *blocked = true;
            return Err(note);
        }
        used += size;
        said.push(note);
        Ok(())
    };
    for note in judgment.notes.iter().chain(staged.iter()) {
        // A piece waits behind the pieces before it, never ahead of them. An answer that renders no context (a turn's end)
        // spends nothing of `said`: EVERY piece of its note waits, so no piece is consumed and lost beside its own
        // remainder.
        let mut blocked = !renders;
        held.extend(pieces(note.clone(), limit).into_iter().filter_map(|piece| add(piece, &mut blocked).err()));
    }
    let (mut blocked, mut taken) = (!takes, Vec::new());
    // What waits first is what waited before: the older notes ahead of this answer's own, in the order written.
    let mut still = Vec::new();
    for note in waiting {
        match add(note.clone(), &mut blocked) {
            Ok(()) => taken.push(note),
            Err(note) => still.push(note),
        }
    }
    // A call asked again after its answer was lost holds the same notes a second time.
    held.retain(|note| !still.contains(note));
    still.extend(held);
    if write(&path, &still).is_err() {
        judgment.notes.extend(staged);
        return (past, None);
    }
    // An answer that renders no context leaves its notes on itself: stderr is where its harness reads them.
    if renders {
        judgment.notes = said;
        told_brief(&path, payload, &judgment.notes);
    }
    let effect = if !taken.is_empty() {
        rollback_effect(&taken)
    } else if rollback_said && renders {
        rollback_effect(&judgment.notes)
    } else {
        None
    };
    (past, effect)
}

/// An answer that never reached the seat gives back the held notes it took (or undelivered SessionStart
/// notes), ahead of what waits.
pub(crate) fn settle(state_root: &Path, effect: &ValidatedEffect) {
    let Some(path) = effect.args.get("file").and_then(Value::as_str).map(PathBuf::from) else { return };
    if path.parent() != Some(crate::powercompact::fallback::folder(state_root).as_path()) {
        return;
    }
    let mut notes: Vec<String> =
        effect.args.get("said").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).map(str::to_owned).collect();
    if notes.is_empty() {
        return;
    }
    let head_len = notes.len();
    let _holding = HOLDING.lock().unwrap_or_else(|e| e.into_inner());
    if let Ok(mut waiting) = read(&path) {
        waiting.retain(|w| !notes.contains(w));
        notes.extend(waiting);
        while notes.len() > head_len && json!(&notes).to_string().len() as u64 > HELD_MAX_BYTES {
            notes.pop();
        }
        let _ = write(&path, &notes);
    }
}

/// The friction row an answer past its bound is counted by; the friction autopilot files and posts a cause that repeats.
pub(crate) fn counted(event: Event, payload: &Object) -> Option<ValidatedEffect> {
    ValidatedEffect::from_value(&json!({
        "op": "friction_record",
        "args": {
            "guard": GUARD,
            "reason": format!("over-limit.{}", event.as_str()),
            "session": payload.get("session_id").and_then(Value::as_str),
            "facts": {},
        },
    }))
    .ok()
}

/// `lane` without the lines `said` already holds; "" when only its own `[fleet ...]` footers are left.
pub(crate) fn unsaid(lane: &str, said: &str) -> String {
    let said: std::collections::HashSet<&str> = said.lines().collect();
    let left: Vec<&str> = lane.lines().filter(|l| !said.contains(l)).collect();
    if left.iter().all(|l| l.trim().is_empty() || l.starts_with("[fleet")) {
        return String::new();
    }
    left.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn payload(session: &str) -> Object {
        json!({"session_id": session}).as_object().unwrap().clone()
    }

    fn judged(notes: &[&str]) -> Judgment {
        Judgment { verdict: Verdict::Allow { updated_input: None }, notes: notes.iter().map(|n| (*n).to_owned()).collect() }
    }

    fn root(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("g5-answer-limit-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    /// What does not fit waits whole and in order, and the next answers with room say it once.
    #[test]
    fn notes_past_the_bound_wait_whole_for_the_next_answer_with_room() {
        let d = root("wait");
        let (a, b, c) = ("a".repeat(60), "b".repeat(60), "c".repeat(20));
        let mut j = judged(&[&a, &b, &c]);
        let (past, effect) = fit(Some(&d), Event::UserPromptSubmit, &payload("s-1"), &mut j, Vec::new(), 100);
        assert_eq!((past, j.notes, effect.is_none()), (44, vec![a, c], true));
        let mut start = judged(&["start"]);
        fit(Some(&d), Event::SessionStart, &payload("s-1"), &mut start, Vec::new(), 100);
        assert_eq!(start.notes, ["start"], "a start takes nothing that waits");
        let mut other = judged(&["x"]);
        fit(Some(&d), Event::UserPromptSubmit, &payload("s-2"), &mut other, Vec::new(), 100);
        assert_eq!(other.notes, ["x"], "another session's notes stay its own");
        let mut next = judged(&["y"]);
        let (past, effect) = fit(Some(&d), Event::PostToolUse, &payload("s-1"), &mut next, Vec::new(), 100);
        assert_eq!((past, next.notes), (0, vec!["y".to_owned(), b.clone()]));
        // The answer never left: its held note waits again.
        settle(&d, &effect.expect("it took a held note"));
        let mut again = judged(&[]);
        fit(Some(&d), Event::UserPromptSubmit, &payload("s-1"), &mut again, Vec::new(), 100);
        assert_eq!(again.notes, [b]);
        let mut last = judged(&[]);
        fit(Some(&d), Event::UserPromptSubmit, &payload("s-1"), &mut last, Vec::new(), 100);
        assert!(last.notes.is_empty(), "said once");
        let _ = fs::remove_dir_all(&d);
    }

    // danger: lost-data: planned multi-answer staging must hold overflow without false over-limit friction while keeping real overflows counted
    #[test]
    fn staged_notes_fill_room_and_wait_without_counting_past_while_unstaged_overflow_still_counts() {
        let d = root("staged");
        let mut start = judged(&["chat"]);
        let staged = vec!["L".repeat(40), "R".repeat(40), "B".repeat(50)];
        let (past, effect) = fit(Some(&d), Event::SessionStart, &payload("s-staged"), &mut start, staged.clone(), 100);
        assert_eq!(past, 0, "staged overflow must not count as over-limit");
        assert!(effect.is_some(), "staged SessionStart emits rollback effect for undelivered said notes");
        assert_eq!(start.notes, vec!["chat".to_owned(), staged[0].clone(), staged[1].clone()]);
        let mut tool = judged(&[]);
        let (past2, _) = fit(Some(&d), Event::PostToolUse, &payload("s-staged"), &mut tool, Vec::new(), 100);
        assert_eq!((past2, tool.notes), (0, vec![staged[2].clone()]));

        // Real unstaged overflow on SessionStart still returns past > 0 and emits no rollback for a plain main seat.
        let mut unexpected = judged(&[&"U".repeat(120)]);
        let (past_real, effect_real) = fit(Some(&d), Event::SessionStart, &payload("s-real"), &mut unexpected, Vec::new(), 100);
        assert_eq!(past_real, 20, "unexpected unstaged overflow must still be counted");
        assert!(effect_real.is_none(), "main-seat SessionStart without staged notes uses carry.go on miss");
        let _ = fs::remove_dir_all(&d);
    }

    /// A bound lowered later still lets a held note out, and a call asked again after a lost answer holds nothing twice.
    #[test]
    fn a_lowered_bound_and_a_repeated_call_neither_block_nor_double_what_waits() {
        let d = root("edges");
        let (first, long) = ("a".repeat(90), format!("{}\n{}", "b".repeat(40), "c".repeat(40)));
        for _ in 0..2 {
            fit(Some(&d), Event::UserPromptSubmit, &payload("s-1"), &mut judged(&[&first, &long]), Vec::new(), 100);
        }
        let mut heard = Vec::new();
        for _ in 0..4 {
            let mut j = judged(&[]);
            fit(Some(&d), Event::UserPromptSubmit, &payload("s-1"), &mut j, Vec::new(), 50);
            heard.extend(j.notes);
        }
        assert_eq!(heard.join("\n"), long);
        let _ = fs::remove_dir_all(&d);
    }

    /// One note longer than an answer goes out in pieces at line ends, no character lost, measured as JavaScript measures.
    #[test]
    fn a_note_longer_than_an_answer_goes_out_in_pieces() {
        let d = root("pieces");
        let note = (0..12).map(|i| format!("line {i} \u{1F600} end")).collect::<Vec<_>>().join("\n");
        let mut j = judged(&[&note]);
        assert!(fit(Some(&d), Event::UserPromptSubmit, &payload("s-1"), &mut j, Vec::new(), 50).0 > 0);
        let mut heard = j.notes;
        for _ in 0..12 {
            let mut j = judged(&[]);
            fit(Some(&d), Event::UserPromptSubmit, &payload("s-1"), &mut j, Vec::new(), 50);
            assert!(len(&j.notes.join("\n\n")) <= 50);
            heard.extend(j.notes);
        }
        assert_eq!(heard.join("\n"), note);
        assert_eq!(pieces("\u{1F600}\u{1F600}".into(), 1).concat(), "\u{1F600}\u{1F600}", "a character is never split");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn a_lane_leaves_out_the_lines_already_said() {
        assert_eq!(unsaid("A one\nB two\n[fleet] full text", "head\nA one"), "B two\n[fleet] full text");
        assert_eq!(unsaid("A one\n[fleet] full text", "A one\nB two"), "");
    }

    fn helper_payload(session: &str, agent: &str) -> Object {
        json!({"session_id": session, "agent_id": agent, "source": "compact"}).as_object().unwrap().clone()
    }

    fn run_answered(state_root: &Path, event: Event, payload: &Object, effect: Option<ValidatedEffect>, delivered: bool) {
        let settings = std::collections::BTreeMap::new();
        let env = crate::settle::record::Env { global_dir: state_root, state_root, settings: &settings, home: None };
        let settlement = crate::settle::Settlement {
            call_id: "c-helper".into(),
            event,
            payload: payload.clone().into(),
            stderr: String::new(),
            action: String::new(),
            exit: 0,
            denied: false,
            at: 1_800_000_000.0,
            after: effect.into_iter().collect(),
            friction: Default::default(),
            chat_name: None,
            chat_dir: None,
            canonical: None,
            held_notes: Vec::new(),
        };
        crate::settle::answered(&env, &settlement, delivered, std::time::Duration::from_millis(1));
    }

    // danger: lost-data: if a helper's SessionStart(compact) misses delivery, its standing orders in `said` must not drop while overflow stays in `.held.txt`
    #[test]
    fn undelivered_session_start_helper_orders_prepend_ahead_of_overflow_for_next_tool() {
        let d = root("helper-undelivered");
        let p = helper_payload("s-helper", "a212843cf19d39e08");
        let (banner, orders, lead_tail, brief) = ("banner".to_owned(), "O".repeat(70), "L".repeat(60), "B".repeat(60));
        let mut start = judged(&[&banner]);
        let (past, effect) = fit(
            Some(&d),
            Event::SessionStart,
            &p,
            &mut start,
            vec![orders.clone(), lead_tail.clone(), brief.clone()],
            100,
        );
        assert_eq!(past, 0);
        assert_eq!(start.notes, vec![banner.clone(), orders.clone()]);
        assert!(effect.is_some(), "SessionStart helper notes must emit answer_held rollback effect");
        // Client timed out before delivery: settle runs with delivered=false and prepends said ahead of overflow.
        run_answered(&d, Event::SessionStart, &p, effect, false);

        let mut tool1 = judged(&[]);
        fit(Some(&d), Event::PostToolUse, &p, &mut tool1, Vec::new(), 100);
        assert_eq!(tool1.notes, vec![banner, orders], "standing orders must stand FIRST on next PostToolUse");

        let mut tool2 = judged(&[]);
        fit(Some(&d), Event::PostToolUse, &p, &mut tool2, Vec::new(), 100);
        assert_eq!(tool2.notes, vec![lead_tail], "overflow follows standing orders in order");

        let mut tool3 = judged(&[]);
        fit(Some(&d), Event::PostToolUse, &p, &mut tool3, Vec::new(), 100);
        assert_eq!(tool3.notes, vec![brief]);

        let mut tool4 = judged(&[]);
        fit(Some(&d), Event::PostToolUse, &p, &mut tool4, Vec::new(), 100);
        assert!(tool4.notes.is_empty(), "delivered once, no duplicates");
        let _ = fs::remove_dir_all(&d);
    }

    // danger: lost-data: when a helper's SessionStart(compact) IS delivered, said notes must NOT duplicate into `.held.txt` and crowd out held overflow
    #[test]
    fn delivered_session_start_helper_orders_do_not_duplicate_into_held() {
        let d = root("helper-delivered");
        let p = helper_payload("s-helper", "a212843cf19d39e08");
        let (banner, orders, lead_tail, brief) = ("banner".to_owned(), "O".repeat(70), "L".repeat(60), "B".repeat(60));
        let mut start = judged(&[&banner]);
        let (past, effect) = fit(
            Some(&d),
            Event::SessionStart,
            &p,
            &mut start,
            vec![orders.clone(), lead_tail.clone(), brief.clone()],
            100,
        );
        assert_eq!(past, 0);
        assert_eq!(start.notes, vec![banner, orders]);
        assert!(effect.is_some());
        run_answered(&d, Event::SessionStart, &p, effect, true);

        let mut tool1 = judged(&[]);
        fit(Some(&d), Event::PostToolUse, &p, &mut tool1, Vec::new(), 100);
        assert_eq!(tool1.notes, vec![lead_tail], "delivered standing orders must not repeat on PostToolUse");

        let mut tool2 = judged(&[]);
        fit(Some(&d), Event::PostToolUse, &p, &mut tool2, Vec::new(), 100);
        assert_eq!(tool2.notes, vec![brief]);

        let mut tool3 = judged(&[]);
        fit(Some(&d), Event::PostToolUse, &p, &mut tool3, Vec::new(), 100);
        assert!(tool3.notes.is_empty());
        let _ = fs::remove_dir_all(&d);
    }

    // danger: lost-data: even when all helper SessionStart(compact) notes fit within limit (fast path), an undelivered answer must roll them into `.held.txt`
    #[test]
    fn undelivered_session_start_helper_orders_that_all_fit_still_roll_back_to_held() {
        let d = root("helper-fit-all");
        let p = helper_payload("s-helper-fit", "a212843cf19d39e08");
        let (banner, orders, brief) = ("banner".to_owned(), "O".repeat(30), "B".repeat(30));

        // Delivered fast path: no `.held.txt` written.
        let mut ok_start = judged(&[&banner]);
        let (past_ok, eff_ok) = fit(Some(&d), Event::SessionStart, &p, &mut ok_start, vec![orders.clone(), brief.clone()], 100);
        assert_eq!(past_ok, 0);
        assert_eq!(ok_start.notes, vec![banner.clone(), orders.clone(), brief.clone()]);
        assert!(eff_ok.is_some());
        run_answered(&d, Event::SessionStart, &p, eff_ok, true);
        let mut no_dup = judged(&[]);
        fit(Some(&d), Event::PostToolUse, &p, &mut no_dup, Vec::new(), 100);
        assert!(no_dup.notes.is_empty(), "delivered fast-path SessionStart must not populate .held.txt");

        // Undelivered fast path: settle writes said into `.held.txt` for the next PostToolUse.
        let mut miss_start = judged(&[&banner]);
        let (past_miss, eff_miss) = fit(Some(&d), Event::SessionStart, &p, &mut miss_start, vec![orders.clone(), brief.clone()], 100);
        assert_eq!(past_miss, 0);
        assert!(eff_miss.is_some());
        run_answered(&d, Event::SessionStart, &p, eff_miss, false);
        let mut next_tool = judged(&[]);
        fit(Some(&d), Event::PostToolUse, &p, &mut next_tool, Vec::new(), 100);
        assert_eq!(next_tool.notes, vec![banner, orders, brief]);
        let _ = fs::remove_dir_all(&d);
    }
}
