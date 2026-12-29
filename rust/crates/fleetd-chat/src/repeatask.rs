//! WHAT COUNTS. A row is a candidate when its sender is a program — not a roster seat (rename aliases included), not an
//! owner name (`needs_act::owner_names`), not a `REPEAT_ASK_SKIP` word (`voice-front`, the owner-voice
//! relay phase 1 excluded) — and it names nobody: no ack/react/ambient mark, no `[ACT]`/`[ASK]` tag in its first 400
//! characters, no `dm`/`rfrom`/`addressees` stamp or `@mention` resolving to a seat (`needs_act::mentions_any`), no
//! bare seat name with word edges (`bare_names` — program rows name their seats without an `@`), and it
//! does not come from a DM lane (a DM is addressed by construction). Its FIRST line is then classed. A known
//! program's row is judged by its own template first ([`program_news`]): the row kind and the subject it is about —
//! a step sweep's row ids, a stale digest's rows, the host an UNRESTED names — so the same program failing on
//! different subjects is different news, and a quoted "fail" in a landed notice is no news at all. Everything else
//! falls to the replay's word tables: a routine tag (`[FYI]`, `[APPLY]`, `[ok]`, `[INFO]`, `[NOTE]`) or a clear
//! marker (`CLEARED:`, `RECOVERED`, `ALL CLEAR`, `RESOLVED`, "answers again", "back up", "is back", "back online",
//! "no longer <bad>", "auto-healed", "hold cleared", "rested") resets every fingerprint the sender holds; the first
//! matching bad-news class opens or continues a streak; anything else is neutral and touches nothing.
//!
//! THE STREAK. Per `(sender, kind, subject)`: the count of unanswered bad rows, their ids (16 kept), the first and
//! latest id,
//! the room last seen in, `asked`/`asked_at`. A row gap past `REPEAT_ASK_WINDOW_S` (7 d) starts a new episode.
//! At `REPEAT_ASK_N` (2) unanswered rows the sweep checks the streak's ids against the answers seen so far
//! (`pending::answer_of` ids, kept only while a live streak names them): an answered streak resets instead of asking;
//! otherwise ONE keyed machine row `[ACT]` goes to the row's room, addressed to the one who keeps the program or a path the
//! row names (fleetd-seats realms.rs), falling back to the lead of the room's project and then `seats.integrator_seat`
//! (lead.rs's paging order). `asked` latches until
//! a clear marker, an answer, or the window ends — and a clear/answer only re-arms it once `REPEAT_ASK_REARM_S`
//! (24 h) has passed since the ask, so one episode pages once.
//!
//! FRESHNESS. Two gates keep a backlog from paging seats: a row older than `REPEAT_ASK_WINDOW_S` when the pass
//! reaches it never counts, and a streak whose newest row is older than `REPEAT_ASK_FRESH_S` (6 h) keeps its count
//! but does not ask — live rows fold seconds after they post, so only a replay or long-dealt-with news can trip it,
//! and the next fresh row asks.
//!
//! COOLDOWN. A 24 h cooldown (`REPEAT_ASK_COOLDOWN_S`) bounds one program's paging of one keeper: a streak that
//! earns its ask inside the span of the program's last ask to that keeper latches `asked` without posting or
//! recording, so a sweep program whose digest subjects keep churning cannot page the same seat all window. The
//! suppressed episode re-arms on the same clear/answer/window rules as a posted one; 0 lifts the bound.
//!
//! READS. Each pass stats every public room log and streams only bytes appended past the latch's `(dev, ino, off)`
//! via `open_no_follow` (0 B read on unchanged rooms, O(appended) on grown rooms, never polluting `chat.rows.hold`);
//! a rotated or truncated log restarts at 0 and the `seen` id ring (65,536 ids, past the 7 d window at fleet volume)
//! keeps a replayed row from counting twice. Rows are processed in room order, file order within a room; an answer
//! posted later in the same pass does not un-ask — the ask is truthful at the moment it is made.

use crate::address;
use crate::names;
use crate::needs_act;
use crate::pending::{self, answer_of};
use crate::render::{py_str, truthy, Row};
use crate::roster;
use crate::settings::Settings;
use crate::store::{ChatStore, DM_PREFIX};
use fleetd_infra::fs::{create_private_dirs, open_no_follow, replace_atomic, ReplaceOptions};
use fleetd_infra::regex;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashSet, VecDeque};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// What one pass did.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Swept {
    /// [ACT] rows posted this pass.
    pub asked: usize,
    /// Candidate rows folded into fingerprints this pass.
    pub counted: usize,
    /// The posted asks, for the caller that may open an expert where no keeper is awake.
    pub alarms: Vec<Alarm>,
}

/// One posted ask: what it named (the program, then the row's paths), whom it was told to, and its line.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Alarm {
    pub asks: Vec<String>,
    pub to: String,
    pub text: String,
}

/// The sender the sweep's own [ACT] rows carry: the beacon pass's machine label, the same one reach's notes use.
const SENDER: &str = crate::beaconcensus::SENDER;
/// Paths of one row that are looked up.
const PATHS_MAX: usize = 8;

/// The latch: `<state root>/.state/repeat-ask.json`.
fn latch_path(root: &Path) -> PathBuf {
    root.join(".state").join("repeat-ask.json")
}

/// The shadow record: `<state root>/.state/repeat-ask-shadow.jsonl`, one line per would-be [ACT] while
/// `chat.repeat_ask_shadow` holds the ask.
fn shadow_path(root: &Path) -> PathBuf {
    root.join(".state").join("repeat-ask-shadow.jsonl")
}

/// The `seen` ring's cap: ~12 days of fleet row volume, past the 7-day streak window, so a rotated log's replayed rows
/// are all still named.
const SEEN_MAX: usize = 65_536;
/// Ids kept per streak (the ACT names the first and the latest; the rest bound the answered check).
const IDS_MAX: usize = 16;
/// Characters of a row's text the [ACT]/[ASK] early-tag check reads (phase 1's window).
const TAG_WINDOW: usize = 400;

// ---------------------------------------------------------------------------
// Classification (the replay's first-line tables, ported verbatim)
// ---------------------------------------------------------------------------

fn clear_re() -> &'static regex::Regex {
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    RE.get_or_init(|| {
        regex::python(r"(?i)(^\s*(CLEARED|RECOVERED|ALL[- ]CLEAR|RESOLVED)\b|answers again|back up\b|is back\b|back online|no longer (deaf|down|unreachable|unrested|failing|overdue|unanswered)|auto-healed|hold cleared|\brested\b)")
            .expect("the clear-marker pattern compiles")
    })
}

fn routine_re() -> &'static regex::Regex {
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    RE.get_or_init(|| regex::python(r"(?i)\[(fyi|apply|ok|info|note)\]").expect("the routine-tag pattern compiles"))
}

fn ended_at_re() -> &'static regex::Regex {
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    RE.get_or_init(|| regex::python(r"^\S+ ended at \d{4}-\d{2}-\d{2}T\d{2}:\d{2}Z$").expect("the ended-at pattern compiles"))
}

/// The counted-zero guard: stale-bot's "0 row(s) untouched past 3d" is a clean bill, not STALE news.
fn zero_re() -> &'static regex::Regex {
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    RE.get_or_init(|| regex::python(r"\b0\s+(UNKNOWN|row\(s\) untouched past 3d)\b").expect("the zero-count pattern compiles"))
}

/// The bad-news classes, first match wins (the replay's table, order kept).
fn bad_res() -> &'static [(&'static str, regex::Regex)] {
    static RES: OnceLock<Vec<(&'static str, regex::Regex)>> = OnceLock::new();
    RES.get_or_init(|| {
        const BAD: &[(&str, &str)] = &[
            ("UNRESTED", r"\bUNRESTED\b"),
            ("DEAF", r"\bDEAF\b|DEAF-IN-EFFECT|UNREACHABLE-THROUGH-PANE|undelivered wake|no live beacon"),
            ("OVERDUE", r"(?i)\boverdue\b|past their own due"),
            ("PROBLEM", r"\bPROBLEM\b"),
            ("ALARM", r"\bALARM\b|\bALERT\b|CRITICAL|HOST CHECK FAIL"),
            ("FAILOVER", r"(?i)\bfailover\b"),
            ("FAILED", r"(?i)\bfailed\b|\bfailure\b|\bFAILING\b"),
            ("FAIL", r"(?i)\bfail\b|CHECK FAIL"),
            ("SHORT", r"->\s*SHORT\b|cushion[^\n]*\bSHORT\b"),
            ("UNREACHABLE", r"(?i)unreachable|cannot reach|can't reach|no route to host|connection (refused|timed out)|timed out"),
            ("DOWN", r"(?i)\bnode down\b|\bis down\b|went down|\bdown:\s|offline|host down"),
            ("EXHAUSTED", r"(?i)100% of its week|no reset was spent|\bexhausted\b|out of snapshots"),
            ("UNREAD", r"(?i)\bunread\b|standing unread"),
            ("MISSING", r"(?i)\bmissing\b|not armed|disarmed"),
            ("STALL", r"(?i)\bstall\b|still quiet|quiet after"),
            ("EXCEEDED", r"(?i)\bexceeded\b|over budget|budget exceeded"),
            ("CORRUPT", r"(?i)\bcorrupt\b|poisoned|hardwarecorrupted"),
            ("RED", r"(?i)first red|\bRED\b"),
            ("STALE", r"(?i)untouched past|stale sweep|unanswered past|not answered|\bstale\b"),
            ("LATE", r"(?i)\blate\b|past due"),
            ("ERROR", r"(?i)\berror\b"),
            ("UNKNOWN", r"\bUNKNOWN\b"),
        ];
        BAD.iter()
            .map(|(cls, pat)| (*cls, regex::python(pat).unwrap_or_else(|e| panic!("bad-news pattern {cls}: {e}"))))
            .collect()
    })
}

/// What a first line is: `Some(class)` bad news, `None` for clear/routine/neutral (the caller tells them apart).
enum Line {
    Bad(BadNews),
    Clear,
    Neutral,
}

struct BadNews {
    class: &'static str,
    kind: String,
    subject: String,
}

fn classify(text: &str) -> Line {
    let first = text.split('\n').next().unwrap_or("");
    if routine_re().is_match(first) || clear_re().is_match(first) {
        return Line::Clear;
    }
    let cleaned = zero_re().replace_all(first, "0");
    for &(cls, ref re) in bad_res() {
        if re.is_match(&cleaned) {
            // The fallback subject is the row's own identity tokens when it carries any — a repeated alert about
            // one task or sha streaks, one about a different id does not; with no tokens the whole first line must
            // match, which can miss a repeat but never merges two different news.
            let ids = identity_subject(text);
            let subject = if ids.is_empty() { norm_subject(first) } else { ids };
            return Line::Bad(BadNews { class: cls, kind: cls.to_lowercase(), subject });
        }
    }
    Line::Neutral
}

/// The first line folded to one spacing and capped: the no-token fallback subject — two rows of an unknown program
/// streak only when their first lines match nearly whole, which can miss a repeat but never merges two different news.
fn norm_subject(first: &str) -> String {
    let folded: String = first.split_whitespace().collect::<Vec<_>>().join(" ");
    folded.chars().take(400).collect()
}

/// The identity tokens a program's row carries for WHAT its news is about — `task/N`, `hl/N`, `lane/<name>` and
/// bare hex ids (shas, job/request ids) — sorted and deduped, so two digests or sweeps about different rows never
/// share a subject. Capped: past 400 chars it folds to a stable hash of itself.
fn identity_subject(text: &str) -> String {
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        regex::python(r"(?:task|hl)/[0-9]+|lane/[A-Za-z0-9._~-]+|[a-z][a-z0-9_-]{0,30}/[0-9]+|[0-9a-f]{7,40}").expect("the identity-token pattern compiles")
    });
    let bytes = text.as_bytes();
    let mut ids: Vec<&str> = Vec::new();
    for m in re.find_iter(text) {
        let (s, e) = (m.start(), m.end());
        let tok = &text[s..e];
        // A token butted against a longer word on either side is part of that word, not an id ("mytask/1", a 41-hex run).
        let before = s.checked_sub(1).map(|j| bytes[j]);
        let after = bytes.get(e).copied();
        if before.is_some_and(|b| b.is_ascii_alphanumeric()) || after.is_some_and(|b| b.is_ascii_alphanumeric()) {
            continue;
        }
        ids.push(tok);
    }
    ids.sort_unstable();
    ids.dedup();
    let joined = ids.join(",");
    if joined.len() <= 400 {
        joined
    } else {
        format!("h:{:016x}", fnv1a(joined.as_bytes()))
    }
}

