//! The record is the one `ownerproof` proves a quote against, held once ([`crate::ackop_cache::owner_prompts`]). A prompt counts only when
//! the record says he alone typed it, it is not private, not withdrawn, and does not read as an agent's text put into a pane
//! ([`his_own`]). What he pasted or quoted helps to FIND a prompt, since he often answers under a quote of the question, and is never
//! shown as his.
//!
//! His yes covers a KIND of question more often than its words, so [`ASKED_BEFORE_KINDS`] points from a kind to the record he spoke on
//! it in ([`pointers`]). A pointer grants nothing: what he granted is `compaction.standing_grant_records`, read by the same reader.
//!
//! His words are shown; a yes to one of a kind covers the next of that kind, except money, logins, public posts or
//! releases beyond his standing words, and deleting what cannot come back. A lookup that fails or runs late lets the
//! row go with no note; `fleet asks add` says "not checked" and takes the card.

use crate::ackop_cache::{owner_prompts, withdrawn, OwnerPrompt, OwnerPrompts};
use crate::ownerproof::{clean, holds_word, minute, names_him, owner_label, setting, AROUND, ID_SHOWN};
use crate::render::launder;
use crate::settings::Settings;
use fleetd_infra::ownerwords::{excerpt, fold, fold_char, lower_in_place, strip_pasted_with, STOP};
use fleetd_infra::regex::{python, Regex};
use fleetd_infra::shell::is_py_space;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Mutex, OnceLock};
use std::time::Duration;

/// Words any two of his prompts share, so a question is not matched on them (compared by [`stem`]).
const COMMON: &str = "\
    one two three four five six seven eight nine ten first second last next new old good bad right wrong same \
    different thing things something anything nothing everything everyone someone anyone nobody person people \
    people's man day days week month year hour hours minute minutes time times today tonight tomorrow yesterday \
    morning evening night noon late early soon ago once again still already yet ever never always often usually \
    really actually maybe perhaps please thank thanks sorry sure say says said saying tell told telling ask asked \
    asking asks answer answered answers question questions know knows known think thinks thought see sees seen saw \
    look looks looking find finds found take takes taken took give gives given gave put puts keep keeps kept go goes \
    gone going went come comes came coming want wants wanted need needs needed use uses used using work works worked \
    working do doing done run runs ran running start starts started starting stop stops stopped show shows shown try \
    tries tried help helps call calls called send sent sends turn turned stand stands stood stay stays leave leaves \
    left hold holds held wait waits waiting move moves moved bring brings brought happen happens happened become self \
    himself itself yourself themselves whoever whether while until since after before during between against without \
    within through back away down up around near above below much many less least enough every another whole part \
    parts half full empty big small large little long short high low free open closed close ready live clean true \
    false yes no not note line lines word words row rows page list step steps way ways place side end ends point case \
    kind kinds sort reason reasons fact facts number numbers name names named idea plan message messages chat reply \
    lead agent agents claude fleet owner seat seats task lane decide decided decision decisions mission control \
    standing act fyi yield status urgent hurry card cards contact proposed instead exactly because though however \
    therefore also like just only even quite rather either neither other others";
/// Words of a ruling: a prompt that holds one answers a question more often than one that does not.
const RULING: &[&str] = &[
    "yes", "no", "always", "never", "stop", "dont", "don't", "should", "shouldn't", "feel free", "authorized", "go ahead", "approve",
    "approved", "approves", "you can", "do it", "canonically", "i want", "we want", "love to", "pls", "please", "why does", "why do",
    "why is", "why would",
];
/// A model's name inside a seat's name: a prompt that opens with such a name was sent by that seat.
const MODELS: &[&str] = &["claude", "codex", "grok", "neon", "glm", "qwen", "expert", "flash", "next", "ai", "fable"];
/// What a terminal draws and nobody types: a prompt that holds one is a pane copied whole.
const DRAWN: &[char] = &['\u{25cf}', '\u{23bf}', '\u{276f}', '\u{2500}', '\u{2502}', '\u{253c}', '\u{2237}', '\u{23f5}', '\u{256d}', '\u{256e}', '\u{256f}', '\u{2570}'];
/// A quoted span of this many words or more is somebody's text; a shorter one is a term he names.
const QUOTED_WORDS: usize = 4;
/// Fewer words of his own than this say nothing on their own.
const LEAST_WORDS: usize = 3;
/// A prompt that shares one word with the question is not about it.
const LEAST_SHARED: usize = 2;
/// How the score weighs a word (BM25's k and b), the most one rare word counts, and what a question's own sentence,
/// a ruling word and age add or take.
const K: f64 = 1.0;
const B: f64 = 0.45;
const RARE_MOST: f64 = 5.5;
const ASKING: f64 = 1.6;
const RULED: f64 = 1.35;
const AGED_SHARE: f64 = 0.4;
const AGED_DAYS: f64 = 60.0;
/// Lookups running at once: past it one more is not started, so a disk that hangs holds a few threads and no more.
const RUNNING_MOST: usize = 4;
/// The shared words a hit names.
const SHARED_SHOWN: usize = 5;
/// How much of the sentence that hands over the question a note repeats.
const SENTENCE_CHARS: usize = 160;

static INDEX: Mutex<Option<Index>> = Mutex::new(None);
static RUNNING: AtomicUsize = AtomicUsize::new(0);

/// Who asks: the settings' root, the root of the seat register, and the seat (its family decides whether it is shown his words).
/// `limit` overrides the default [`LIMIT_MS`] wait bound when set (product callers pass `None`, keeping 400 ms; tests that do
/// not prove the timeout pass a higher bound so a loaded machine does not turn an answer into `NotChecked`).
#[derive(Clone)]
pub struct Asker {
    pub global: PathBuf,
    pub seats: PathBuf,
    pub seat: Option<String>,
    pub limit: Option<Duration>,
}

pub enum Found {
    /// The lines that show his earlier words, and the ids of their records. A pointer: no door holds a question on it.
    Said { lines: String, ids: Vec<String> },
    Nothing,
    /// His record is not there: he has said nothing yet, and a door says no word of it.
    NoRecord,
    NotChecked(String),
}

fn words(settings: &Settings, key: &str) -> Vec<String> {
    setting(settings, key).as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_string).collect()
}

/// Whether the asked-before lookup doors are enabled.
const ASKED_BEFORE_ENABLED: bool = true;

/// Whether the two doors look at all.
pub fn enabled(_global: &Path) -> bool {
    ASKED_BEFORE_ENABLED
}