/// FNV-1a 64: a stable short hash for subjects too long to keep verbatim (deterministic across runs, unlike
/// DefaultHasher's seeded variant is not needed — this one never changes).
fn fnv1a(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

/// A template's bad-news answer: the class the [ACT] names and the (kind, subject) the streak keys on.
fn bad_line(class: &'static str, kind: &str, subject: String) -> Line {
    Line::Bad(BadNews { class, kind: kind.to_owned(), subject })
}

/// The kind of row a known program sends, judged by its fixed template — never by a word inside free text it quotes.
fn program_news(sender: &str, text: &str) -> Option<Line> {
    let first = text.split('\n').next().unwrap_or("");
    // A digest's subject is its own identity tokens when it carries any; with none, its first line must match whole
    // — two different digests can then never share a subject (a miss is safe, a merge is not).
    let ids_or_first = |fallback: &str| {
        let ids = identity_subject(text);
        if ids.is_empty() { norm_subject(fallback) } else { ids }
    };
    match sender {
        "auto-land" => {
            if first.starts_with("fleet land read,") {
                return Some(Line::Neutral);
            }
            if let Some(at) = first.find("first red of ") {
                let rest = &first[at + "first red of ".len()..];
                let subject = rest.split(" on main at ").next().unwrap_or(rest).trim().to_owned();
                return Some(bad_line("RED", "land-red", if subject.is_empty() { norm_subject(first) } else { subject }));
            }
            if first.starts_with("fleet land,") {
                // A landed/undo receipt is routine; anything else under the prefix still gets the word pass.
                return if first.contains(": landed ") || first.contains(" land undo") {
                    Some(Line::Neutral)
                } else {
                    None
                };
            }
            if first.starts_with("origin/main:") {
                // The step sweep is bad only while it reports UNKNOWN steps; the subject is the steps' own ids.
                static RE: OnceLock<regex::Regex> = OnceLock::new();
                let re = RE.get_or_init(|| regex::python(r";\s*\d+\s+LANDED,\s*[1-9]\d*\s+UNKNOWN").expect("the land-sweep pattern compiles"));
                return if re.is_match(first) {
                    Some(bad_line("UNKNOWN", "land-sweep", ids_or_first(first)))
                } else {
                    Some(Line::Neutral)
                };
            }
            None
        }
        "stale-bot" => {
            if !first.starts_with("fleet stale sweep:") {
                return None;
            }
            static RE: OnceLock<regex::Regex> = OnceLock::new();
            let re = RE.get_or_init(|| regex::python(r"fleet stale sweep:\s*([1-9]\d*)\s+row\(s\)").expect("the stale-sweep pattern compiles"));
            if re.is_match(first) {
                Some(bad_line("STALE", "stale-sweep", ids_or_first(first)))
            } else {
                Some(Line::Neutral)
            }
        }
        "node-rest.service" => {
            static RE: OnceLock<regex::Regex> = OnceLock::new();
            let re = RE.get_or_init(|| regex::python(r"^node-rest\s+(\S+?):\s+UNRESTED").expect("the unrested pattern compiles"));
            if let Some(cap) = re.captures(first) {
                return Some(bad_line("UNRESTED", "unrested", cap[1].to_owned()));
            }
            None
        }
        "node-down-watch" => {
            static RE: OnceLock<regex::Regex> = OnceLock::new();
            let re = RE.get_or_init(|| regex::python(r"^fab node down:\s*(\S+)").expect("the node-down pattern compiles"));
            if let Some(cap) = re.captures(first) {
                return Some(bad_line("DOWN", "node-down", cap[1].to_owned()));
            }
            None
        }
        "root-cushion" => {
            // "[MEASURED] <host> / <path>: <numbers> -> SHORT": bad only on the SHORT verdict; host/path is the subject.
            static RE: OnceLock<regex::Regex> = OnceLock::new();
            let re = RE.get_or_init(|| {
                regex::python(r"^\[MEASURED\]\s+(\S+)\s+/\s*([^\s:]+):[^\n]*?->\s*([A-Za-z]+)").expect("the cushion pattern compiles")
            });
            if let Some(cap) = re.captures(first) {
                return if &cap[3] == "SHORT" {
                    Some(bad_line("SHORT", "cushion", format!("{}/{}", &cap[1], &cap[2])))
                } else {
                    Some(Line::Neutral)
                };
            }
            None
        }
        "worktree-gc" => {
            static RE: OnceLock<regex::Regex> = OnceLock::new();
            let re = RE.get_or_init(|| regex::python(r"\[ALARM\] gc step [a-z ]+exceeded:\s*([A-Za-z0-9_-]+)").expect("the gc-budget pattern compiles"));
            if let Some(cap) = re.captures(first) {
                return Some(bad_line("EXCEEDED", "gc-budget", cap[1].to_owned()));
            }
            None
        }
        "hw-vitals" => {
            if !first.starts_with("hardware ALERT") {
                return None;
            }
            let second = text.lines().nth(1).unwrap_or("");
            let (host, cond) = second.split_once(':').unwrap_or(("", second));
            let host = host.trim();
            if host.is_empty() {
                return None;
            }
            let folded = fold_digits(cond);
            let subject: String = format!("{host}:{folded}").chars().take(140).collect();
            Some(bad_line("ALARM", "hw-alert", subject))
        }
        "box-booking" => {
            if let Some(rest) = first.strip_prefix("ALARM") {
                let headline = rest.trim_start().split([':', '(']).next().unwrap_or("");
                let subject: String = fold_digits(headline).chars().take(140).collect();
                return Some(bad_line("ALARM", "box-alarm", if subject.is_empty() { norm_subject(first) } else { subject }));
            }
            if first.starts_with("box-booking") {
                return Some(Line::Neutral);
            }
            None
        }
        "fab-queue-alarm-native" => {
            let body: Vec<&str> = text.lines().skip(1).map(str::trim).filter(|l| !l.is_empty()).collect();
            if let Some((clear, rest)) = body.split_first() {
                if clear.starts_with("CLEARED:") && rest.iter().all(|l| l.starts_with("CLEARED:") || ended_at_re().is_match(l)) {
                    return Some(Line::Clear);
                }
            }
            if first.contains("FAB ALARM") {
                return Some(bad_line("ALARM", "fab-alarm", ids_or_first(first)));
            }
            None
        }
        "proxywatch" => {
            static RE: OnceLock<regex::Regex> = OnceLock::new();
            let re = RE.get_or_init(|| regex::python(r"\[codex reset\] account (\S+)").expect("the codex-reset pattern compiles"));
            if let Some(cap) = re.captures(first) {
                return Some(bad_line("EXHAUSTED", "codex-reset", cap[1].to_owned()));
            }
            None
        }
        "vllm-canary" => {
            static RE: OnceLock<regex::Regex> = OnceLock::new();
            let re = RE.get_or_init(|| regex::python(r"cannot reach (\S+) to read the canary").expect("the canary pattern compiles"));
            if let Some(cap) = re.captures(first) {
                return Some(bad_line("UNREACHABLE", "canary", cap[1].to_owned()));
            }
            None
        }
        "orca-host-check" => {
            static RE: OnceLock<regex::Regex> = OnceLock::new();
            let re = RE.get_or_init(|| regex::python(r"(?i)ORCA HOST CHECK FAIL on (\S+)").expect("the orca-host pattern compiles"));
            if let Some(cap) = re.captures(first) {
                return Some(bad_line("FAIL", "orca-host", cap[1].to_owned()));
            }
            None
        }
        "auto-meld" => {
            static RE: OnceLock<regex::Regex> = OnceLock::new();
            let re = RE.get_or_init(|| regex::python(r"PROBLEM:\s*task/(\d+)").expect("the meld-problem pattern compiles"));
            if let Some(cap) = re.captures(first) {
                return Some(bad_line("PROBLEM", "meld-problem", format!("task/{}", &cap[1])));
            }
            None
        }
        _ => None,
    }
}

/// Free text with every digit folded to a space and whitespace collapsed: the same fault at a new count or
/// temperature is one subject.
fn fold_digits(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_ascii_digit() { ' ' } else { c })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

// ---------------------------------------------------------------------------
// Latch state
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Clone)]
struct Fingerprint {
    count: usize,
    first: Option<String>,
    last: String,
    ids: Vec<String>,
    asked: bool,
    asked_at: f64,
    last_ts: f64,
    room: String,
}