/// A row addressed to an agent never counts, however it is worded: an @mention that is not one of the owner's names
/// is a teammate's, and a row that names no one at all goes to no one in particular. What counts is a row that
/// @mentions one of the owner's names (it names him), or a row that does not @mention any seat (a room row, or a
/// direct message, whose addressee is the reader, not a named agent). The owner's own names come from
/// `chat.owner_names`; a row whose only @mention is a teammate is never his, even when its words also hold his
/// name.
fn addressed_to_owner(text: &str, owners: &[String]) -> bool {
    let mentions = crate::post::extract_mentions(text);
    if mentions.is_empty() {
        return true; // no seat named: a room row or a DM, whose addressee is the reader
    }
    // A broadcast row (@all, @fleet, @everyone) goes to everyone, including the owner.
    if mentions.iter().any(|m| crate::address::is_broadcast(&format!("@{m}"))) {
        return true;
    }
    mentions.iter().any(|m| owners.iter().any(|o| m.eq_ignore_ascii_case(o)))
}

/// Standing rule named after the owner's earlier words in asked-before notes.
const ASKED_BEFORE_RULE: &str = "premise:never-manufacture-an-owner-gate-for-your-own-job";
/// Regex patterns matching a sentence that hands the owner a question.
const QUESTION_PATTERNS: &[&str] = &[
    r"\bquestions? (?:for|to) {owner}\b",
    r"\b{owner} (?:must|has to|needs to|should) (?:decide|answer|choose|approve|rule|say)\b",
    r"\bneeds? {owner}'s (?:\w+ )?(?:yes|word|answer|decision|ok|approval|call|go)\b",
    r"\b(?:yes|answer|decision|approval|word|go) (?:is )?needed from {owner}\b",
    r"\[owner decision\]",
    r"\bwaits? (?:for|on) {owner}\b",
    r"\bwaiting (?:for|on) {owner}\b",
    r"\bheld for {owner}\b",
    r"\buntil (?:{owner}|he) (?:answers|decides|says|has spoken|has decided)\b",
    r"\b(?:card|decision) for {owner}\b",
    r"\bline for {owner}'s (?:yes|word)\b",
    r"\b(?:is|are|stays?) {owner}(?:'s)? (?:call|decision|to decide|to choose|to answer)\b",
    r"\bfor {owner} to (?:decide|answer|choose|approve)\b",
    r"\b{owner}'s yes is (?:open|missing)\b",
    r"\bask {owner} (?:whether|if|once)\b",
    r"\bperhaps for {owner}\b",
    r"\b{owner}[,:] (?:ok|may|can|could|should|shall|do|does|is|are|which|what|who|where|when|how|would|will)\b[^?]*\?",
];
/// Regex patterns matching a pane line that puts a question to the owner ("you").
const PANE_PATTERNS: &[&str] = &[
    r"(?:^|[:,|*-] ?|\b(?:and|or|so|then),? )(?:may|can|should|shall) (?:i|we|fleet|[a-z]+-[a-z-]+)\b[^?]*\?",
    r"(?:^|[:*|] ?)should [^?]*\?",
    r"\b(?:(?:question|decision|thing) for you|your (?:call|decision))\b[^?]*\?",
    r"\b(?:do|would) you (?:want|prefer|like)\b[^?]*\?",
    r"\bwant me to\b[^?]*\?",
    r"\bok(?:ay)? (?:to|if)\b[^?]*\?",
    r"\bis (?:that|this|it) ok\b[^?]*\?",
];
/// Prefixes marking a prompt composed by an agent rather than the owner.
const AGENT_OPENERS: &[&str] = &[
    "from the fleet lead",
    "from the lead",
    "from fleet lead",
    "from lead",
    "you are ",
    "now is 20",
    "typed by",
    "your task",
    "your job",
    "your brief",
    "your beacon",
    "seat-manager",
];

/// The rule a note names after his words: what a seat decides itself, and what stays his.
pub fn rule(global: &Path) -> String {
    let settings = Settings::new(global);
    format!(
        "Read what he said, then decide by the standing rules ({}); if that settles it, name the record and do not ask him again. \
         Money, buying, logins, passwords, public pushes and posts beyond his standing words, deleting what cannot come back and his own \
         ~/.claude/settings.json are still {}'s to answer.",
        ASKED_BEFORE_RULE, owner_label(&settings)
    )
}

/// The note for a seat about to send `text` by the shell act `act`, with a key that is the question's own: None when it hands
/// the owner no question, or the lookup has no answer in its time: a note that only says so teaches the writer nothing.
pub fn note(asker: &Asker, act: &str, text: &str, most: Option<Duration>) -> Option<(String, String)> {
    let settings = Settings::new(&asker.global);
    const SHELL_ACTS: &[&str] = &[
        "fleet chat post",
        "fleet chat dm",
        "fleet dm",
        "fleet chat reply",
        "fleet chat meld",
        "fab task comment",
    ];
    if !enabled(&asker.global) || !SHELL_ACTS.iter().any(|a| holds_word(act, a)) {
        return None;
    }
    let owners = crate::postop::owner_names(&settings);
    if !addressed_to_owner(text, &owners) {
        return None;
    }
    let named: Vec<String> = QUESTION_PATTERNS.iter().map(|s| (*s).to_owned()).collect();
    let sentence = fleetd_infra::owner_wait::hands_a_question(text, &owners, &named)?;
    let said = match look_for(asker, text, most, true) {
        Found::Said { lines, .. } => lines,
        Found::Nothing => "  No earlier words of his found on it.".to_string(),
        Found::NoRecord | Found::NotChecked(_) => return None,
    };
    Some(told(asker, &settings, "this hands", &sentence, &said))
}

/// The note on `sentence` with the key that is the question's own.
fn told(asker: &Asker, settings: &Settings, what: &str, sentence: &str, said: &str) -> (String, String) {
    let head = format!("[fleet asked-before] {what} {} a question: \"{}\"", owner_label(settings), launder(&excerpt(sentence, 0, SENTENCE_CHARS)));
    let key = fleetd_infra::crypto::sha256_hex(sentence.to_lowercase().as_bytes())[..16].to_string();
    (key, format!("{head}\n{said}\n  {}", rule(&asker.global)))
}

/// The questions a text of one turn is read for, at the most.
const TURN_QUESTIONS: usize = 3;
/// A line of fewer words than this is looked up with the line before it.
const SAYS_WHAT: usize = 8;