#[derive(Debug, Default)]
struct State {
    /// room -> (dev, ino, off): the byte offset processed through, on the file identity it was read from.
    rooms: BTreeMap<String, (u64, u64, u64)>,
    fps: BTreeMap<(String, String, String), Fingerprint>,
    /// answer-target row id -> the answering row's ts (kept only while a live !asked streak names it).
    answered: BTreeMap<String, f64>,
    /// (sender, owner) -> the `now` of the program's last ask to that keeper: the 24 h cooldown bound.
    cool: BTreeMap<(String, String), f64>,
    /// Row ids already folded (rotation replay guard), oldest first.
    seen: VecDeque<String>,
    seen_set: HashSet<String>,
}

impl State {
    fn from_latch(m: Map<String, Value>) -> State {
        let mut st = State::default();
        if let Some(rooms) = m.get("rooms").and_then(Value::as_object) {
            for (room, v) in rooms {
                let (Some(dev), Some(ino), Some(off)) = (
                    v.get("dev").and_then(Value::as_u64),
                    v.get("ino").and_then(Value::as_u64),
                    v.get("off").and_then(Value::as_u64),
                ) else { continue };
                st.rooms.insert(room.clone(), (dev, ino, off));
            }
        }
        if let Some(fps) = m.get("fps").and_then(Value::as_object) {
            for (key, v) in fps {
                // sender\x1fkind\x1fsubject; a two-field key from before subjects existed reads as kind with none.
                let mut parts = key.splitn(3, '\u{1f}');
                let (Some(sender), Some(kind)) = (parts.next(), parts.next()) else { continue };
                let subject = parts.next().unwrap_or("");
                let ids = v.get("ids").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).map(str::to_owned).collect();
                st.fps.insert(
                    (sender.to_owned(), kind.to_owned(), subject.to_owned()),
                    Fingerprint {
                        count: v.get("n").and_then(Value::as_u64).unwrap_or(0) as usize,
                        first: v.get("first").and_then(Value::as_str).map(str::to_owned),
                        last: v.get("last").and_then(Value::as_str).unwrap_or("").to_owned(),
                        ids,
                        asked: v.get("asked").and_then(Value::as_bool).unwrap_or(false),
                        asked_at: v.get("asked_at").and_then(Value::as_f64).unwrap_or(0.0),
                        last_ts: v.get("last_ts").and_then(Value::as_f64).unwrap_or(0.0),
                        room: v.get("room").and_then(Value::as_str).unwrap_or("").to_owned(),
                    },
                );
            }
        }
        if let Some(answered) = m.get("answered").and_then(Value::as_object) {
            for (id, ts) in answered {
                if let Some(ts) = ts.as_f64() {
                    st.answered.insert(id.clone(), ts);
                }
            }
        }
        if let Some(cool) = m.get("cool").and_then(Value::as_object) {
            for (key, ts) in cool {
                let mut parts = key.splitn(2, '\u{1f}');
                let (Some(sender), Some(owner)) = (parts.next(), parts.next()) else { continue };
                if let Some(ts) = ts.as_f64() {
                    st.cool.insert((sender.to_owned(), owner.to_owned()), ts);
                }
            }
        }
        if let Some(seen) = m.get("seen").and_then(Value::as_array) {
            for id in seen.iter().filter_map(Value::as_str) {
                if st.seen_set.insert(id.to_owned()) {
                    st.seen.push_back(id.to_owned());
                }
            }
        }
        st
    }

    fn to_latch(&self) -> Map<String, Value> {
        let mut m = Map::new();
        m.insert("v".into(), json!(1));
        m.insert(
            "rooms".into(),
            Value::Object(
                self.rooms
                    .iter()
                    .map(|(room, (dev, ino, off))| (room.clone(), json!({"dev": dev, "ino": ino, "off": off})))
                    .collect(),
            ),
        );
        m.insert(
            "fps".into(),
            Value::Object(
                self.fps
                    .iter()
                    .filter(|(_, fp)| fp.count > 0 || fp.asked || fp.first.is_some())
                    .map(|((sender, kind, subject), fp)| {
                        (
                            format!("{sender}\u{1f}{kind}\u{1f}{subject}"),
                            json!({
                                "n": fp.count, "first": fp.first, "last": fp.last, "ids": fp.ids,
                                "asked": fp.asked, "asked_at": fp.asked_at, "last_ts": fp.last_ts, "room": fp.room,
                            }),
                        )
                    })
                    .collect(),
            ),
        );
        m.insert("answered".into(), Value::Object(self.answered.iter().map(|(id, ts)| (id.clone(), json!(ts))).collect()));
        m.insert(
            "cool".into(),
            Value::Object(
                self.cool
                    .iter()
                    .map(|((sender, owner), ts)| (format!("{sender}\u{1f}{owner}"), json!(ts)))
                    .collect(),
            ),
        );
        m.insert("seen".into(), Value::Array(self.seen.iter().map(|id| json!(id)).collect()));
        m
    }

    /// Fold `id` into the seen ring, dropping the oldest past the cap.
    fn note_seen(&mut self, id: &str) {
        if self.seen_set.insert(id.to_owned()) {
            self.seen.push_back(id.to_owned());
            while self.seen.len() > SEEN_MAX {
                if let Some(old) = self.seen.pop_front() {
                    self.seen_set.remove(&old);
                }
            }
        }
    }

    /// Keep answered ids only while a live, not-yet-asked streak names them: an answer to a row no streak holds can
    /// never matter again (the row is never reprocessed), and an asked streak never checks again.
    fn prune_answered(&mut self) {
        let live: HashSet<&str> = self
            .fps
            .values()
            .filter(|fp| !fp.asked)
            .flat_map(|fp| fp.ids.iter().map(String::as_str))
            .collect();
        self.answered.retain(|id, _| live.contains(id.as_str()));
    }
}

fn load_latch(path: &Path) -> Result<Option<State>, String> {
    match fleetd_infra::filecache::read_bounded(path, 4 << 20) {
        Ok(bytes) => match serde_json::from_slice::<Value>(&bytes) {
            Ok(Value::Object(m)) => Ok(Some(State::from_latch(m))),
            _ => Err(format!("{} is not a JSON object", path.display())),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("reading {}: {e}", path.display())),
    }
}

fn save_latch(path: &Path, state: &State) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        create_private_dirs(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    let body = serde_json::to_vec(&state.to_latch()).map_err(|e| e.to_string())?;
    replace_atomic(path, &body, ReplaceOptions { mode: 0o600 }).map_err(|e| format!("writing {}: {e:?}", path.display()))
}

// ---------------------------------------------------------------------------
// Row gates
// ---------------------------------------------------------------------------

/// Whether the row names a seat: its `dm` or `rfrom` field, its `addressees` stamp, or an `@mention` in its text that
/// resolves to one (needs_act::mentions_any strips code spans and reads boundaries). Broadcast tokens name everyone,
/// not a seat, and do not count as naming somebody.
fn names_a_seat(row: &Row, text: &str, seat_names: &[String]) -> bool {
    for key in ["dm", "rfrom"] {
        if let Some(v) = row.get(key) {
            if truthy(Some(v)) && names::names_match(&py_str(v), seat_names.iter()) {
                return true;
            }
        }
    }
    if let Some(addrs) = row.get("addressees").and_then(Value::as_array) {
        for a in addrs {
            let Some(a) = a.as_object() else { continue };
            for key in ["canonical", "raw"] {
                if let Some(v) = a.get(key).and_then(Value::as_str) {
                    if names::names_match(v, seat_names.iter()) {
                        return true;
                    }
                }
            }
        }
    }
    needs_act::mentions_any(text, seat_names) || bare_names(text, seat_names)
}

fn bare_names(text: &str, seat_names: &[String]) -> bool {
    let low = text.to_lowercase();
    let bytes = low.as_bytes();
    seat_names.iter().any(|name| {
        let n = name.to_lowercase();
        if n.len() < 4 {
            return false;
        }
        let mut from = 0;
        while let Some(at) = low[from..].find(&n) {
            let i = from + at;
            from = i + 1;
            let before = i.checked_sub(1).map(|j| bytes[j]);
            let after = bytes.get(i + n.len()).copied();
            let blocked = |b: Option<u8>| b.is_some_and(|b| b.is_ascii_alphanumeric() || b == b'_');
            if !blocked(before) && !blocked(after) {
                return true;
            }
        }
        false
    })
}

/// Whether the row's first TAG_WINDOW chars carry an `[ACT]` or `[ASK]` tag (the replay's `\[(ACT|ASK)\b` on the head).
fn declares_act_or_ask(text: &str) -> bool {
    let head: String = text.chars().take(TAG_WINDOW).collect();
    address::has_tag(&head, "ACT") || address::has_tag(&head, "ASK")
}

fn row_text(row: &Row) -> &str {
    row.get("text").and_then(Value::as_str).unwrap_or("")
}

fn row_id(row: &Row) -> Option<&str> {
    row.get("id").and_then(Value::as_str).filter(|s| !s.is_empty())
}

fn row_epoch(row: &Row, now: f64) -> f64 {
    pending::epoch(row.get("ts")).map(|e| e as f64).unwrap_or(now)
}

// ---------------------------------------------------------------------------
// Owner resolution and the ask
// ---------------------------------------------------------------------------

/// Whose the program `sender` is, and why: the keeper of its name, else of a path its row names, else the lead of the
/// room's project ([`fleetd_seats::realms::Realms::told`]), each through its rest or rename stand-in.
fn owner_for(store: &ChatStore, settings: &Settings, room: &str, sender: &str, text: &str, now: f64) -> (Option<String>, String) {
    // `settings_root` is the estate global the seats duty reads its registry, rests and roster views from
    // (ChatStore::global_dir is the front's state root beneath it, where the seat records are).
    let realms = fleetd_seats::realms::Realms {
        global: store.settings_root(), state_root: &store.global_dir, chat_dir: Some(&store.chat_dir), setting: &|key| settings.lookup(key), now,
    };
    realms.told(asks_of(sender, text).iter().map(String::as_str), Some(room))
}