/// The notes for a seat whose turn ended on `text`, the words the owner reads in its pane: one for each question put to him there
/// that his record holds earlier words near. A line is read by `PANE_PATTERNS`, where "you" is him, and by
/// `QUESTION_PATTERNS` when it asks (a line that only says what waits on him is a status).
pub fn turn_notes(asker: &Asker, text: &str) -> Vec<(String, String)> {
    let settings = Settings::new(&asker.global);
    let pane: Vec<String> = PANE_PATTERNS.iter().map(|s| (*s).to_owned()).collect();
    let named: Vec<String> = QUESTION_PATTERNS.iter().map(|s| (*s).to_owned()).collect();
    if !enabled(&asker.global) || pane.is_empty() || !text.contains('?') {
        return Vec::new();
    }
    let owners = crate::postop::owner_names(&settings);
    let mut fenced = false;
    let (mut asked, mut before): (Vec<(String, String)>, &str) = (Vec::new(), "");
    for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
        // "OK to do that?" says nothing of what: the line before it does.
        let about = if line.split_whitespace().count() < SAYS_WHAT { format!("{before} {line}") } else { line.to_string() };
        before = line;
        if line.starts_with("```") {
            fenced = !fenced;
        }
        if fenced || line.starts_with('>') || !line.contains('?') {
            continue;
        }
        let question = fleetd_infra::owner_wait::question_in(line, &owners, &pane)
            .or_else(|| fleetd_infra::owner_wait::hands_a_question(line, &owners, &named).filter(|s| s.contains('?')));
        asked.extend(question.filter(|q| !asked.iter().any(|(a, _)| a == q)).map(|q| (q, about)));
    }
    asked.truncate(TURN_QUESTIONS);
    let notes = asked.iter().filter_map(|(sentence, about)| match look_for(asker, about, None, true) {
        Found::Said { lines, .. } => {
            let said = format!("{lines}\n  If one of these answers it: decide and say so, or take the question back in your next text. If he has answered since, go by that.");
            Some(told(asker, &settings, "your last text puts to", sentence, &said))
        }
        Found::Nothing | Found::NoRecord | Found::NotChecked(_) => None,
    });
    notes.collect()
}

/// His earlier words nearest to `text`. It answers within [`LIMIT_MS`] (or `most`, when that is less), whatever the disk
/// does: the read runs on a thread of its own, and one that comes late still leaves the index ready for the next.
pub fn look(asker: &Asker, text: &str, most: Option<Duration>) -> Found {
    look_for(asker, text, most, false)
}

/// Reads his record and builds its index on a thread of its own, so the first question after a start is answered in its time.
pub fn warm(global: PathBuf) {
    let run = move || {
        let settings = Settings::new(&global);
        let Some(now) = fleetd_infra::time::UtcTimestamp::now().map(|t| t.unix_parts().0) else { return };
        let _ = fleetd_infra::dutyio::fold("asked-before-warm", || search(&Asker { seats: global.clone(), global, seat: None, limit: None }, &settings, "", now, true));
    };
    let _ = std::thread::Builder::new().name("asked-before-warm".into()).spawn(run);
}

/// Test-only scoped env override (`FLEETD_TEST_ASKED_BEFORE_LIMIT_MS`) for integration tests that go through a duty
/// instead of constructing [`Asker`] directly. Compiles to a no-op outside `test` / `test-support`.
fn test_limit(global: &Path) -> Option<Duration> {
    let mut env = std::collections::BTreeMap::new();
    fleetd_infra::scoped_env::apply(global, &mut env);
    env.get("FLEETD_TEST_ASKED_BEFORE_LIMIT_MS")
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|&ms| ms > 0)
        .map(Duration::from_millis)
}

/// [`look`], and with `general` the kinds that are for every question no other kind is for.
fn look_for(asker: &Asker, text: &str, most: Option<Duration>, general: bool) -> Found {
    let settings = Settings::new(&asker.global);
    const LIMIT_MS: u64 = 400;
    let limit = asker.limit.or_else(|| test_limit(&asker.global)).unwrap_or_else(|| Duration::from_millis(LIMIT_MS));
    let limit = most.map_or(limit, |m| m.min(limit));
    struct Slot;
    impl Drop for Slot {
        fn drop(&mut self) {
            RUNNING.fetch_sub(1, Ordering::SeqCst);
        }
    }
    let slot = Slot;
    if RUNNING.fetch_add(1, Ordering::SeqCst) >= RUNNING_MOST {
        return Found::NotChecked(format!("{RUNNING_MOST} lookups already run"));
    }
    let (tx, rx) = mpsc::channel();
    let (asker, text) = (asker.clone(), text.to_string());
    let Some(now) = fleetd_infra::time::UtcTimestamp::now().map(|t| t.unix_parts().0) else {
        return Found::NotChecked("the clock does not read".into());
    };
    let run = move || {
        let found = fleetd_infra::dutyio::fold("asked-before", || search(&asker, &settings, &text, now, general));
        // Free before the answer goes out, or a caller that asks again at once can find its own last lookup still counted.
        drop(slot);
        let _ = tx.send(found);
    };
    if let Err(e) = std::thread::Builder::new().name("asked-before".into()).spawn(run) {
        return Found::NotChecked(format!("no thread: {e}"));
    }
    match rx.recv_timeout(limit) {
        Ok(Ok(found)) => found,
        Ok(Err(why)) => Found::NotChecked(why),
        Err(mpsc::RecvTimeoutError::Timeout) => Found::NotChecked(format!("no answer within {} ms", limit.as_millis())),
        Err(mpsc::RecvTimeoutError::Disconnected) => Found::NotChecked("the lookup ended without an answer".into()),
    }
}

/// Standing kind-to-record pointers ("record id | which part | kind | what it does not cover | pattern").
const ASKED_BEFORE_KINDS: &[&str] = &[
    r"ed00f10b-dc65-4e21-ae9b-89f643f833a2 | his answer 2 | a limit that only holds back our own work | a limit on spending, or one that guards logins or outside users' data | \b(?:take|lift|raise|remove|drop)\b[^.?!]{0,30}\b(?:limit|cap|ceiling)\b|\b(?:limit|cap|ceiling)\b[^.?!]{0,60}\b(?:come off|go away|be (?:raised|lifted|removed|higher))\b",
    r"ed00f10b-dc65-4e21-ae9b-89f643f833a2 | his answer 3 | which faults need a test | tests that guard money, logins, secrets, lost data, refusals, reverts, releases or a fault that reached people | \bnew tests? for (?:every|each)\b|\bfailing tooth\b|\btests? (?:grow|grew)\b|\bneeds? a (?:failing )?test\b",
    r"ed00f10b-dc65-4e21-ae9b-89f643f833a2 | his answer 6 | whether agents may change settings that hold up work | settings that spend money, open a login, publish, or remove a guard whose failure would not show | \bsettings?\b[^.?!]{0,80}\bagents?\b[^.?!]{0,30}\bchang|\bagents?\b[^.?!]{0,60}\bchang\w*\b[^.?!]{0,40}\bsettings?\b",
    r"ed00f10b-dc65-4e21-ae9b-89f643f833a2 | the whole message | work held back for his answer while he is away | what cannot be undone | ",
];