/// What an alarm is looked up by: its program, then the paths its row names.
fn asks_of(sender: &str, text: &str) -> Vec<String> {
    let paths = text.split(|c: char| c.is_whitespace() || "()[]<>`'\",;".contains(c)).map(|w| w.trim_end_matches(['.', ':'])).filter(|w| w.contains('/') && !w.contains("://")).take(PATHS_MAX);
    std::iter::once(sender).chain(paths).map(str::to_owned).collect()
}

/// The one [ACT] row: the program, the class, both row ids, the room, the subject the news is about, and the owner it is addressed to.
fn act_text(sender: &str, news: &BadNews, fp: &Fingerprint, owner: Option<&str>, why: &str) -> String {
    let n = fp.count.max(2);
    let to = owner.map(|o| format!("@{o} ")).unwrap_or_default();
    let first = fp.first.as_deref().unwrap_or(fp.last.as_str());
    let subject: String = news.subject.chars().take(160).collect();
    let about = if subject.is_empty() { String::new() } else { format!(" about {subject}") };
    format!(
        "{to}[ACT] {sender} posted the same unanswered {} news {n} times in #{}{about}: rows {first} and {}. Asked once ({why}); please look.",
        news.class, fp.room, fp.last
    )
}

// ---------------------------------------------------------------------------
// The sweep
// ---------------------------------------------------------------------------

/// One resident pass: fold every newly appended chat row into the repeat-ask fingerprints and post the one [ACT] a
#[cfg(unix)]
fn file_id(meta: &std::fs::Metadata) -> (u64, u64) {
    (meta.dev(), meta.ino())
}

#[cfg(not(unix))]
fn file_id(_meta: &std::fs::Metadata) -> (u64, u64) {
    (0, 0)
}

/// Find `(dev, ino, last_complete_end)` for baseline without reading the whole room log.
fn baseline_end(path: &Path) -> Option<(u64, u64, u64)> {
    // fail-open-allow: absent, non-regular, or unreadable room log is skipped on baseline matching read_checked
    let mut f = open_no_follow(path, std::fs::OpenOptions::new().read(true), true).ok()?;
    let meta = f.metadata().ok()?;
    if !meta.is_file() {
        return None;
    }
    let (dev, ino) = file_id(&meta);
    let len = meta.len();
    if len == 0 {
        return None;
    }
    let mut last = [0u8; 1];
    if f.seek(SeekFrom::Start(len - 1)).is_ok() && f.read_exact(&mut last).is_ok() && last[0] == b'\n' {
        return Some((dev, ino, len));
    }
    let start = len.saturating_sub(65_536);
    f.seek(SeekFrom::Start(start)).ok()?;
    let mut tail = Vec::new();
    (&f).take(len - start).read_to_end(&mut tail).ok()?;
    let last_nl = tail.iter().rposition(|&b| b == b'\n');
    let after = last_nl.map_or(0, |i| i + 1);
    let trailing = &tail[after..];
    if !trailing.iter().all(u8::is_ascii_whitespace)
        && matches!(fleetd_infra::json::decode::<Value>(trailing), Ok(Value::Object(_)))
    {
        return Some((dev, ino, len));
    }
    last_nl.map(|i| (dev, ino, start + i as u64 + 1))
}

struct RoomDelta {
    dev: u64,
    ino: u64,
    rows: Vec<(u64, Row)>,
}

/// Stream only complete JSON object rows appended past `prior` without touching `chat.rows.hold`.
/// Unchanged rooms (`(dev, ino)` match and `len == off`) return after one `symlink_metadata` (0 B read).
fn read_room_delta(path: &Path, prior: Option<(u64, u64, u64)>) -> Option<RoomDelta> {
    let smeta = std::fs::symlink_metadata(path).ok()?;
    if !smeta.file_type().is_file() {
        return None;
    }
    let (sdev, sino) = file_id(&smeta);
    let slen = smeta.len();
    if let Some((pdev, pino, poff)) = prior {
        if (sdev, sino) == (pdev, pino) && slen == poff {
            return Some(RoomDelta { dev: sdev, ino: sino, rows: Vec::new() });
        }
    }
    // fail-open-allow: absent, symlink, or unreadable room log is skipped matching read_checked
    let mut f = open_no_follow(path, std::fs::OpenOptions::new().read(true), true).ok()?;
    let meta = f.metadata().ok()?;
    if !meta.is_file() {
        return None;
    }
    let (dev, ino) = file_id(&meta);
    let len = meta.len();
    let start = prior
        .filter(|&(d, i, o)| (d, i) == (dev, ino) && o <= len)
        .map_or(0, |(_, _, o)| o);
    if start == len {
        return Some(RoomDelta { dev, ino, rows: Vec::new() });
    }
    f.seek(SeekFrom::Start(start)).ok()?;
    let mut reader = BufReader::with_capacity(64 * 1024, (&f).take(len - start));
    let mut pos = start;
    let mut buf = Vec::new();
    let mut rows = Vec::new();
    loop {
        buf.clear();
        let n = reader.read_until(b'\n', &mut buf).ok()?;
        if n == 0 {
            break;
        }
        let has_nl = buf.ends_with(b"\n");
        let slice = buf.strip_suffix(b"\n").unwrap_or(&buf);
        if !slice.iter().all(u8::is_ascii_whitespace) {
            if let Ok(Value::Object(row)) = fleetd_infra::json::decode::<Value>(slice) {
                rows.push((pos + n as u64, row));
            } else if !has_nl {
                break;
            }
        } else if !has_nl {
            break;
        }
        pos += n as u64;
    }
    Some(RoomDelta { dev, ino, rows })
}

const REPEAT_ASK_N: usize = 2;
const REPEAT_ASK_WINDOW_S: f64 = 604_800.0;
const REPEAT_ASK_FRESH_S: f64 = 21_600.0;
const REPEAT_ASK_REARM_S: f64 = 86_400.0;
const REPEAT_ASK_SKIP: &[&str] = &["voice-front"];

/// twice-answered streak earns. Baseline on the first pass (no latch): the logs are marked read through their current
/// ends and nothing is counted, so a new front never floods the fleet with its backlog.
const REPEAT_ASK_COOLDOWN_S: f64 = 86_400.0;

pub fn sweep(store: &ChatStore, settings: &Settings, root: &Path, now: f64) -> Result<Swept, String> {
    sweep_with_cooldown(store, settings, root, now, REPEAT_ASK_COOLDOWN_S)
}

fn sweep_with_cooldown(store: &ChatStore, settings: &Settings, root: &Path, now: f64, cooldown_s: f64) -> Result<Swept, String> {
    use fleetd_infra::settings_spec::repeat_ask as spec;
    let mut out = Swept::default();
    if !settings.spec_bool(&spec::ENABLED) {
        return Ok(out);
    }
    let n_repeat = REPEAT_ASK_N;
    let window_s = REPEAT_ASK_WINDOW_S;
    let fresh_s = REPEAT_ASK_FRESH_S;
    let rearm_s = REPEAT_ASK_REARM_S;
    let skip: HashSet<String> = REPEAT_ASK_SKIP.iter().map(|s| (*s).to_owned()).collect();

    let path = latch_path(root);
    let Some(mut state) = load_latch(&path)? else {
        // Baseline: mark every room read through its current end; count and ask nothing.
        let mut state = State::default();
        for room in crate::read::list_room_names(store, false).map_err(|e| e.to_string())? {
            if room.starts_with(DM_PREFIX) {
                continue;
            }
            if let Some((dev, ino, end)) = baseline_end(&store.room_path(&room)) {
                state.rooms.insert(room, (dev, ino, end));
            }
        }
        save_latch(&path, &state)?;
        return Ok(out);
    };

    let (roster_rows, _) = roster::roster_checked_shared(store);
    let seat_names = roster::registered_names(&roster_rows, now as i64);
    let owners: HashSet<String> = needs_act::owner_names(settings).into_iter().collect();

    let mut post_err: Option<String> = None;
    let mut dirty = false;
    for room in crate::read::list_room_names(store, false).map_err(|e| e.to_string())? {
        if room.starts_with(DM_PREFIX) {
            continue;
        }
        let prior = state.rooms.get(&room).copied();
        let Some(RoomDelta { dev, ino, rows }) = read_room_delta(&store.room_path(&room), prior) else { continue };
        if rows.is_empty() {
            continue;
        }
        dirty = true;
        for (end, row) in &rows {
            // Every appended row advances the room's offset, folded or not.
            state.rooms.insert(room.clone(), (dev, ino, *end));
            // Every row's structural answers feed the answered set; the end-of-pass prune keeps only live streaks'.
            // An answering row needs no id of its own, so this runs before the seen check.
            let ep = row_epoch(row, now);
            for id in answer_of(row).0 {
                state.answered.insert(id, ep);
            }
            // A row older than the streak window is history, not news: however it reached the fold (a cold latch, a rewritten
            // log), it never counts.
            if now - ep > window_s {
                continue;
            }
            let Some(rid) = row_id(row).map(str::to_owned) else { continue };
            if state.seen_set.contains(&rid) {
                continue;
            }
            state.note_seen(&rid);
            let Some(cls) = candidate(row, &seat_names, &owners, &skip) else { continue };
            match cls {
                Line::Clear => {
                    let sender = sender_of(row);
                    for ((s, _, _), fp) in state.fps.iter_mut() {
                        if s.as_str() != sender {
                            continue;
                        }
                        fp.count = 0;
                        fp.ids.clear();
                        fp.first = None;
                        if ep - fp.asked_at > rearm_s {
                            fp.asked = false;
                            fp.asked_at = 0.0;
                        }
                    }
                }
                Line::Neutral => {}
                Line::Bad(news) => {
                    out.counted += 1;
                    if fold_bad(&mut state, row, &rid, &news, &room, ep, now, window_s, fresh_s, n_repeat, rearm_s, cooldown_s, settings, store, root, &mut post_err, &mut out.alarms) {
                        out.asked += 1;
                    }
                }
            }
        }
    }
    // Cooldown marks older than the span can never suppress again; drop them with the latch write.
    if cooldown_s > 0.0 {
        state.cool.retain(|_, ts| now - *ts < cooldown_s);
    }
    let before_ans = state.answered.len();
    state.prune_answered();
    if dirty || state.answered.len() != before_ans {
        save_latch(&path, &state)?;
    }
    match post_err {
        Some(why) => Err(why),
        None => Ok(out),
    }
}