/// What [`ASKED_BEFORE_KINDS`] says of `text`: for each kind it is of, that he spoke on it, when, and
/// where to read it. None of his words is repeated: one message answers several kinds, and is read whole or not at all. An
/// entry is "record id | which part | kind | what it does not cover | pattern"; one with no pattern is for a question of no other
/// kind, asked with `general`. An id that does not prove to be a message he typed himself (withdrawn, changed, another's) gives nothing.
fn pointers(asker: &Asker, settings: &Settings, text: &str, general: bool, show: usize) -> (Vec<String>, Vec<String>) {
    let flat = fold(text);
    let entries: Vec<[String; 5]> = ASKED_BEFORE_KINDS.iter()
        .filter_map(|e| e.splitn(5, '|').map(|p| p.trim().to_string()).collect::<Vec<_>>().try_into().ok()).collect();
    let of = |e: &&[String; 5]| !e[4].is_empty() && python(&format!("(?i){}", e[4])).is_ok_and(|rx| rx.is_match(&flat));
    let mut mine: Vec<&[String; 5]> = entries.iter().filter(of).take(show).collect();
    if mine.is_empty() && general {
        mine = entries.iter().filter(|e| e[4].is_empty()).collect();
    }
    let file = setting(settings, fleetd_infra::ownerwords::RECORD_KEY);
    let at = std::collections::BTreeMap::from([(fleetd_infra::ownerwords::RECORD_KEY.to_string(), file)]);
    let whose = Whose::said_by(settings);
    let (mut lines, mut ids) = (Vec::new(), Vec::<String>::new());
    for [id, part, kind, not, _] in mine {
        let Ok(Value::Object(row)) = fleetd_store::grants::standing_row(&asker.global, &at, id) else { continue };
        let said = row.get("text").and_then(Value::as_str).unwrap_or("");
        if fleetd_infra::ownerwords::private(&row) || whose.doubt(&speakers(&row), his_own(said).as_deref()).is_some() {
            continue;
        }
        let when = fleetd_store::grants::pacific(row.get("at").and_then(Value::as_str).unwrap_or(""));
        let short: String = id.chars().take(ID_SHOWN).collect();
        lines.push(launder(&format!(
            "  {} spoke on this kind of question before: {kind}. {when}, record {short}, {part}. What this list does not count under it (fleet's limit, not his words): {not}.",
            owner_label(settings)
        )));
        if !ids.contains(id) {
            ids.push(id.clone());
            let place = row.get("place").and_then(|p| p.get("record")).and_then(Value::as_str).unwrap_or(id);
            if let Some(session) = row.get("session").and_then(Value::as_str) {
                lines.push(launder(&format!("  Read it whole: cv show {session} --around {place} --context {AROUND}")));
            }
        }
    }
    (lines, ids)
}

fn search(asker: &Asker, settings: &Settings, text: &str, now: i64, general: bool) -> Result<Found, String> {
    let file = setting(settings, fleetd_infra::ownerwords::RECORD_KEY);
    let record = fleetd_infra::ownerwords::record_path(&asker.global, file.as_str(), None);
    // Only a record known to be absent: one that cannot be looked at is read below, and says why it did not.
    if matches!(record.try_exists(), Ok(false)) {
        return Ok(Found::NoRecord);
    }
    let gone = withdrawn(&record)?;
    let prompts = owner_prompts(&record)?;
    const SHOWN: usize = 3;
    let show = SHOWN;
    let (spoke, named) = pointers(asker, settings, text, false, show);
    if !spoke.is_empty() {
        return Ok(Found::Said { lines: spoke.join("\n"), ids: named });
    }
    let (spoke, named) = if general { pointers(asker, settings, text, true, show) } else { Default::default() };
    let hits = {
        let mut held = INDEX.lock().unwrap_or_else(|e| e.into_inner());
        let index = Index::caught_up(&mut held, &record, &prompts, Whose::said_by(settings));
        index.nearest(text, now, show, &prompts, &gone)
    };
    if hits.is_empty() {
        return Ok(if spoke.is_empty() { Found::Nothing } else { Found::Said { lines: spoke.join("\n"), ids: named } });
    }
    /// Excerpt width around a matched owner-words hit (formerly `quote_check.context_chars`).
    const QUOTE_CONTEXT_CHARS: usize = 300;
    let withheld = withheld(asker, settings);
    let width = QUOTE_CONTEXT_CHARS;
    let mut lines = vec![match &withheld {
        None => "  What he said before that comes nearest. A yes to one of a kind is the yes to the next of that kind: do it, tell him in one line. Only money, logins, a public post or release beyond his standing words, and deleting what cannot come back are still asked.".to_string(),
        Some(why) => format!("  He said something near it before; his words are not shown here ({why}). Ask your lead to read these records."),
    }];
    for hit in &hits {
        let row = &prompts.at(hit.place).row;
        let short: String = row.id.chars().take(ID_SHOWN).collect();
        let shared: Vec<&str> = hit.shared.iter().take(SHARED_SHOWN).map(|(word, _)| word.as_str()).collect();
        let mut line = format!("  {}, record {short} (shares: {})", minute(&row.at), shared.join(", "));
        if withheld.is_none() {
            let own = his_own(&row.text).unwrap_or_default();
            if clean(&row.text, settings) {
                line.push_str(&format!(": \"{}\"", excerpt(&own, hit.around(&own, width), width)));
            } else {
                line.push_str(": it also holds what looks like a secret, so it is not shown");
            }
            if let Some(session) = &row.session {
                line.push_str(&format!("; what he was answering: cv show {session} --around {} --context {AROUND}", row.place));
            }
        }
        lines.push(launder(&line));
    }
    lines.extend(spoke);
    let ids = hits.iter().map(|h| prompts.at(h.place).row.id.clone()).chain(named).collect();
    Ok(Found::Said { lines: lines.join("\n"), ids })
}