/// The sender gate + addressed gate + first-line class of one row; `None` when the row is not a candidate at all.
fn candidate(row: &Row, seat_names: &[String], owners: &HashSet<String>, skip: &HashSet<String>) -> Option<Line> {
    let from = row.get("from").and_then(Value::as_str).unwrap_or("").trim();
    if from.is_empty() {
        return None;
    }
    let sender = from.to_lowercase();
    if skip.contains(&sender) || owners.contains(&sender) || names::names_match(from, seat_names.iter()) {
        return None;
    }
    if truthy(row.get("ack")) || truthy(row.get("react")) || truthy(row.get("ambient")) {
        return None;
    }
    let text = row_text(row);
    if text.is_empty() || declares_act_or_ask(text) || names_a_seat(row, text, seat_names) {
        return None;
    }
    Some(program_news(&sender, text).unwrap_or_else(|| classify(text)))
}

fn sender_of(row: &Row) -> String {
    row.get("from").and_then(Value::as_str).unwrap_or("").trim().to_lowercase()
}

/// Fold one bad-news row into its `(sender, kind, subject)` streak; on reaching `n_repeat` unanswered rows, post the
/// one [ACT] (or reset the streak when an answered id stands in it). -> whether an [ACT] went out.
#[allow(clippy::too_many_arguments)]
fn fold_bad(
    state: &mut State,
    row: &Row,
    rid: &str,
    news: &BadNews,
    room: &str,
    ep: f64,
    now: f64,
    window_s: f64,
    fresh_s: f64,
    n_repeat: usize,
    rearm_s: f64,
    cooldown_s: f64,
    settings: &Settings,
    store: &ChatStore,
    root: &Path,
    post_err: &mut Option<String>,
    alarms: &mut Vec<Alarm>,
) -> bool {
    let sender = sender_of(row);
    let key = (sender.clone(), news.kind.clone(), news.subject.clone());
    let fp = state.fps.entry(key).or_default();
    if fp.first.is_none() {
        fp.count = 0;
        fp.ids.clear();
        fp.first = Some(rid.to_owned());
    }
    if fp.last_ts > 0.0 && ep - fp.last_ts > window_s {
        fp.count = 0;
        fp.asked = false;
        fp.asked_at = 0.0;
        fp.ids.clear();
        fp.first = Some(rid.to_owned());
    }
    fp.count += 1;
    fp.last = rid.to_owned();
    fp.last_ts = ep;
    fp.room = room.to_owned();
    if fp.ids.len() < IDS_MAX {
        fp.ids.push(rid.to_owned());
    }
    if fp.count < n_repeat || fp.asked {
        return false;
    }
    if fp.ids.iter().any(|id| state.answered.contains_key(id)) {
        fp.count = 0;
        fp.ids.clear();
        fp.first = None;
        if ep - fp.asked_at > rearm_s {
            fp.asked = false;
            fp.asked_at = 0.0;
        }
        return false;
    }
    // The ask is about NOW: a streak whose newest row is older than REPEAT_ASK_FRESH_S is a backlog replay or
    // news that has had its chance, not live noise — the count keeps, but nothing pages (a fresh row later asks).
    // 0 lifts the gate. Live rows fold seconds after they post, so this never fires in normal operation.
    if fresh_s > 0.0 && now - ep > fresh_s {
        return false;
    }
    let from = row.get("from").and_then(Value::as_str).unwrap_or("").trim().to_owned();
    let (owner, why) = owner_for(store, settings, room, &from, row_text(row), now);
    // One program pages one keeper once per cooldown span: inside the span the streak still latches
    // asked — the keeper was already told, and a churn of distinct subjects cannot page it all window. The episode
    // re-arms on the same clear/answer/window rules as a posted one, so nothing bursts when the span ends.
    let cool_key = (sender.clone(), owner.clone().unwrap_or_default());
    if cooldown_s > 0.0 && state.cool.get(&cool_key).is_some_and(|last| now - last < cooldown_s) {
        fp.asked = true;
        fp.asked_at = ep;
        return false;
    }
    let text = act_text(&from, news, fp, owner.as_deref(), &why);
    let key = format!("repeat-ask:{sender}:{}:{:016x}:{}", news.kind, fnv1a(news.subject.as_bytes()), fp.first.as_deref().unwrap_or(rid));
    if settings.spec_bool(&fleetd_infra::settings_spec::repeat_ask::SHADOW) {
        // Shadow: the ask is recorded, never posted — the streak still latches asked so one episode writes one line.
        let record = json!({
            "at": now, "room": room, "sender": from, "class": news.class,
            "kind": news.kind, "subject": news.subject,
            "ids": fp.ids, "owner": owner, "why": why, "text": text,
        });
        // The append's error is carried through post_err and the pass reports it; a shadow write that fails posts
        // nothing and is retried next pass — nothing fails open.
        let wrote = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(shadow_path(root)) // fail-open-allow: error carried via post_err; a failed shadow write posts nothing
            .and_then(|mut f| writeln!(f, "{record}"));
        return match wrote {
            Ok(()) => {
                fp.asked = true;
                fp.asked_at = ep;
                state.cool.insert(cool_key, now);
                true
            }
            Err(e) => {
                if post_err.is_none() {
                    *post_err = Some(format!("repeat-ask shadow record: {e}"));
                }
                false
            }
        };
    }
    let seed = crate::agreement::load_machine_seed(store).ok().flatten();
    match crate::post::machine_row(store, room, SENDER, &text, seed.as_ref(), Some(key.as_str())) {
        Ok(_) => {
            fp.asked = true;
            fp.asked_at = ep;
            state.cool.insert(cool_key, now);
            if let Some(to) = owner {
                alarms.push(Alarm { asks: asks_of(&from, row_text(row)), to, text });
            }
            true
        }
        Err(e) => {
            if post_err.is_none() {
                *post_err = Some(e.to_string());
            }
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    struct ScratchDir(PathBuf);
    impl ScratchDir {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "fleetd-chat-repeatask-{tag}-{}-{}",
                std::process::id(),
                crate::cursor::now_ns()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(dir.join("chat/dm")).unwrap();
            Self(dir)
        }
        fn chat_dir(&self) -> PathBuf {
            self.0.join("chat")
        }
    }
    impl Drop for ScratchDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn setup_store(tag: &str) -> (ScratchDir, ChatStore, Settings) {
        let scratch = ScratchDir::new(tag);
        std::fs::write(
            scratch.chat_dir().join(".roster.json"),
            json!({
                "alice": {"home_room": "ops", "family": "claude", "free_lanes": 2},
                "lead-seat": {"home_room": "seats", "family": "claude", "free_lanes": 1}
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(
            scratch.0.join("settings.json"),
            json!({"seats.integrator_seat": "lead-seat", "chat.repeat_ask_shadow": false}).to_string(),
        )
        .unwrap();
        let store = ChatStore::new(scratch.chat_dir(), scratch.0.clone());
        let settings = Settings::new(&scratch.0);
        (scratch, store, settings)
    }

    /// A settings.json override + fresh Settings for tests that lift one knob (the cooldown) in isolation.
    fn settings_over(dir: &Path, extra: Value) -> Settings {
        let mut m = serde_json::Map::new();
        m.insert("seats.integrator_seat".to_owned(), json!("lead-seat"));
        if let Value::Object(o) = extra {
            m.extend(o);
        }
        std::fs::write(dir.join("settings.json"), Value::Object(m).to_string()).unwrap();
        Settings::new(dir)
    }

    fn line(id: &str, from: &str, ts: &str, text: &str) -> String {
        format!("{}\n", json!({"id": id, "from": from, "ts": ts, "text": text}))
    }

    fn bad(id: &str, ts: &str) -> String {
        line(id, "node-rest.service", ts, "UNRESTED: node rest has not come back, still down")
    }

    fn append(path: &Path, rows: &[String]) {
        let mut f = std::fs::OpenOptions::new().append(true).open(path).unwrap();
        for r in rows {
            f.write_all(r.as_bytes()).unwrap();
        }
    }

    fn room_rows(store: &ChatStore, room: &str) -> Vec<Value> {
        let text = std::fs::read_to_string(store.room_path(room)).unwrap_or_default();
        text.lines().filter_map(|l| serde_json::from_str(l).ok()).collect()
    }

    fn acts(store: &ChatStore, room: &str) -> Vec<Value> {
        room_rows(store, room)
            .into_iter()
            .filter(|r| {
                r.get("text")
                    .and_then(Value::as_str)
                    .is_some_and(|t| t.contains("same unanswered") && t.contains("[ACT]"))
            })
            .collect()
    }

    const T0: &str = "2026-12-24T20:00:00Z";
    const NOW: f64 = 1_798_164_000.0;

    #[test]
    fn a_second_unanswered_repeat_posts_one_act_to_the_owner() {
        let (_scratch, store, settings) = setup_store("ask");
        let path = store.room_path("ops");
        std::fs::write(&path, line("n-0", "chat", T0, "room opens")).unwrap();
        let pass = |now: f64| sweep(&store, &settings, &_scratch.0, now).unwrap();

        let first = pass(NOW);
        assert_eq!((first.asked, first.counted), (0, 0), "the first pass is the baseline");

        append(&path, &[bad("b-1", "2026-12-24T21:00:00Z")]);
        let second = pass(NOW);
        assert_eq!((second.asked, second.counted), (0, 1));
        assert!(acts(&store, "ops").is_empty(), "one repeat is not yet a streak");

        append(&path, &[bad("b-2", "2026-12-24T22:00:00Z")]);
        let third = pass(NOW);
        assert_eq!((third.asked, third.counted), (1, 1));
        let posted = acts(&store, "ops");
        assert_eq!(posted.len(), 1, "exactly one [ACT] row");
        let text = posted[0]["text"].as_str().unwrap();
        assert!(text.contains("@lead-seat"), "the owner is named: {text}");
        assert!(text.contains("node-rest.service"), "the program is named: {text}");
        assert!(text.contains("b-1") && text.contains("b-2"), "both row ids are named: {text}");
        assert!(text.contains("UNRESTED"), "the class is named: {text}");
        let told = Alarm { asks: vec!["node-rest.service".to_owned()], to: "lead-seat".to_owned(), text: text.to_owned() };
        assert_eq!(third.alarms, vec![told], "the posted ask is handed up for the expert open");

        append(&path, &[bad("b-3", "2026-12-24T23:00:00Z")]);
        let fourth = pass(NOW);
        assert_eq!((fourth.asked, fourth.counted), (0, 1), "the asked streak does not ask twice");
        assert_eq!(acts(&store, "ops").len(), 1);
    }

    /// chat.repeat_ask_shadow (explicitly enabled): the earned ask is written to
    /// .state/repeat-ask-shadow.jsonl, nothing posts, and the streak still latches so one episode writes one line.
    /// danger: reached-people: a shadow regression posts false [ACT] asks to seats, or drops the latch and floods the record
    #[test]
    fn shadow_mode_records_the_ask_and_posts_nothing() {
        let (scratch, store, _settings) = setup_store("shadow");
        std::fs::write(
            scratch.0.join("settings.json"),
            json!({"seats.integrator_seat": "lead-seat", "chat.repeat_ask_shadow": true}).to_string(),
        )
        .unwrap();
        let settings = Settings::new(&scratch.0);
        let path = store.room_path("ops");
        std::fs::write(&path, line("n-0", "chat", T0, "room opens")).unwrap();
        let pass = |now: f64| sweep(&store, &settings, &scratch.0, now).unwrap();
        pass(NOW);

        append(&path, &[bad("b-1", "2026-12-24T21:00:00Z"), bad("b-2", "2026-12-24T22:00:00Z")]);
        let out = pass(NOW);
        assert_eq!((out.asked, out.counted, out.alarms.len()), (1, 2, 0), "the streak still earns its ask, and shadow opens nothing");
        assert!(acts(&store, "ops").is_empty(), "shadow posts no [ACT] row");

        let shadow = std::fs::read_to_string(shadow_path(&scratch.0)).unwrap();
        let rows: Vec<Value> = shadow.lines().filter_map(|l| serde_json::from_str(l).ok()).collect();
        assert_eq!(rows.len(), 1, "one shadow line per episode");
        let rec = &rows[0];
        assert_eq!(rec["room"], "ops");
        assert_eq!(rec["sender"], "node-rest.service");
        assert_eq!(rec["class"], "UNRESTED");
        assert!(rec["text"].as_str().unwrap().contains("same unanswered"), "the would-be [ACT] text is kept: {rec}");
        assert!(rec["ids"].as_array().unwrap().iter().any(|i| i == "b-1"), "{rec}");

        append(&path, &[bad("b-3", "2026-12-24T23:00:00Z")]);
        let again = pass(NOW);
        assert_eq!(again.asked, 0, "the latched streak does not shadow twice");
        assert_eq!(std::fs::read_to_string(shadow_path(&scratch.0)).unwrap().lines().count(), 1);
    }

    /// An answer to any id in the streak resets it instead of asking (the 'unanswered' half of the rule).
    #[test]
    fn an_answered_streak_asks_nothing() {
        let (_scratch, store, settings) = setup_store("answered");
        let path = store.room_path("ops");
        std::fs::write(&path, line("n-0", "chat", T0, "room opens")).unwrap();
        let pass = |now: f64| sweep(&store, &settings, &_scratch.0, now).unwrap();
        pass(NOW);

        // The answer is structural: a reply_to naming the streak's row id.
        append(
            &path,
            &[
                bad("b-1", "2026-12-24T21:00:00Z"),
                format!(
                    "{}\n",
                    json!({"id": "a-2", "from": "alice", "ts": "2026-12-24T21:31:00Z", "reply_to": "b-1", "text": "on it"})
                ),
                bad("b-2", "2026-12-24T22:00:00Z"),
            ],
        );
        let out = pass(NOW);
        assert_eq!(out.asked, 0, "an answered streak resets instead of asking");
        assert!(acts(&store, "ops").is_empty());
    }

    /// A clear marker resets the count; inside REPEAT_ASK_REARM_S the ask stays latched (one episode pages once),
    /// past it the next repeat asks again.
    #[test]
    fn a_clear_rearms_the_ask_only_after_the_window() {
        let (scratch, store, _settings) = setup_store("rearm");
        // Rearm semantics in isolation: lift the per-keeper cooldown so only the rearm window decides.
        let settings = settings_over(&scratch.0, json!({"chat.repeat_ask_shadow": false}));
        let path = store.room_path("ops");
        std::fs::write(&path, line("n-0", "chat", T0, "room opens")).unwrap();
        let pass = |now: f64| sweep_with_cooldown(&store, &settings, &scratch.0, now, 0.0).unwrap();
        pass(NOW);

        append(&path, &[bad("b-1", "2026-12-24T21:00:00Z"), bad("b-2", "2026-12-24T22:00:00Z")]);
        assert_eq!(pass(NOW).asked, 1, "the second repeat asks");

        // Clear one hour after the ask: count resets, asked stays latched (rearm is 24h).
        append(&path, &[line("c-1", "node-rest.service", "2026-12-24T23:00:00Z", "CLEARED: node rest is back up")]);
        append(&path, &[bad("b-3", "2026-12-25T00:00:00Z"), bad("b-4", "2026-12-25T00:30:00Z")]);
        assert_eq!(pass(NOW).asked, 0, "inside the rearm window the episode does not page twice");
        assert_eq!(acts(&store, "ops").len(), 1);

        // Clear 30h after the ask: the window has passed, the streak re-arms and the next repeat asks again.
        // (A day later in row time, so the pass runs at a matching now — the fresh gate reads the row's own age.)
        append(&path, &[line("c-2", "node-rest.service", "2026-12-26T00:30:00Z", "RECOVERED: all clear")]);
        append(&path, &[bad("b-5", "2026-12-26T01:00:00Z"), bad("b-6", "2026-12-26T02:00:00Z")]);
        assert_eq!(pass(1_798_257_600.0).asked, 1, "past the rearm window a fresh episode asks again");
        assert_eq!(acts(&store, "ops").len(), 2);
    }

    /// Seats, owner names, addressed rows, routine tags, [ACT]/[ASK] rows and skip-listed senders never count.
    #[test]
    fn only_unaddressed_program_bad_news_counts() {
        let (_scratch, store, settings) = setup_store("gates");
        let path = store.room_path("ops");
        std::fs::write(&path, line("n-0", "chat", T0, "room opens")).unwrap();
        let pass = |now: f64| sweep(&store, &settings, &_scratch.0, now).unwrap();
        pass(NOW);

        append(
            &path,
            &[
                // a roster seat's bad news is a seat's own channel, not a program's repeat
                line("s-1", "alice", "2026-12-24T21:00:00Z", "node down, looking"),
                line("s-2", "alice", "2026-12-24T22:00:00Z", "node down, still looking"),
                // an addressed row names its owner already
                line("s-3", "node-rest.service", "2026-12-24T23:00:00Z", "@alice node is down again"),
                line("s-4", "node-rest.service", "2026-12-25T00:00:00Z", "@alice node is down again"),
                // a routine tag is not bad news
                line("s-5", "node-rest.service", "2026-12-25T00:30:00Z", "[FYI] node down was a false alarm"),
                line("s-6", "node-rest.service", "2026-12-25T01:00:00Z", "[FYI] node down was a false alarm"),
                // a row already carrying [ACT] is an ask, not news
                line("s-7", "node-rest.service", "2026-12-25T01:10:00Z", "[ACT] node down needs a look"),
                line("s-8", "node-rest.service", "2026-12-25T01:20:00Z", "[ACT] node down needs a look"),
                // the skip list (voice-front relays the owner's own voice)
                line("s-9", "voice-front", "2026-12-25T01:25:00Z", "UNRESTED: still down"),
                line("s-10", "voice-front", "2026-12-25T01:30:00Z", "UNRESTED: still down"),
            ],
        );
        let out = pass(NOW);
        assert_eq!(out.counted, 0, "no gated row counts: {out:?}");
        assert_eq!(out.asked, 0);
        assert!(acts(&store, "ops").is_empty());
    }

    /// A gap past REPEAT_ASK_WINDOW_S starts a new episode: last week's outage is not this week's. The pass
    /// runs at a now near each row's own time — the age and fresh gates read the row's epoch against it.
    #[test]
    fn the_window_starts_a_new_episode() {
        let (_scratch, store, settings) = setup_store("window");
        let path = store.room_path("ops");
        std::fs::write(&path, line("n-0", "chat", T0, "room opens")).unwrap();
        let na = 1_796_904_000.0;
        let nb = 1_797_681_600.0;
        let pass = |now: f64| sweep(&store, &settings, &_scratch.0, now).unwrap();
        pass(na);

        append(&path, &[bad("b-1", "2026-12-10T08:00:00Z")]);
        pass(na);
        // Nine days later the same class is a new episode, not a repeat.
        append(&path, &[bad("b-2", "2026-12-19T08:00:00Z")]);
        let out = pass(nb);
        assert_eq!((out.counted, out.asked), (1, 0), "a row past the window restarts the count");
        append(&path, &[bad("b-3", "2026-12-19T09:00:00Z")]);
        assert_eq!(pass(nb).asked, 1, "the new episode's second repeat asks");
        assert_eq!(acts(&store, "ops").len(), 1);
    }

    #[test]
    fn kind_and_subject_keep_different_news_apart() {
        let (scratch, store, _settings) = setup_store("kinds");
        // This test is about subjects never merging, not the per-keeper rate bound: lift the cooldown so
        // each subject's own ask is visible (the cooldown test below covers the bound).
        let settings = settings_over(&scratch.0, json!({"chat.repeat_ask_shadow": false}));
        let path = store.room_path("ops");
        std::fs::write(&path, line("n-0", "chat", T0, "room opens")).unwrap();
        let pass = |now: f64| sweep_with_cooldown(&store, &settings, &scratch.0, now, 0.0).unwrap();
        pass(NOW);

        append(
            &path,
            &[
                line("r-1", "auto-land", "2026-12-24T21:00:00Z", "fleet land read, fleet: fleet-demokc (gemini-agy) has read deadbeef00, which is not handed in yet: the door finds this when it comes: fail-closed guards audited clean"),
                line("r-2", "auto-land", "2026-12-24T21:05:00Z", "fleet land read, project-b: fleet-demokc (gemini-agy) has read cafe1234, which is not handed in yet: job_5f85c1976f2f green; fail-closed path audited"),
                line("r-3", "stale-bot", "2026-12-24T21:10:00Z", "fleet stale sweep: 2 row(s) untouched past 3d (no owner recorded)\n  alpha/16 139d \"stale title one\"\n  beta/3 133d \"stale title two\""),
                line("r-4", "stale-bot", "2026-12-24T21:15:00Z", "fleet stale sweep: 1 row(s) untouched past 3d (no owner recorded)\n  hub/7 140d \"another stale title\""),
                line("r-5", "stale-bot", "2026-12-24T21:20:00Z", "fleet stale sweep: 0 row(s) untouched past 3d\n  1 row(s) whose number stands in a commit on the trunk"),
                line("r-6", "auto-land", "2026-12-24T21:25:00Z", "fleet land, fleet, for alice: first red of fleetd-front suite duty11_keyless::the_journal_test on main at eb8410dded4e: its job says failed"),
                line("r-7", "auto-land", "2026-12-24T21:30:00Z", "fleet land, fleet, for alice, lead-seat: first red of fleetd-front suite_c fold_score::a_fleetd_answer on main at 63578df6ff47: its job says failed"),
                line("r-8", "box-booking", "2026-12-24T21:35:00Z", "box-booking marked the whole-box hold on node-d started (node-red: gates first while node-c and node-e are out for hardware): its run is live"),
                line("r-9", "box-booking", "2026-12-24T21:40:00Z", "box-booking marked the whole-box hold on node-d started (node-red: gates first while node-c and node-e are out for hardware): still live"),
                line("r-10", "fab-queue-alarm-native", "2026-12-24T21:45:00Z", "FAB ALARM (native site reader):\n\nCLEARED: cost:suite:clippy"),
                line("r-11", "fab-queue-alarm-native", "2026-12-24T21:50:00Z", "FAB ALARM (native site reader):\n\nCLEARED: cost:suite:mac-check, land-basket:parted"),
                line("eef8da26541f", "fab-queue-alarm-native", "2026-12-27T16:32:00Z", "FAB ALARM (native site reader):\n\nCLEARED: idle-box:node-a\nidle-box:node-a ended at 2026-12-27T16:22Z"),
                line("3c681109f14b", "fab-queue-alarm-native", "2026-12-27T17:46:00Z", "FAB ALARM (native site reader):\n\nCLEARED: idle-box:node-a\nidle-box:node-a ended at 2026-12-27T17:36Z"),
            ],
        );
        let out = pass(NOW);
        assert_eq!(out.counted, 2, "only the two nonzero stale digests count as bad news: {out:?}");
        assert_eq!(out.asked, 0, "no red case asks: different subjects never merge");
        assert!(acts(&store, "ops").is_empty());

        // The same digest twice IS one piece of news — each subject streaks on its own.
        append(
            &path,
            &[
                line("d-1", "stale-bot", "2026-12-24T22:00:00Z", "fleet stale sweep: 2 row(s) untouched past 3d (no owner recorded)\n  alpha/16 139d \"stale title one\"\n  beta/3 133d \"stale title two\""),
                line("d-2", "stale-bot", "2026-12-24T22:05:00Z", "fleet stale sweep: 1 row(s) untouched past 3d (no owner recorded)\n  hub/7 140d \"another stale title\""),
            ],
        );
        let out2 = pass(NOW);
        assert_eq!(out2.asked, 2, "each digest's own subject streaks and asks once: {out2:?}");
        let posted = acts(&store, "ops");
        assert_eq!(posted.len(), 2);
        let texts: Vec<&str> = posted.iter().filter_map(|r| r["text"].as_str()).collect();
        assert!(texts.iter().any(|t| t.contains("alpha/16,beta/3")), "the first digest's subject: {texts:?}");
        assert!(texts.iter().any(|t| t.contains("hub/7")), "the second digest's subject: {texts:?}");

        // And the same unaddressed red twice asks, naming its subject (the suite and test).
        append(
            &path,
            &[
                line("t-1", "auto-land", "2026-12-24T22:30:00Z", "fleet land, fleet: first red of fleetd-front suite duty11_keyless::the_journal_test on main at eb8410dded4e: its job says failed"),
                line("t-2", "auto-land", "2026-12-24T23:00:00Z", "fleet land, fleet: first red of fleetd-front suite duty11_keyless::the_journal_test on main at eb8410dded4e: its job says failed"),
            ],
        );
        assert_eq!(pass(NOW).asked, 1, "the same red twice is one piece of news");
        let posted = acts(&store, "ops");
        assert_eq!(posted.len(), 3);
        assert!(posted[2]["text"].as_str().unwrap().contains("about fleetd-front suite duty11_keyless::the_journal_test"), "the subject is named: {}", posted[2]["text"]);
    }

    /// The program templates key the subject the way the program means it: the host an UNRESTED names, the
    /// host/path a SHORT cushion names, the host a node-down names — different subjects never share a streak.
    #[test]
    fn template_subjects_split_by_what_the_news_is_about() {
        let (scratch, store, _settings) = setup_store("subjects");
        // Subject-splitting in isolation: the per-keeper cooldown would hold node-b's ask behind node-a's
        // (same program, same keeper), so lift it here; the bound has its own test below.
        let settings = settings_over(&scratch.0, json!({"chat.repeat_ask_shadow": false}));
        let path = store.room_path("ops");
        std::fs::write(&path, line("n-0", "chat", T0, "room opens")).unwrap();
        let pass = |now: f64| sweep_with_cooldown(&store, &settings, &scratch.0, now, 0.0).unwrap();
        pass(NOW);

        append(
            &path,
            &[
                line("u-1", "node-rest.service", "2026-12-24T21:00:00Z", "node-rest node-a: UNRESTED, 4 nights without a completed rest (since 2026-12-20)"),
                line("u-2", "node-rest.service", "2026-12-24T21:30:00Z", "node-rest node-b: UNRESTED, 4 nights without a completed rest (since 2026-12-20)"),
                line("u-3", "node-rest.service", "2026-12-24T22:00:00Z", "node-rest node-a: UNRESTED, 5 nights without a completed rest (since 2026-12-20)"),
                line("u-4", "node-rest.service", "2026-12-24T22:30:00Z", "node-rest node-b: UNRESTED, 5 nights without a completed rest (since 2026-12-20)"),
                // the same host twice more is the same news: each host asks once, about its own name
                line("u-5", "node-rest.service", "2026-12-24T23:00:00Z", "node-rest node-a: UNRESTED, 6 nights without a completed rest (since 2026-12-20)"),
                line("u-6", "node-rest.service", "2026-12-24T23:30:00Z", "node-rest node-b: UNRESTED, 6 nights without a completed rest (since 2026-12-20)"),
                // a SHORT cushion on one host/path, a node-down on another host, a hardware alert — each its own subject
                line("u-7", "root-cushion", "2026-12-25T00:00:00Z", "[MEASURED] node-c / cushion: 102G free of 466G (keep 125G, act <85G, alarm <60G) -> SHORT"),
                line("u-8", "root-cushion", "2026-12-25T00:30:00Z", "[MEASURED] node-c / cushion: 98G free of 466G (keep 125G, act <85G, alarm <60G) -> SHORT"),
                line("u-9", "node-down-watch", "2026-12-25T01:00:00Z", "fab node down: node-c (10m, probe rc 255: ssh: connect to host 192.0.2.7 port 22: No route to host)"),
                line("u-10", "hw-vitals", "2026-12-25T01:30:00Z", "hardware ALERT (owner paged: yes)\nnode-a: HardwareCorrupted 28 kB: the kernel poisoned and took that memory offline (a failing DIMM)"),
                line("u-11", "hw-vitals", "2026-12-25T01:40:00Z", "hardware ALERT (owner paged: yes)\nnode-a: HardwareCorrupted 31 kB: the kernel poisoned and took that memory offline (a failing DIMM)"),
            ],
        );
        let out = pass(NOW);
        // counted: 6 unrested + 2 cushion + 1 node-down + 2 hw = 11 bad rows
        assert_eq!(out.counted, 11, "{out:?}");
        // asked: node-a at u-3, node-b at u-4 (each host's own streak), cushion at u-8, hw-alert at u-11 — 4 asks
        assert_eq!(out.asked, 4, "{out:?}");
        let posted = acts(&store, "ops");
        assert_eq!(posted.len(), 4);
        let texts: Vec<&str> = posted.iter().filter_map(|r| r["text"].as_str()).collect();
        assert!(texts.iter().any(|t| t.contains("about node-a")), "node-a's own streak: {texts:?}");
        assert!(texts.iter().any(|t| t.contains("about node-b")), "node-b's own streak: {texts:?}");
        assert!(texts.iter().any(|t| t.contains("about node-c/cushion")), "the cushion subject: {texts:?}");
        assert!(texts.iter().any(|t| t.contains("node-a:HardwareCorrupted")), "the hardware subject: {texts:?}");
    }

    #[test]
    fn a_backlog_replay_counts_but_never_asks() {
        let (_scratch, store, settings) = setup_store("fresh");
        let path = store.room_path("ops");
        std::fs::write(&path, line("n-0", "chat", T0, "room opens")).unwrap();
        let pass = |now: f64| sweep(&store, &settings, &_scratch.0, now).unwrap();
        pass(NOW);

        // Fifteen-day-old rows: past the window, they never count at all.
        append(
            &path,
            &[
                line("o-1", "some-bot", "2026-12-10T01:00:00Z", "node down on node-d, still unreachable"),
                line("o-2", "some-bot", "2026-12-10T02:00:00Z", "node down on node-d, still unreachable"),
            ],
        );
        let out = pass(NOW);
        assert_eq!((out.counted, out.asked), (0, 0), "rows past the window are history: {out:?}");

        // Sixteen-hour-old rows: inside the window they count, but past fresh_s they cannot ask.
        append(
            &path,
            &[
                line("o-3", "some-bot", "2026-12-24T10:00:00Z", "node down on node-d, still unreachable"),
                line("o-4", "some-bot", "2026-12-24T11:00:00Z", "node down on node-d, still unreachable"),
            ],
        );
        let out = pass(NOW);
        assert_eq!((out.counted, out.asked), (2, 0), "a stale streak counts but does not page: {out:?}");
        assert!(acts(&store, "ops").is_empty());

        // The next fresh row is the news again: the ask fires and names the streak's own rows.
        append(&path, &[line("o-5", "some-bot", "2026-12-25T01:00:00Z", "node down on node-d, still unreachable")]);
        let out = pass(NOW);
        assert_eq!(out.asked, 1, "a fresh row asks for the whole streak: {out:?}");
        let posted = acts(&store, "ops");
        assert_eq!(posted.len(), 1);
        let text = posted[0]["text"].as_str().unwrap();
        assert!(text.contains("o-3") && text.contains("o-5"), "first and latest ids: {text}");
    }

    /// chat.repeat_ask_enabled=false counts and asks nothing.
    #[test]
    fn disabled_counts_nothing() {
        let scratch = ScratchDir::new("off");
        std::fs::write(scratch.chat_dir().join(".roster.json"), "{}").unwrap();
        std::fs::write(scratch.0.join("settings.json"), json!({"chat.repeat_ask_enabled": false}).to_string()).unwrap();
        let store = ChatStore::new(scratch.chat_dir(), scratch.0.clone());
        let settings = Settings::new(&scratch.0);
        let path = store.room_path("ops");
        std::fs::write(&path, bad("b-1", "2026-12-24T21:00:00Z")).unwrap();
        append(&path, &[bad("b-2", "2026-12-24T22:00:00Z")]);
        let out = sweep(&store, &settings, &scratch.0, NOW).unwrap();
        assert_eq!((out.counted, out.asked), (0, 0));
        assert!(!scratch.0.join(".state/repeat-ask.json").exists(), "a disabled pass writes no latch");
    }

    /// danger: stuck: repeatask::sweep across 457 rooms must not read unchanged rooms whole or evict chat.rows.hold
    #[test]
    fn slice100_repeatask_reads_only_appended_bytes_without_thrashing_rows_hold() {
        let (scratch, store, settings) = setup_store("slice100-delta");
        let pad = "p".repeat(12_000);
        let mut big = String::with_capacity(1_600_000);
        for i in 0..130u32 {
            big.push_str(&line(&format!("bg-{i}"), "chat", T0, &pad));
        }
        for r in ["ops-0", "ops-1", "ops-2", "ops-3"] {
            std::fs::write(store.room_path(r), &big).unwrap();
        }
        let pass = |now: f64| sweep(&store, &settings, &scratch.0, now).unwrap();
        // 1. Baseline pass must not read all 4 x 1.6 MiB = 6.4 MiB rooms whole.
        let mark_base = fleetd_infra::proc::thread_read_mark();
        let out0 = pass(NOW);
        let base_rchar = fleetd_infra::proc::thread_read_delta(mark_base).expect("/proc/thread-self/io rchar");
        assert_eq!((out0.counted, out0.asked), (0, 0));
        assert!(base_rchar < 256_000, "baseline sweep must not read 6.4 MiB of rooms whole, read {base_rchar} B");

        // 2. Unchanged pass reads < 64 KiB total (0 room bytes).
        let mark_idle = fleetd_infra::proc::thread_read_mark();
        let out1 = pass(NOW);
        let idle_rchar = fleetd_infra::proc::thread_read_delta(mark_idle).expect("rchar");
        assert_eq!((out1.counted, out1.asked), (0, 0));
        assert!(idle_rchar < 65_536, "unchanged sweep must read < 64 KiB, read {idle_rchar} B");

        // 3. Appending 1 bad row to ops-0 reads only the appended delta (< 64 KiB); a 2nd fires the ask.
        let p0 = store.room_path("ops-0");
        append(&p0, &[bad("s100-1", "2026-12-24T21:00:00Z")]);
        let mark_inc = fleetd_infra::proc::thread_read_mark();
        let out2 = pass(NOW);
        let inc_rchar = fleetd_infra::proc::thread_read_delta(mark_inc).expect("rchar");
        assert_eq!((out2.counted, out2.asked), (1, 0));
        assert!(inc_rchar < 65_536, "appended sweep must read only delta (< 64 KiB), read {inc_rchar} B");
        append(&p0, &[bad("s100-2", "2026-12-24T22:00:00Z")]);
        let out2b = pass(NOW);
        assert_eq!((out2b.asked, out2b.counted), (1, 1));

        // 4. Truncation/replacement of ops-1 restarts from 0 and folds new rows cleanly.
        let p1 = store.room_path("ops-1");
        std::fs::write(&p1, format!("{}{}", bad("rot-1", "2026-12-24T22:30:00Z"), bad("rot-2", "2026-12-24T23:00:00Z"))).unwrap();
        let out3 = pass(NOW);
        assert_eq!(out3.counted, 2, "truncated/replaced room must restart at 0 and count both rows: {out3:?}");
    }

    /// Per-keeper cooldown: one program pages one keeper once per span. A second SUBJECT of the same
    /// program inside the span latches asked without posting — the keeper was already told, and a sweep's churn
    /// of distinct subjects cannot page it all window. The suppressed episode does not burst when the span ends,
    /// a different program is not held, and a new subject after the span asks again.
    /// danger: reached-people: without the bound a noisy program pages its keeper without limit; latched wrong,
    /// a true second subject never pages at all
    #[test]
    fn cooldown_holds_one_program_to_one_ask_per_keeper() {
        let (scratch, store, _settings) = setup_store("cool");
        let settings = settings_over(&scratch.0, json!({"chat.repeat_ask_shadow": false}));
        let path = store.room_path("ops");
        std::fs::write(&path, line("n-0", "chat", T0, "room opens")).unwrap();
        let pass = |now: f64| sweep_with_cooldown(&store, &settings, &scratch.0, now, 3600.0).unwrap();
        pass(NOW);

        // node-a UNRESTED twice asks; node-b UNRESTED twice inside the hour is the same program paging the
        // same keeper — held, and latched so it cannot burst later.
        append(
            &path,
            &[
                line("a-1", "node-rest.service", "2026-12-24T21:00:00Z", "node-rest node-a: UNRESTED, 4 nights without a completed rest"),
                line("a-2", "node-rest.service", "2026-12-24T21:30:00Z", "node-rest node-a: UNRESTED, 5 nights without a completed rest"),
            ],
        );
        assert_eq!(pass(NOW).asked, 1, "the first subject asks");
        append(
            &path,
            &[
                line("b-1", "node-rest.service", "2026-12-24T22:00:00Z", "node-rest node-b: UNRESTED, 4 nights without a completed rest"),
                line("b-2", "node-rest.service", "2026-12-24T22:30:00Z", "node-rest node-b: UNRESTED, 5 nights without a completed rest"),
                line("b-3", "node-rest.service", "2026-12-24T23:00:00Z", "node-rest node-b: UNRESTED, 6 nights without a completed rest"),
            ],
        );
        let held = pass(NOW);
        assert_eq!((held.counted, held.asked), (3, 0), "a second subject inside the span counts but does not page: {held:?}");
        assert_eq!(acts(&store, "ops").len(), 1, "still the one ask");

        // A different program is a different keeper-paging: stale-bot's own streak asks at once.
        append(
            &path,
            &[
                line("s-1", "stale-bot", "2026-12-24T23:30:00Z", "fleet stale sweep: 2 row(s) untouched past 3d (no owner recorded)\n  alpha/16 139d \"stale title one\"\n  beta/3 133d \"stale title two\""),
                line("s-2", "stale-bot", "2026-12-25T00:00:00Z", "fleet stale sweep: 2 row(s) untouched past 3d (no owner recorded)\n  alpha/16 139d \"stale title one\"\n  beta/3 133d \"stale title two\""),
            ],
        );
        assert_eq!(pass(NOW).asked, 1, "another program's ask is not held by node-rest's");
        assert_eq!(acts(&store, "ops").len(), 2);

        // Past the span the program may page again — a NEW subject asks; the held one stays latched (no burst).
        let later = NOW + 3700.0;
        append(
            &path,
            &[
                line("c-1", "node-rest.service", "2026-12-25T02:40:00Z", "node-rest node-c: UNRESTED, 4 nights without a completed rest"),
                line("c-2", "node-rest.service", "2026-12-25T02:50:00Z", "node-rest node-c: UNRESTED, 5 nights without a completed rest"),
                line("b-4", "node-rest.service", "2026-12-25T02:55:00Z", "node-rest node-b: UNRESTED, 7 nights without a completed rest"),
            ],
        );
        let out = pass(later);
        assert_eq!(out.asked, 1, "past the span a fresh subject asks once: {out:?}");
        let posted = acts(&store, "ops");
        assert_eq!(posted.len(), 3);
        assert!(posted[2]["text"].as_str().unwrap().contains("about node-c"), "the new subject's ask: {}", posted[2]["text"]);

        // The bound is in the latch: a reload keeps it (every pass reloads, so the later asks prove it).
        let latch = std::fs::read_to_string(latch_path(&scratch.0)).unwrap();
        assert!(latch.contains("\"cool\""), "the cooldown marks persist in the latch: {latch}");
    }

    /// The cooldown holds in shadow too: a suppressed streak writes no record, so the shadow file keeps meaning
    /// "asks live would post" while the bound is on.
    /// danger: reached-people: a held ask that still records would page its keeper the moment shadow lifts —
    /// the soak count must equal what live posts
    #[test]
    fn cooldown_shadow_records_nothing_for_a_held_ask() {
        let (scratch, store, _settings) = setup_store("coolshadow");
        let settings = settings_over(&scratch.0, json!({"chat.repeat_ask_shadow": true}));
        let path = store.room_path("ops");
        std::fs::write(&path, line("n-0", "chat", T0, "room opens")).unwrap();
        let pass = |now: f64| sweep_with_cooldown(&store, &settings, &scratch.0, now, 3600.0).unwrap();
        pass(NOW);

        append(
            &path,
            &[
                line("a-1", "node-rest.service", "2026-12-24T21:00:00Z", "node-rest node-a: UNRESTED, 4 nights without a completed rest"),
                line("a-2", "node-rest.service", "2026-12-24T21:30:00Z", "node-rest node-a: UNRESTED, 5 nights without a completed rest"),
                line("b-1", "node-rest.service", "2026-12-24T22:00:00Z", "node-rest node-b: UNRESTED, 4 nights without a completed rest"),
                line("b-2", "node-rest.service", "2026-12-24T22:30:00Z", "node-rest node-b: UNRESTED, 5 nights without a completed rest"),
            ],
        );
        let out = pass(NOW);
        assert_eq!((out.asked, out.counted), (1, 4), "one shadow ask, both subjects counted: {out:?}");
        let shadow = std::fs::read_to_string(shadow_path(&scratch.0)).unwrap();
        assert_eq!(shadow.lines().count(), 1, "the held subject writes no shadow record: {shadow}");
        assert!(shadow.contains("node-a"), "the recorded ask is the first subject's: {shadow}");
    }
}