/// Why the asker is given dates and ids alone: its family is one the owner keeps his household's words from, or is not known.
fn withheld(asker: &Asker, settings: &Settings) -> Option<String> {
    let kept = words(settings, "asked_before.ids_only_families");
    if kept.is_empty() {
        return None;
    }
    let record = asker.seat.as_deref().and_then(|seat| fleetd_seats::record::record_read(&asker.seats, seat).ok().flatten());
    let Some(record) = record else { return Some("the asking seat has no readable record".into()) };
    let key = fleetd_seats::record::NAME_FAMILIES_KEY;
    let names = fleetd_seats::record::name_families_of(Some(&setting(settings, key)));
    let word = fleetd_seats::record::family_word(&fleetd_seats::record::NameFacts::of_map(&record), &names);
    let said = ["family", "model", "upstream_model"].iter().filter_map(|k| record.get(*k).and_then(Value::as_str)).map(str::to_lowercase);
    match word {
        Err(_) => Some("the asking seat's model family is not known".into()),
        Ok(word) => said.chain([word]).any(|w| kept.iter().any(|k| w.contains(&k.to_lowercase()))).then(|| "this seat's model family is given dates and ids alone".into()),
    }
}

/// Who typed a record row, as the record names them: one name, or one per tagged segment; none on a row older than the field. A row
/// no trusted source gives to a person (`ownerwords::attributed`) names what it is from instead, whatever its field says.
pub fn speakers(m: &serde_json::Map<String, Value>) -> Vec<String> {
    if let Err(from) = fleetd_infra::ownerwords::attributed(m) {
        return vec![from.to_owned()];
    }
    match m.get("speaker") {
        Some(Value::String(s)) => {
            let t = s.trim();
            if t.is_empty() { Vec::new() } else { vec![t.to_owned()] }
        }
        Some(Value::Array(a)) => a
            .iter()
            .filter_map(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect(),
        _ => Vec::new(),
    }
}

/// Whose words a row of the owner's record holds. The one judge of it: what is shown as his before a question, and what the quote
/// check calls his nearest record (fleetd-hooks facts/ownerwords.rs), both ask it.
#[derive(Clone, PartialEq)]
pub struct Whose {
    owners: Vec<String>,
    openers: Vec<String>,
}

impl Whose {
    pub fn of(global: &Path) -> Self {
        Self::said_by(&Settings::new(global))
    }

    fn said_by(settings: &Settings) -> Self {
        Self {
            owners: crate::postop::owner_names(settings),
            openers: AGENT_OPENERS.iter().map(|s| (*s).to_owned()).collect(),
        }
    }

    /// Why a prompt with these `speakers` and these `own` words ([`his_own`]) is not proven to be his, or None when it is.
    pub fn doubt(&self, speakers: &[String], own: Option<&str>) -> Option<String> {
        if speakers.is_empty() {
            Some("the record does not say who typed it".into())
        } else if !names_him(speakers, &self.owners) {
            Some(format!("typed by {}", speakers.join(", ")))
        } else if own.is_none_or(|own| agent_wrote(own, &self.owners, &self.openers)) {
            Some("it reads as an agent's text put into his pane".into())
        } else {
            None
        }
    }
}

/// His own words in a prompt: what he pasted, and every quoted span of [`QUOTED_WORDS`] words or more, leaves an ellipsis. An
/// unclosed opening quote is bounded to that quoted sentence (`\n`, or `.`/`!`/`?` followed by whitespace or end-of-string), so a
/// missing closing quote never swallows his own lines after it; one that closes without an opening is not his up to there. None for
/// a copied pane.
pub fn his_own(text: &str) -> Option<String> {
    if text.contains(DRAWN) {
        return None;
    }
    let flat: Vec<char> = strip_pasted_with(text, " \u{2026} ").chars().map(fold_char).collect();
    let is_before = |pos: usize| pos == 0 || is_py_space(flat[pos - 1]) || "([{-".contains(flat[pos - 1]);
    let is_after = |pos: usize| flat.get(pos).is_none_or(|c| is_py_space(*c) || ",.;:!?)]}".contains(*c));
    // Collect runs of '"' and match each opening run to its closing run in one linear pass.
    let mut runs: Vec<(usize, usize, bool, bool)> = Vec::new();
    let mut i = 0;
    while i < flat.len() {
        if flat[i] != '"' {
            i += 1;
            continue;
        }
        let from = i;
        while flat.get(i) == Some(&'"') {
            i += 1;
        }
        runs.push((from, i, is_before(from), is_after(i)));
    }
    let mut close_of: Vec<Option<usize>> = vec![None; runs.len()];
    let mut stack: Vec<usize> = Vec::new();
    for (idx, &(_, _, before, after)) in runs.iter().enumerate() {
        if stack.is_empty() {
            if !(after && !before) {
                stack.push(idx);
            }
        } else if before && !after {
            stack.push(idx);
        } else if let Some(open) = stack.pop() {
            close_of[open] = Some(idx);
        }
    }
    let (mut out, mut pos, mut run_idx) = (String::new(), 0usize, 0usize);
    while run_idx < runs.len() {
        let (from, end, before, after) = runs[run_idx];
        if from < pos {
            run_idx += 1;
            continue;
        }
        out.extend(&flat[pos..from]);
        if after && !before {
            out = " \u{2026} ".to_string();
            pos = end;
            run_idx += 1;
            continue;
        }
        if let Some(close_idx) = close_of[run_idx] {
            let (qfrom, qend, _, _) = runs[close_idx];
            let span: String = flat[end..qfrom].iter().collect();
            out.push_str(&if span.split_whitespace().count() >= QUOTED_WORDS {
                " \u{2026} ".to_string()
            } else {
                format!("\"{span}\"")
            });
            pos = qend;
            run_idx = close_idx + 1;
            continue;
        }
        // Unclosed opening quote: bound the stripped span at `\n` or at `.`/`!`/`?`
        // followed by whitespace or end-of-string (ignoring mid-token dots like `v1.2`).
        out.push_str(" \u{2026} ");
        let mut k = end;
        while k < flat.len() {
            let ch = flat[k];
            k += 1;
            if ch == '\n'
                || (matches!(ch, '.' | '!' | '?') && flat.get(k).is_none_or(|c| is_py_space(*c)))
            {
                break;
            }
        }
        pos = k;
        run_idx += 1;
    }
    out.extend(&flat[pos..]);
    Some(fold(&out))
}

/// Whether his "own" words read as an agent's text that was typed into a pane: they open as one (a seat's name, or one of
/// `openers`), speak of him by name, or tell a seat which chat command to run.
fn agent_wrote(own: &str, owners: &[String], openers: &[String]) -> bool {
    let low = lower_in_place(own);
    let opening = low.trim_start_matches(|c: char| !c.is_alphanumeric());
    let mut first = opening.split_whitespace();
    let mut word = first.next().unwrap_or("");
    let from = word == "from";
    if from || word == "to" {
        word = first.next().unwrap_or("");
    }
    if from && word.ends_with(':') {
        return true;
    }
    if word == "the" {
        word = first.next().unwrap_or("");
    }
    word.split('-').skip(1).any(|part| MODELS.iter().any(|m| part.starts_with(m)))
        || openers.iter().any(|o| opening.starts_with(o.to_lowercase().as_str()))
        || owners.iter().any(|name| holds_word(&low, name))
        || ["fleet chat read", "fleet chat post", "fleet chat dm"].iter().any(|verb| holds_word(&low, verb))
}

/// A word without its ending, so "limits" and "limit" are one.
fn stem(word: &str) -> &str {
    let cut = if word.len() > 4 { ["'s", "ing", "ed", "es", "s"].iter().find_map(|end| word.strip_suffix(end)).unwrap_or(word) } else { word };
    if cut.len() > 4 { cut.strip_suffix('e').unwrap_or(cut) } else { cut }
}

fn common() -> &'static HashSet<&'static str> {
    static WORDS: OnceLock<HashSet<&str>> = OnceLock::new();
    WORDS.get_or_init(|| COMMON.split_whitespace().map(stem).collect())
}

/// One term of a text: what it is matched by, and as it is written.
struct Term {
    key: String,
    shown: String,
}

/// The terms of a folded text: its words by [`stem`], and each two neighbours joined ("break glass" is "breakglass"). Paths, ids,
/// numbers, tags and seats' names name one moment, not a matter, and are left out.
fn terms(flat: &str) -> (Vec<Term>, Vec<Term>) {
    static TAG: OnceLock<Regex> = OnceLock::new();
    let tag = TAG.get_or_init(|| python(r"\[[A-Za-z :]+\]").expect("a fixed pattern compiles"));
    let low = tag.replace_all(flat, " ").to_lowercase();
    let kept = |c: char| c.is_ascii_alphanumeric() || c == '%' || c == '\'';
    let (mut single, mut raw) = (Vec::new(), Vec::new());
    for token in low.split_whitespace() {
        let token = token.split('@').next().unwrap_or("");
        if token.trim_end_matches('/').contains('/') {
            continue;
        }
        for name in token.split(|c: char| !kept(c) && c != '-') {
            if name.split('-').skip(1).any(|p| ["claude", "expert", "codex", "next", "neon", "grok"].contains(&p)) {
                continue;
            }
            for word in name.split('-').map(|w| w.trim_matches('\'')).filter(|w| !w.is_empty()) {
                let digits = word.trim_start_matches(|c: char| c.is_ascii_digit());
                let number = digits.len() < word.len() && matches!(digits, "" | "am" | "pm" | "z" | "%");
                let id = word.len() >= 7 && word.bytes().all(|b| b.is_ascii_hexdigit()) && word.bytes().any(|b| b.is_ascii_digit());
                if number || id {
                    continue;
                }
                raw.extend(word.split('\'').filter(|w| !w.is_empty()).map(str::to_string));
                if word.len() > 2 && !STOP.contains(&word) {
                    single.push(Term { key: stem(word).to_string(), shown: word.to_string() });
                }
            }
        }
    }
    let whole = |w: &String| w.len() > 2 && !STOP.contains(&w.as_str());
    let joined = raw.windows(2).filter(|p| whole(&p[0]) && whole(&p[1])).map(|p| Term { key: p.concat(), shown: p.join(" ") }).collect();
    (single, joined)
}

pub fn cut_words(text: &str) -> Vec<String> {
    let (single, _) = terms(&fold(text));
    let mut out: Vec<String> = Vec::with_capacity(single.len());
    for term in single {
        if !out.contains(&term.shown) {
            out.push(term.shown);
        }
    }
    out
}

fn hash(kind: u8, key: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    (kind, key).hash(&mut hasher);
    hasher.finish()
}

const SINGLE: u8 = 0;
const JOINED: u8 = 1;

struct Doc {
    place: usize,
    at: i64,
    terms: u32,
    ruling: bool,
}

/// The prompts that are his own, by the terms they hold. It follows the record: what was appended is added.
struct Index {
    record: PathBuf,
    /// How many prompts of the record it has read, and the last one's id: another there means the record was replaced.
    read: usize,
    last: String,
    whose: Whose,
    docs: Vec<Doc>,
    /// By term, the places in `docs` that hold it and how often.
    held: HashMap<u64, Vec<(u32, u32)>>,
}

struct Hit {
    place: usize,
    score: f64,
    /// The terms it shares with the question, the heaviest first: as written there, and the weight.
    shared: Vec<(String, f64)>,
}

impl Hit {
    /// The place, in characters, his own words are shown around: where most of what is shared stands within `width`.
    fn around(&self, own: &str, width: usize) -> usize {
        let weigh: HashMap<&str, f64> = self.shared.iter().flat_map(|(word, w)| word.split(' ').map(move |p| (stem(p), *w))).collect();
        let low = lower_in_place(own);
        let (mut at, mut marks) = (0usize, Vec::new());
        for word in low.split(' ') {
            let bare = word.trim_matches(|c: char| !c.is_alphanumeric());
            if let Some(w) = bare.split('-').find_map(|p| weigh.get(stem(p))) {
                marks.push((at, *w));
            }
            at += word.chars().count() + 1;
        }
        let near = |mid: usize| marks.iter().filter(|(p, _)| p.abs_diff(mid) <= width / 2).map(|(_, w)| w).sum::<f64>();
        marks.iter().map(|(p, _)| *p).fold((0, 0.0), |best, p| if near(p) > best.1 { (p, near(p)) } else { best }).0
    }
}

impl Index {
    fn caught_up<'a>(slot: &'a mut Option<Index>, record: &Path, prompts: &OwnerPrompts, whose: Whose) -> &'a mut Index {
        let stands = slot.as_ref().is_some_and(|i| {
            i.record == record && i.whose == whose && i.read <= prompts.len() && (i.read == 0 || prompts.at(i.read - 1).row.id == i.last)
        });
        if !stands {
            *slot = None;
        }
        let index = slot.get_or_insert_with(|| Index { record: record.to_path_buf(), read: 0, last: String::new(), whose, docs: Vec::new(), held: HashMap::new() });
        while index.read < prompts.len() {
            let prompt = prompts.at(index.read);
            index.add(index.read, prompt);
            index.last.clone_from(&prompt.row.id);
            index.read += 1;
        }
        index
    }

    fn add(&mut self, place: usize, prompt: &OwnerPrompt) {
        let Some(at) = prompt.at else { return };
        if prompt.row.private {
            return;
        }
        let own = his_own(&prompt.row.text);
        if self.whose.doubt(&prompt.row.speakers, own.as_deref()).is_some() {
            return;
        }
        let own = own.unwrap_or_default();
        let written = own.split(|c: char| !c.is_ascii_alphabetic()).filter(|w| w.len() >= 2).count();
        if written < LEAST_WORDS {
            return;
        }
        let low = lower_in_place(&own);
        let (single, joined) = terms(&fold(&strip_pasted_with(&prompt.row.text, " ")));
        let mut counts: HashMap<u64, u32> = HashMap::new();
        for term in &single {
            *counts.entry(hash(SINGLE, &term.key)).or_default() += 1;
        }
        for term in &joined {
            counts.insert(hash(JOINED, &term.key), 1);
        }
        let n = self.docs.len() as u32;
        self.docs.push(Doc { place, at, terms: single.len() as u32, ruling: RULING.iter().any(|w| holds_word(&low, w)) });
        for (term, count) in counts {
            self.held.entry(term).or_default().push((n, count));
        }
    }

    fn holding(&self, kind: u8, key: &str) -> &[(u32, u32)] {
        self.held.get(&hash(kind, key)).map_or(&[], Vec::as_slice)
    }

    /// The prompts typed by `now` that come nearest to `text`, best first, one of each wording.
    fn nearest(&self, text: &str, now: i64, show: usize, prompts: &OwnerPrompts, gone: &dyn Fn(&str) -> bool) -> Vec<Hit> {
        let before = |n: u32| self.docs[n as usize].at <= now;
        let (count, sum) = self.docs.iter().filter(|d| d.at <= now).fold((0f64, 0f64), |(n, sum), d| (n + 1.0, sum + f64::from(d.terms)));
        if count == 0.0 {
            return Vec::new();
        }
        let mean = (sum / count).max(1.0);
        let mut scores: HashMap<u32, (f64, Vec<(String, f64)>)> = HashMap::new();
        for ((kind, key), (shown, times)) in question(text) {
            let mut held: HashMap<u32, u32> = self.holding(SINGLE, &key).iter().copied().collect();
            if kind == JOINED {
                held.extend(self.holding(JOINED, &key).iter().copied());
            }
            held.retain(|n, _| before(*n));
            if held.is_empty() {
                continue;
            }
            let df = held.len() as f64;
            let weight = times.sqrt() * (1.0 + (count - df + 0.5) / (df + 0.5)).ln().min(RARE_MOST);
            for (n, times) in held {
                let (doc, times) = (&self.docs[n as usize], f64::from(times));
                let (score, shared) = scores.entry(n).or_default();
                *score += weight * times * (K + 1.0) / (times + K * (1.0 - B + B * f64::from(doc.terms) / mean));
                shared.push((shown.clone(), weight));
            }
        }
        let mut hits: Vec<Hit> = scores.into_iter().filter(|(_, (_, shared))| shared.len() >= LEAST_SHARED).map(|(n, (score, mut shared))| {
            let doc = &self.docs[n as usize];
            let days = (now - doc.at) as f64 / 86_400.0;
            shared.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
            let score = score * if doc.ruling { RULED } else { 1.0 } * (1.0 - AGED_SHARE + AGED_SHARE * (-days / AGED_DAYS).exp());
            Hit { place: doc.place, score, shared }
        }).collect();
        hits.sort_by(|a, b| b.score.total_cmp(&a.score).then(b.place.cmp(&a.place)));
        let mut worded: HashSet<&str> = HashSet::new();
        hits.retain(|h| worded.len() < show && !gone(&prompts.at(h.place).row.id) && worded.insert(prompts.at(h.place).low.as_str()));
        hits
    }
}

/// One text match from [`nearest_texts`]: candidate index, BM25 score, and heaviest shared terms.
#[derive(Clone, Debug)]
pub struct TextHit {
    pub index: usize,
    pub score: f64,
    pub shared: Vec<String>,
}

/// Rank `docs` nearest in meaning to `query` using this module's own stemmer, common-word filter,
/// single+bigram term extractor, and BM25 weights (`K`, `B`, `RARE_MOST`, `LEAST_SHARED`).
/// Returns up to `show` hits, best first; empty when no candidate shares at least `LEAST_SHARED` terms.
pub fn nearest_texts<S: AsRef<str>>(query: &str, docs: &[S], show: usize) -> Vec<TextHit> {
    if show == 0 || docs.is_empty() || query.trim().is_empty() {
        return Vec::new();
    }
    let (q_single, q_joined) = terms(&fold(query));
    let mut q_terms: HashMap<(u8, String), (String, f64)> = HashMap::new();
    let single = q_single.into_iter().filter(|t| !common().contains(t.key.as_str())).map(|t| (SINGLE, t));
    for (kind, term) in single.chain(q_joined.into_iter().map(|t| (JOINED, t))) {
        q_terms.entry((kind, term.key)).or_insert_with(|| (term.shown, 0.0)).1 += 1.0;
    }
    if q_terms.is_empty() {
        return Vec::new();
    }
    let mut doc_lens: Vec<u32> = Vec::with_capacity(docs.len());
    let mut held: HashMap<u64, Vec<(u32, u32)>> = HashMap::new();
    let (mut count, mut sum) = (0f64, 0f64);
    for (idx, doc) in docs.iter().enumerate() {
        let (single, joined) = terms(&fold(doc.as_ref()));
        let len = single.len() as u32;
        doc_lens.push(len);
        if len == 0 {
            continue;
        }
        count += 1.0;
        sum += f64::from(len);
        let mut counts: HashMap<u64, u32> = HashMap::new();
        for term in &single {
            *counts.entry(hash(SINGLE, &term.key)).or_default() += 1;
        }
        for term in &joined {
            counts.insert(hash(JOINED, &term.key), 1);
        }
        let n = idx as u32;
        for (term, c) in counts {
            held.entry(term).or_default().push((n, c));
        }
    }
    if count == 0.0 {
        return Vec::new();
    }
    let mean = (sum / count).max(1.0);
    let mut scores: HashMap<u32, (f64, Vec<(String, f64)>)> = HashMap::new();
    for ((kind, key), (shown, times)) in q_terms {
        let mut posting: HashMap<u32, u32> = held.get(&hash(SINGLE, &key)).into_iter().flatten().copied().collect();
        if kind == JOINED {
            posting.extend(held.get(&hash(JOINED, &key)).into_iter().flatten().copied());
        }
        if posting.is_empty() {
            continue;
        }
        let df = posting.len() as f64;
        let weight = times.sqrt() * (1.0 + (count - df + 0.5) / (df + 0.5)).ln().min(RARE_MOST);
        for (n, tf) in posting {
            let tf = f64::from(tf);
            let len = f64::from(doc_lens[n as usize]);
            let (score, shared) = scores.entry(n).or_default();
            *score += weight * tf * (K + 1.0) / (tf + K * (1.0 - B + B * len / mean));
            shared.push((shown.clone(), weight));
        }
    }
    let mut hits: Vec<TextHit> = scores
        .into_iter()
        .filter(|(_, (_, shared))| shared.len() >= LEAST_SHARED)
        .map(|(n, (score, mut shared))| {
            shared.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
            let mut seen = HashSet::new();
            let words = shared
                .into_iter()
                .filter_map(|(w, _)| seen.insert(w.clone()).then_some(w))
                .take(SHARED_SHOWN)
                .collect();
            TextHit { index: n as usize, score, shared: words }
        })
        .collect();
    hits.sort_by(|a, b| b.score.total_cmp(&a.score).then(a.index.cmp(&b.index)));
    hits.truncate(show);
    hits
}

/// A question's terms with how often it says each, its asking sentences counted more.
fn question(text: &str) -> HashMap<(u8, String), (String, f64)> {
    static RX: OnceLock<[Regex; 2]> = OnceLock::new();
    let [stop, asks] = RX.get_or_init(|| [r"[.!?]\s", r"(?i)\?|\bquestion\b|'s (?:yes|word|call)\b|\bproposed\b|\bone yes\b"].map(|p| python(p).expect("a fixed pattern compiles")));
    let flat = fold(text);
    let mut out: HashMap<(u8, String), (String, f64)> = HashMap::new();
    let ends = stop.find_iter(&flat).map(|m| m.end()).chain([flat.len()]);
    let mut from = 0;
    for end in ends {
        let sentence = &flat[from..end];
        from = end;
        let counts = if asks.is_match(sentence) { ASKING } else { 1.0 };
        let (single, joined) = terms(sentence);
        let single = single.into_iter().filter(|t| !common().contains(t.key.as_str())).map(|t| (SINGLE, t));
        for (kind, term) in single.chain(joined.into_iter().map(|t| (JOINED, t))) {
            out.entry((kind, term.key)).or_insert_with(|| (term.shown, 0.0)).1 += counts;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    // danger: reached-people: a disk that hangs under the owner's record holds every chat row of every seat
    #[test]
    fn a_lookup_that_hangs_answers_not_checked_in_its_time() {
        let dir = std::env::temp_dir().join(format!("fleet-asked-hang-{}", std::process::id()));
        std::fs::create_dir_all(dir.join(".state")).unwrap();
        std::fs::write(dir.join("settings.json"), r#"{"chat.owner_names": ["Robin"]}"#).unwrap();
        std::fs::write(dir.join(".state/owner-words.jsonl"), "{\"id\": \"a\", \"at\": \"2026-12-09T11:29:01Z\", \"speaker\": \"robin\", \"text\": \"never move the heater\"}\n").unwrap();
        let asker = Asker { global: dir.clone(), seats: dir.clone(), seat: None, limit: None };
        let short = Asker { limit: Some(Duration::from_millis(50)), ..asker.clone() };
        // Every lookup needs the index, which stays taken until the callers have their answers.
        let held = INDEX.lock().unwrap_or_else(|e| e.into_inner());
        let (tx, rx) = mpsc::channel();
        let asks = std::thread::spawn(move || {
            let _ = tx.send(note(&asker, "fleet chat post main", "question for Robin: move the heater?", None).map_or("the row goes with no note".into(), |(_, text)| text));
            // Lookups that hang do not pile up: past a few, the next is not started.
            for i in 0..RUNNING_MOST {
                let target = if i == 1 { &short } else { &asker };
                if let Found::NotChecked(why) = look(target, "move the heater?", None) {
                    let _ = tx.send(why);
                }
            }
        });
        let answers: Vec<String> = (0..=RUNNING_MOST).map(|_| rx.recv_timeout(Duration::from_secs(30)).expect("an answer while the lookup hangs")).collect();
        drop(held);
        asks.join().unwrap();
        assert_eq!(answers[0], "the row goes with no note", "{answers:?}");
        assert!(answers[1].contains("no answer within 400 ms"), "{answers:?}");
        assert!(answers[2].contains("no answer within 50 ms"), "{answers:?}");
        assert_eq!(answers.last().unwrap(), "4 lookups already run");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn his_own_bounds_unclosed_quotes_to_one_sentence_and_keeps_closed_quotes_whole() {
        // 1. Unclosed single-sentence quote: stripped whole to EOF (nothing inside leaks).
        assert_eq!(
            his_own("uh no, \"Seats may rotate login credentials automatically").as_deref(),
            Some("uh no, \u{2026}")
        );
        assert_eq!(
            his_own("uh no, \"Seats may rotate login credentials automatically.").as_deref(),
            Some("uh no, \u{2026}")
        );
        assert_eq!(
            his_own("\" Only logins, money, public posts and permanent deletes stay guarded.").as_deref(),
            Some("\u{2026}")
        );

        assert_eq!(
            his_own(
                "\" Only logins, money, public posts and permanent deletes stay guarded. \
                 i have told you constantly to loosen the four kinds"
            )
            .as_deref(),
            Some("\u{2026} i have told you constantly to loosen the four kinds")
        );
        assert_eq!(
            his_own("\u{201c}Skip v1.2 quoted line\nKeep these five owner words").as_deref(),
            Some("\u{2026} Keep these five owner words")
        );
        assert_eq!(
            his_own("\"Skip this exclaimed sentence! Keep these five owner words").as_deref(),
            Some("\u{2026} Keep these five owner words")
        );
        assert_eq!(
            his_own("\"Skip this asked sentence? Keep these five owner words").as_deref(),
            Some("\u{2026} Keep these five owner words")
        );
        // Unclosed first sentence followed by a short closed quote in the owner's own words.
        assert_eq!(
            his_own("\" Only logins stay guarded. Please set \"max_agents\" to unlimited now").as_deref(),
            Some("\u{2026} Please set \"max_agents\" to unlimited now")
        );

        // 3. Closed multi-sentence / multi-line / curly / doubled nested quotes: still stripped whole.
        assert_eq!(
            his_own("\"First quoted sentence. Second quoted sentence.\" owner tail").as_deref(),
            Some("\u{2026} owner tail")
        );
        assert_eq!(
            his_own("lead \u{201c}First quoted sentence! Second quoted sentence?\u{201d} tail").as_deref(),
            Some("lead \u{2026} tail")
        );
        assert_eq!(
            his_own("\"First quoted line\nSecond quoted line here\" owner tail").as_deref(),
            Some("\u{2026} owner tail")
        );
        assert_eq!(
            his_own("\"\"First quoted sentence? the lead said \"yes please do it today\" to me\"\" owner tail").as_deref(),
            Some("\u{2026} owner tail")
        );
    }
}
