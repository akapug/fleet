//! What a human did by hand, made mechanical. The reading is computed after a Stop, on the hook after-work's slow
//! lane, and only delivered at the next prompt: nothing is added to the prompt's own path.
//!
//! The judge is a route list, `inject.aftlog_model`, tried in order through the front's composition ([`AftlogJudge`],
//! fleetd-actuators `superfan::ask_route`): `codex[:model]` (codex exec on the host's own codex login, hooks off),
//! `seat:<seat>:<model>` (that seat's own local proxy, as superfan's router key seat), `router[:model]` (superfan's
//! router). A route of the seat's own family is skipped by name, and so is every route when the transcript names no
//! model: the family is then unknown and the reading fails closed. A same-family reader refines, it does not refute.
//! For a seat `inject.local_readers_only` names, a route not shown to end at a local model is skipped too (crate::localread).
//! Every reading records which route answered.
//!
//! Files: `<global>/.state/aftlog/<slug(session)>.json` (stop count, the pending line, the last reading's outcome) and
//! `<global>/.state/aftlog-cuts.jsonl` (one row per item named). Rollback: `inject.aftlog_every_turns` 0.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fs::{self, OpenOptions};
use std::io::{Read as _, Seek as _, SeekFrom, Write as _};
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use fleetd_infra::crypto::sha256_hex;
use fleetd_infra::filecache::{hold_newest, touch, AppendLogCache, AppendProbe, FileStamp};
use fleetd_infra::fs::{
    fadvise_dontneed_range, open_no_follow, read_no_follow, read_regular, replace_atomic, LockGuard, ReplaceOptions,
    COLD_FADVISE_BYTES,
};
use serde_json::{json, Map, Value};

pub const EVERY_KEY: &str = "inject.aftlog_every_turns";
pub const MODEL_KEY: &str = "inject.aftlog_model";
pub const MAX_BYTES_KEY: &str = "inject.aftlog_max_bytes";
pub const REPEAT_KEY: &str = "inject.aftlog_repeat_readings";
/// Prompt prose on or off: the aftlog is injected guidance, so with it off nothing is read and nothing is said.
pub const INJECT_KEY: &str = "inject.enabled";

/// Whether the aftlog may read and speak under these settings: prompt prose on, a cadence, and a reader opted in.
pub fn active(settings: &BTreeMap<String, Value>) -> bool {
    let k = Knobs::from_settings(settings);
    settings.get(INJECT_KEY).and_then(Value::as_bool).unwrap_or(false) && k.every > 0 && !k.routes.is_empty()
}
pub const TAIL_KEY: &str = "inject.aftlog_tail_bytes";
/// The model the `router` route names when it names none: the one superfan's judge calls already name.
const ROUTE_MODEL_KEY: &str = "superfan.model";


/// The head of the line a seat reads.
pub const TAG: &str = "[fleet aftlog]";
/// Between the tag and the items: a reader's inference is labelled as such, apart from the owner's words.
pub const INFERRED: &str = "(another model's reading of your log, not the owner's words):";
pub const FIRED_ID: &str = "whisper:aftlog";
/// Cuts a power-compact carry holds for one session, newest first.
pub const CARRY_CUTS: usize = 6;

/// One message's share of the reading: its head and its tail, so a long report's last items stay in view.
const MSG_HEAD_CHARS: usize = 2000;
const MSG_TAIL_CHARS: usize = 1000;
/// Raw transcript bytes read per text byte the reading keeps: tool calls and results dominate a transcript.
const RAW_PER_TEXT: u64 = 64;
const RAW_MAX: u64 = 64 << 20;
const CUTS_MAX_BYTES: u64 = 4 << 20;
const CUTS_SCAN_BYTES: u64 = 256 << 10;
const LOCK_WAIT: Duration = Duration::from_secs(2);
const LOCK_STEP: Duration = Duration::from_millis(5);

/// The model call, bound by the front's composition: (route, prompt) -> the model's text, or why there is none.
pub type AftlogJudge = Arc<dyn Fn(&str, &str) -> Result<String, String> + Send + Sync>;

/// The question, asked per ask.
pub const QUESTION: &str = "For each ask, what part is not done, narrowed or unstarted? Quote the ask id; say none if fully done.";
/// Open owner asks one reading puts to the reader, newest kept; each is cut past ASK_CHARS with a marker.
pub const ASKS_MAX: usize = 8;
const ASK_CHARS: usize = 1500;

/// The aftlog's settings, read once per Stop.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Knobs {
    pub every: u64,
    /// The routes, in the order they are tried.
    pub routes: Vec<String>,
    /// `superfan.model`: the model a bare `router` route names.
    pub router_model: String,
    pub max_bytes: usize,
    pub tail_bytes: u64,
    /// Readings whose items are not said again (`inject.aftlog_repeat_readings`; 0 says every item).
    pub repeat: usize,
}

impl Knobs {
    pub fn from_settings(settings: &BTreeMap<String, Value>) -> Self {
        let int = |k: &str, d: u64| settings.get(k).and_then(Value::as_u64).unwrap_or(d);
        let text = |k: &str| settings.get(k).and_then(Value::as_str).map(str::trim).unwrap_or("").to_string();
        let mut routes: Vec<String> = match settings.get(MODEL_KEY) {
            Some(Value::Array(a)) => a.iter().filter_map(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_string).collect(),
            Some(Value::String(s)) => s.split([',', ' ']).map(str::trim).filter(|s| !s.is_empty()).map(str::to_string).collect(),
            _ => Vec::new(),
        };
        // No route named, no reader: the owner's words go to no model until a site opts a route in.
        routes.dedup();
        Self {
            every: int(EVERY_KEY, 4),
            routes,
            router_model: text(ROUTE_MODEL_KEY),
            max_bytes: int(MAX_BYTES_KEY, 400).clamp(64, 4096) as usize,
            tail_bytes: int(TAIL_KEY, 48_000).clamp(4_096, 1 << 20),
            repeat: int(REPEAT_KEY, 3).min(100) as usize,
        }
    }
}

pub use fleetd_seats::record::vendor_word as family;

/// The family of the model a route reaches, or None when the route does not say (a reading then skips it).
pub fn route_family(route: &str, router_model: &str) -> Option<String> {
    let mut parts = route.splitn(3, ':');
    let kind = parts.next().unwrap_or("");
    let model = match kind {
        "codex" => parts.next().filter(|m| !m.is_empty()).unwrap_or("codex").to_string(),
        "router" => parts.next().filter(|m| !m.is_empty()).unwrap_or(router_model).to_string(),
        "seat" => {
            let _seat = parts.next()?;
            parts.next().unwrap_or("").to_string()
        }
        _ => return None,
    };
    Some(family(&model)).filter(|f| !f.is_empty())
}

/// Who spoke a turn of the reading.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Who {
    Owner,
    Seat,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Turn {
    pub who: Who,
    pub at: String,
    pub text: String,
}

const TAIL_CACHE_CAP: usize = 64;

#[derive(Clone, Default)]
struct TailState {
    end_offset: u64,
    window_cut: u64,
    window_truncated: bool,
    partial_start: u64,
    partial: Vec<u8>,
    turns: VecDeque<(u64, Turn)>,
    models: VecDeque<(u64, String)>,
}

impl TailState {
    fn covers(&self, raw_cap: u64, file_len: u64) -> bool {
        let truncated = file_len > raw_cap;
        let cut = file_len.saturating_sub(raw_cap);
        !self.window_truncated || (truncated && cut >= self.window_cut)
    }

    fn parse_and_push(&mut self, line_start: u64, line: &str) {
        if self.window_truncated && line_start <= self.window_cut {
            return;
        }
        let (turn, model) = parse_turn_line(line);
        if let Some(m) = model {
            self.models.push_back((line_start, m));
        }
        if let Some(t) = turn {
            self.turns.push_back((line_start, t));
        }
    }

    fn ingest_chunk(&mut self, bytes: &[u8], chunk_start: u64) {
        let mut pos = 0usize;
        while let Some(rel_nl) = bytes[pos..].iter().position(|&b| b == b'\n') {
            let nl = pos + rel_nl;
            if !self.partial.is_empty() {
                self.partial.extend_from_slice(&bytes[pos..nl]);
                let line_start = self.partial_start;
                let line = String::from_utf8_lossy(&self.partial).into_owned();
                self.partial.clear();
                self.parse_and_push(line_start, &line);
            } else {
                let line_start = chunk_start + pos as u64;
                let line = String::from_utf8_lossy(&bytes[pos..nl]);
                self.parse_and_push(line_start, &line);
            }
            pos = nl + 1;
            self.partial_start = chunk_start + pos as u64;
        }
        if pos < bytes.len() {
            if self.partial.is_empty() {
                self.partial_start = chunk_start + pos as u64;
            }
            self.partial.extend_from_slice(&bytes[pos..]);
        }
        self.end_offset = chunk_start + bytes.len() as u64;
    }

    fn evict_to(&mut self, raw_cap: u64) {
        let truncated = self.end_offset > raw_cap;
        let cut = self.end_offset.saturating_sub(raw_cap);
        if truncated {
            while self.turns.front().is_some_and(|(off, _)| *off <= cut) {
                self.turns.pop_front();
            }
            while self.models.front().is_some_and(|(off, _)| *off <= cut) {
                self.models.pop_front();
            }
            if !self.window_truncated || cut > self.window_cut {
                self.window_cut = cut;
                self.window_truncated = true;
            }
        }
    }

    fn materialize(&self, raw_cap: u64, text_budget: u64) -> (Vec<Turn>, Option<String>) {
        let truncated = self.end_offset > raw_cap;
        let cut = self.end_offset.saturating_sub(raw_cap);
        let (partial_turn, partial_model) = if !self.partial.is_empty() && (!truncated || self.partial_start > cut) {
            parse_turn_line(&String::from_utf8_lossy(&self.partial))
        } else {
            (None, None)
        };
        let model = partial_model.or_else(|| {
            self.models
                .iter()
                .rev()
                .find(|(off, _)| !truncated || *off > cut)
                .map(|(_, m)| m.clone())
        });
        let kept = select_recent_turns(
            partial_turn
                .iter()
                .chain(self.turns.iter().rev().filter(|(off, _)| !truncated || *off > cut).map(|(_, t)| t)),
            text_budget,
        );
        (kept, model)
    }
}

fn tail_cache() -> &'static AppendLogCache<TailState> {
    static CACHE: OnceLock<AppendLogCache<TailState>> = OnceLock::new();
    CACHE.get_or_init(|| AppendLogCache::new(TAIL_CACHE_CAP))
}

fn read_bounded_from(file: &mut fs::File, start: u64, max_bytes: u64) -> std::io::Result<Vec<u8>> {
    file.seek(SeekFrom::Start(start))?;
    let limit = max_bytes.saturating_add(1);
    let mut out = Vec::new();
    let mut buf = [0u8; 64 << 10];
    while (out.len() as u64) < limit {
        let remain = (limit - out.len() as u64) as usize;
        let want = remain.min(buf.len());
        match file.read(&mut buf[..want]) {
            Ok(0) => break,
            Ok(n) => out.extend_from_slice(&buf[..n]),
            Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    if out.len() as u64 > max_bytes {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("grew while its tail was read: over the {max_bytes}-byte bound"),
        ));
    }
    Ok(out)
}

/// What a transcript's tail holds for the reading: the owner's typed prompts and the seat's own text, oldest first,
/// newest kept whole within `text_budget`; and the seat's model, as its newest assistant record names it.
///
/// Uses [`AppendLogCache`] so repeated readings of the same growing transcript read 0 bytes when settled and only
/// the newly appended bytes on growth, preserving byte-for-byte parity with a full `raw_cap` tail scan.
pub fn read_turns(transcript: &Path, text_budget: u64) -> std::io::Result<(Vec<Turn>, Option<String>)> {
    let raw_cap = text_budget.saturating_mul(RAW_PER_TEXT).clamp(1 << 20, RAW_MAX);
    let cache = tail_cache();
    if let Some(state) = cache.settled_hit(transcript) {
        if state.covers(raw_cap, state.end_offset) {
            return Ok(state.materialize(raw_cap, text_budget));
        }
    }

    let mut file = open_no_follow(transcript, OpenOptions::new().read(true), true)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "not a regular file"));
    }
    let post_stamp = FileStamp::from_meta(&meta);
    let file_len = post_stamp.len;

    match cache.resume_or_hit(transcript, &mut file, post_stamp) {
        Ok(state) if state.covers(raw_cap, file_len) => {
            return Ok(state.materialize(raw_cap, text_budget));
        }
        Err((mut state, read_to))
            if read_to > 0
                && file_len.saturating_sub(read_to) < raw_cap
                && state.covers(raw_cap, file_len) =>
        {
            let appended = read_bounded_from(&mut file, read_to, raw_cap)?;
            if file_len >= COLD_FADVISE_BYTES && !appended.is_empty() {
                fadvise_dontneed_range(&file, read_to, appended.len() as u64);
            }
            state.ingest_chunk(&appended, read_to);
            state.evict_to(raw_cap);
            let result = state.materialize(raw_cap, text_budget);
            if (state.partial.len() as u64) <= raw_cap {
                cache.store(transcript, &mut file, post_stamp, state.end_offset, state);
            }
            return Ok(result);
        }
        _ => {}
    }
    if file_len == 0 {
        return Ok(turns_of(std::iter::empty(), text_budget));
    }

    // Cold miss, rewrite, growth >= raw_cap, or larger text_budget: read the bounded tail on the open handle.
    let truncated = file_len > raw_cap;
    let read_start = if truncated { file_len - raw_cap } else { 0 };
    let raw = read_bounded_from(&mut file, read_start, raw_cap)?;
    if file_len >= COLD_FADVISE_BYTES && !raw.is_empty() {
        fadvise_dontneed_range(&file, read_start, raw.len() as u64);
    }
    let mut state = TailState {
        window_cut: read_start,
        window_truncated: truncated,
        partial_start: read_start,
        ..TailState::default()
    };
    state.ingest_chunk(&raw, read_start);
    state.evict_to(raw_cap);
    let result = state.materialize(raw_cap, text_budget);
    if (state.partial.len() as u64) <= raw_cap {
        cache.store(transcript, &mut file, post_stamp, state.end_offset, state);
    }
    Ok(result)
}

fn parse_turn_line(line: &str) -> (Option<Turn>, Option<String>) {
    let line = line.trim();
    if line.is_empty() {
        return (None, None);
    }
    let Ok(Value::Object(rec)) = serde_json::from_str::<Value>(line) else {
        return (None, None);
    };
    if let Some(words) = crate::powercompact::owners::owner_words_of(&rec) {
        return (Some(Turn { who: Who::Owner, at: at_of(&rec), text: words }), None);
    }
    if rec.get("type").and_then(Value::as_str) != Some("assistant")
        || rec.get("isSidechain").is_some_and(crate::facts::truthy)
    {
        return (None, None);
    }
    let msg = rec.get("message");
    let model = msg
        .and_then(|m| m.get("model"))
        .and_then(Value::as_str)
        .filter(|m| !m.is_empty() && !m.starts_with('<'))
        .map(str::to_string);
    let texts: Vec<&str> = msg
        .and_then(|m| m.get("content"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|b| b.get("type").and_then(Value::as_str) == Some("text"))
        .filter_map(|b| b.get("text").and_then(Value::as_str))
        .collect();
    let joined = texts.join("\n");
    let turn = (!joined.trim().is_empty()).then(|| Turn { who: Who::Seat, at: at_of(&rec), text: joined });
    (turn, model)
}

fn select_recent_turns<'a>(rev_turns: impl Iterator<Item = &'a Turn>, text_budget: u64) -> Vec<Turn> {
    // A record a rewind or a resume replays is one turn; the newest copy is kept.
    let mut seen = HashSet::new();
    let mut kept = Vec::new();
    let mut used = 0u64;
    for t in rev_turns {
        if !seen.insert(sha256_hex(t.text.as_bytes())) {
            continue;
        }
        let text = clip(&t.text);
        let cost = text.len() as u64 + 32;
        if used + cost > text_budget && !kept.is_empty() {
            break;
        }
        used += cost;
        kept.push(Turn { who: t.who, at: t.at.clone(), text });
    }
    kept.reverse();
    kept
}

/// [`read_turns`] over lines already in hand.
pub fn turns_of<'a>(lines: impl Iterator<Item = &'a str>, text_budget: u64) -> (Vec<Turn>, Option<String>) {
    let mut all = Vec::new();
    let mut model = None;
    for line in lines {
        let (turn, m) = parse_turn_line(line);
        if m.is_some() {
            model = m;
        }
        if let Some(t) = turn {
            all.push(t);
        }
    }
    (select_recent_turns(all.iter().rev(), text_budget), model)
}

fn at_of(rec: &Map<String, Value>) -> String {
    rec.get("timestamp").and_then(Value::as_str).map(|s| s.chars().take(16).collect()).unwrap_or_default()
}

fn clip(text: &str) -> String {
    let n = text.chars().count();
    if n <= MSG_HEAD_CHARS + MSG_TAIL_CHARS {
        return text.to_string();
    }
    let head: String = text.chars().take(MSG_HEAD_CHARS).collect();
    let tail: String = text.chars().skip(n - MSG_TAIL_CHARS).collect();
    format!("{head}\n[... {} chars ...]\n{tail}", n - MSG_HEAD_CHARS - MSG_TAIL_CHARS)
}

/// One open owner ask, verbatim, as the owner-directives record holds it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpenAsk {
    pub slug: String,
    pub id: String,
    /// When he wrote it, ISO to the minute (the turns' own stamp form).
    pub at: String,
    pub words: String,
}

/// The judge's prompt: the question, each open ask verbatim (oldest first), then the seat's own claims since the oldest.
pub fn build_prompt(asks: &[OpenAsk], turns: &[Turn]) -> String {
    let mut out = String::new();
    out.push_str("You read the work log of one AI agent seat, as a peer of a different model family.\n");
    out.push_str(QUESTION);
    out.push_str("\nAnswer with one line only: at most 3 items, separated by \" | \", each starting with the ask id in brackets, \
for the asks with the most left undone. If every ask is fully done, answer: none\n\n");
    out.push_str("OPEN ASKS (the owner's words, verbatim, oldest first):\n");
    for a in asks {
        out.push_str(&format!("[{} {}] {}\n{}\n\n", a.slug, a.id, a.at, clip_ask(a.words.trim())));
    }
    let since = asks.iter().map(|a| a.at.as_str()).min().unwrap_or("");
    out.push_str("THE SEAT'S OWN CLAIMS SINCE THE OLDEST ASK (oldest first):\n");
    for t in turns.iter().filter(|t| t.who == Who::Seat && t.at.as_str() >= since) {
        out.push_str(&format!("--- SEAT {}\n{}\n", t.at, t.text.trim()));
    }
    out
}

fn clip_ask(words: &str) -> String {
    let n = words.chars().count();
    if n <= ASK_CHARS {
        return words.to_string();
    }
    format!("{}\n[... {} more chars ...]", words.chars().take(ASK_CHARS).collect::<String>(), n - ASK_CHARS)
}

/// One reading: the line the seat reads and the items it names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reading {
    pub line: String,
    pub items: Vec<String>,
}

/// The line of a reply that carries the reading: its first non-empty line, with list markers, a code fence and the
/// `aftlog:` label off. None when the reply carries no such line at all.
fn first_line(answer: &str) -> Option<&str> {
    let first = answer.lines().map(str::trim).find(|l| !l.is_empty() && !l.starts_with("```"))?;
    let body = first.trim_start_matches(|c: char| c == '-' || c == '*' || c.is_whitespace());
    Some(["aftlog:", "Aftlog:", "AFTLOG:"].iter().fold(body, |b, p| b.strip_prefix(p).unwrap_or(b)).trim())
}

fn says_nothing(answer: &str) -> bool {
    match first_line(answer) {
        None => true,
        Some(body) => {
            let rest = body.strip_prefix('[').and_then(|s| s.split_once(']').map(|(_, tail)| tail)).unwrap_or(body);
            rest.trim_matches(|c: char| c == '.' || c == '"' || c.is_whitespace()).is_empty()
        }
    }
}

/// What the reader is asked for when its reply says nothing: one ask, one sentence, never a loop.
const ASK_AGAIN: &str = "\n\nYour last answer carried only the ask id and said nothing of what is owed. \
Answer again in one plain sentence: what is left undone, per ask.\n";

/// The judge's answer as a reading; None when it says nothing slipped or says nothing.
pub fn parse_answer(answer: &str, max_bytes: usize) -> Option<Reading> {
    let body = first_line(answer)?;
    let bare = body.trim_matches(|c: char| c == '.' || c == '"' || c.is_whitespace());
    if bare.is_empty() || bare.eq_ignore_ascii_case("none") || bare.eq_ignore_ascii_case("nothing") {
        return None;
    }
    let items: Vec<String> = body
        .split(" | ")
        .map(|s| s.trim().trim_end_matches(';').trim().to_string())
        .filter(|s| !s.is_empty())
        .take(3)
        .collect();
    Some(Reading { line: render_line(&items, max_bytes), items })
}

/// The line a seat reads for these items, cut to `max_bytes` with a marker. What a reader inferred is never dressed as the
/// owner's words: the line says whose it is.
pub fn render_line(items: &[String], max_bytes: usize) -> String {
    let mut line = format!("{TAG} {INFERRED} {}", items.join(" | "));
    if line.len() > max_bytes {
        let mut cut = max_bytes.saturating_sub(3);
        while !line.is_char_boundary(cut) {
            cut -= 1;
        }
        line.truncate(cut);
        line.push_str("...");
    }
    line
}

pub fn item_key(item: &str) -> String {
    let t = item.trim().trim_start_matches('[').to_lowercase();
    let head: String = t.chars().take_while(|c| c.is_ascii_alphanumeric() || *c == '/' || *c == '-' || *c == '_').collect();
    let id_like = head.starts_with("task/")
        || (head.len() >= 6 && head.chars().take(6).all(|c| c.is_ascii_hexdigit()) && head.chars().any(|c| c.is_ascii_digit()));
    let lead: String = if id_like {
        head.chars().take(13).collect()
    } else {
        t.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(60).collect()
    };
    let mut rows: Vec<&str> = t
        .match_indices("task/")
        .map(|(at, _)| {
            let digits = t[at + 5..].chars().take_while(char::is_ascii_digit).count();
            &t[at..at + 5 + digits]
        })
        .filter(|r| r.len() > 5)
        .collect();
    rows.sort_unstable();
    rows.dedup();
    format!("{lead}|{}", rows.join(","))
}

/// The seat's open owner directives, verbatim, oldest first: the owner-directives hook's own record and sidecar, the same
/// reader its prompt lines use (at most ASKS_MAX, the newest).
pub fn open_asks(
    global_dir: &Path,
    settings: &BTreeMap<String, Value>,
    now: f64,
    seat: Option<&str>,
    session: Option<&str>,
) -> Vec<OpenAsk> {
    let mut asks: Vec<OpenAsk> = crate::facts::ownerwords::open_directives_verbatim(global_dir, settings, now, seat, session, ASKS_MAX)
        .into_iter()
        .map(|(slug, id, at, words)| OpenAsk {
            slug,
            id: id.chars().take(13).collect(),
            at: fleetd_infra::time::epoch_ts_f64(at).chars().take(16).collect(),
            words,
        })
        .collect();
    asks.sort_by(|a, b| a.at.cmp(&b.at));
    asks
}


/// How much of the ledger (`follow.jsonl`) one reading scans for a row that cites an ask: its tail, because a row is
/// written where its ask is worked and the asks a reading names are days old at most.
const ROW_SCAN_BYTES: u64 = 8 << 20;
/// How much of one chat lane one reading scans for a meld that cites an ask.
const MELD_SCAN_BYTES: u64 = 1 << 20;
/// How far back `git log` on the seat's repo looks for a landing that cites an ask.
const MAIN_LOG: u32 = 400;
/// The most runs one ask puts to the sources, the most distinctive first.
const RUNS_MAX: usize = 4;
/// The most rows of the ledger's tail one reading parses: the newest, which is where an ask's row is written.
const ROWS_CAP: usize = 4000;
/// Bounded resident cache of folded `follow.jsonl` tails (`ROW_SCAN_BYTES`).
const FOLLOW_CACHE_CAP: usize = 4;
/// Bounded resident cache of per-ask meld-lane checks (bounded asks x bounded lanes per ask).
const MELD_CACHE_MAX_ASKS: usize = 64;
const MELD_CACHE_MAX_LANES_PER_ASK: usize = 1024;
/// Byte overlap re-scanned before `prev.read_to` when a chat/DM lane grows append-only, so a 5-word needle
/// straddling the previous EOF is never missed.
const MELD_OVERLAP_BYTES: u64 = 8 << 10;

/// What already answers an ask: a row of the ledger, a landing on main, or a meld, citing the ask's record id or its
/// words. A reading says this beside the item that names the ask instead of calling it unstarted over it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Answered {
    /// Where it was found: `row`, `main` or `meld`.
    pub kind: &'static str,
    /// What cites it: the row's id, the landing's short sha, or the lane that holds the meld.
    pub cite: String,
    /// What that says of the ask's state, in the source's own words.
    pub state: String,
    /// When it was written, as the source stamps it.
    pub at: String,
}

/// The needles one ask is matched on: its record id's first 8 characters, every `task/N` its own words name, and the
/// runs of `RUN_WORDS` of its own words, the longest first. A run of words is a quote of him; one word is not, and the
/// whole of him is not either: a row quotes him from wherever its own sentence starts.
pub fn needles(ask: &OpenAsk) -> Vec<String> {
    let mut out = vec![ask.id.chars().filter(|c| *c != '-').take(8).collect::<String>()];
    for (at, _) in ask.words.match_indices("task/") {
        let digits: String = ask.words[at + 5..].chars().take_while(|c| c.is_ascii_digit()).collect();
        if digits.len() > 2 {
            out.push(format!("task/{digits}"));
        }
    }
    let words: Vec<String> = ask.words.split_whitespace().map(norm).filter(|w| !w.is_empty()).collect();
    let mut runs: Vec<(usize, String)> = words.windows(RUN_WORDS)
        .map(|w| (w.iter().map(|s| s.chars().count()).sum(), w.concat())).collect();
    runs.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    runs.dedup_by(|a, b| a.1 == b.1);
    out.extend(runs.into_iter().map(|(_, r)| r).filter(|r| r.len() >= RUN_MIN).take(RUNS_MAX));
    out.retain(|n| !n.is_empty());
    out
}

/// The words of one run a needle is made of, and the least a run may be to be one: a short run agrees by luck.
const RUN_WORDS: usize = 5;
const RUN_MIN: usize = 24;

/// Text as one run to match a needle on: its letters and digits lowercased, every other character out. A row that
/// quotes the owner back then holds the same run, whatever punctuation or spacing each side put around it.
fn norm(s: &str) -> String {
    s.chars().filter(|c| c.is_alphanumeric()).flat_map(char::to_lowercase).collect()
}

/// Read at most `len` bytes starting at `start` from an already-opened file without failing if a
/// concurrent writer appends past `start + len`.
fn read_exact_slice(file: &mut fs::File, start: u64, len: u64) -> std::io::Result<Vec<u8>> {
    file.seek(SeekFrom::Start(start))?;
    let mut out = Vec::with_capacity((len as usize).min(ROW_SCAN_BYTES as usize));
    file.take(len).read_to_end(&mut out)?;
    Ok(out)
}

/// Read the last `bytes` of an already-opened regular file of length `file_len`, dropping a partial first line
/// when `file_len > bytes`.
fn tail_bytes_open(file: &mut fs::File, file_len: u64, bytes: u64) -> std::io::Result<Vec<u8>> {
    let from = file_len.saturating_sub(bytes);
    let len = file_len.saturating_sub(from);
    let mut buf = read_exact_slice(file, from, len)?;
    if file_len >= COLD_FADVISE_BYTES && !buf.is_empty() {
        fadvise_dontneed_range(file, from, buf.len() as u64);
    }
    if from > 0 {
        if let Some(nl) = buf.iter().position(|b| *b == b'\n') {
            buf.drain(..nl + 1);
        }
    }
    Ok(buf)
}

/// What one ledger row says of the ask's state: its own state and owner, and the landing it observed when it holds one.
fn row_state(row: &Value) -> String {
    let state = row.get("state").and_then(Value::as_str).unwrap_or("open");
    let owner = row.get("owner").and_then(Value::as_str).unwrap_or("no owner");
    let shas: Vec<String> = row.pointer("/observed/commit/shas").and_then(Value::as_array).map(|a| {
        a.iter().filter_map(Value::as_str).map(|s| s.chars().take(12).collect::<String>()).collect()
    }).unwrap_or_default();
    if shas.is_empty() {
        return format!("the row is {state}, owner {owner}");
    }
    format!("the row is {state}, owner {owner}, landed {} on trunk", shas.join(", "))
}

#[derive(Clone)]
struct CachedTaskRow {
    id: String,
    at: String,
    state: String,
    low: String,
}

#[derive(Clone, Default)]
struct FollowTailState {
    end_offset: u64,
    window_cut: u64,
    window_truncated: bool,
    partial_start: u64,
    partial: Vec<u8>,
    lines: VecDeque<(u64, Option<CachedTaskRow>)>,
}

fn parse_follow_line(raw: &[u8]) -> Option<CachedTaskRow> {
    let row = serde_json::from_slice::<Value>(raw).ok()?;
    let id = row.get("id").and_then(Value::as_str).unwrap_or("");
    if id.is_empty() || row.get("kind").and_then(Value::as_str) != Some("task") {
        return None;
    }
    let at = row.get("ts").and_then(Value::as_str).unwrap_or("").chars().take(16).collect::<String>();
    let state = row_state(&row);
    let low = norm(&String::from_utf8_lossy(raw));
    Some(CachedTaskRow { id: id.to_string(), at, state, low })
}

impl FollowTailState {
    fn covers(&self, file_len: u64) -> bool {
        let truncated = file_len > ROW_SCAN_BYTES;
        let cut = file_len.saturating_sub(ROW_SCAN_BYTES);
        !self.window_truncated || (truncated && cut >= self.window_cut)
    }

    fn ingest_chunk(&mut self, bytes: &[u8], chunk_start: u64) {
        let mut pos = 0usize;
        while let Some(rel_nl) = bytes[pos..].iter().position(|&b| b == b'\n') {
            let nl = pos + rel_nl;
            if !self.partial.is_empty() {
                self.partial.extend_from_slice(&bytes[pos..nl]);
                let line_start = self.partial_start;
                let parsed = if !self.window_truncated || line_start > self.window_cut {
                    parse_follow_line(&self.partial)
                } else {
                    None
                };
                self.partial.clear();
                if !self.window_truncated || line_start > self.window_cut {
                    self.lines.push_back((line_start, parsed));
                }
            } else {
                let line_start = chunk_start + pos as u64;
                if !self.window_truncated || line_start > self.window_cut {
                    let parsed = parse_follow_line(&bytes[pos..nl]);
                    self.lines.push_back((line_start, parsed));
                }
            }
            pos = nl + 1;
            self.partial_start = chunk_start + pos as u64;
        }
        if pos < bytes.len() {
            if self.partial.is_empty() {
                self.partial_start = chunk_start + pos as u64;
            }
            self.partial.extend_from_slice(&bytes[pos..]);
        }
        self.end_offset = chunk_start + bytes.len() as u64;
    }

    fn evict_to_tail(&mut self) {
        let truncated = self.end_offset > ROW_SCAN_BYTES;
        let cut = self.end_offset.saturating_sub(ROW_SCAN_BYTES);
        if truncated {
            while self.lines.front().is_some_and(|(off, _)| *off <= cut) {
                self.lines.pop_front();
            }
            if !self.window_truncated || cut > self.window_cut {
                self.window_cut = cut;
                self.window_truncated = true;
            }
        }
    }

    fn match_asks(&self, asks: &[OpenAsk], ns: &[Vec<String>]) -> BTreeMap<String, Answered> {
        let mut out: BTreeMap<String, Answered> = BTreeMap::new();
        let truncated = self.end_offset > ROW_SCAN_BYTES;
        let cut = self.end_offset.saturating_sub(ROW_SCAN_BYTES);
        let partial_row = (!self.partial.is_empty() && (!truncated || self.partial_start > cut))
            .then(|| parse_follow_line(&self.partial));
        let iter = self
            .lines
            .iter()
            .filter(|(off, _)| !truncated || *off > cut)
            .map(|(_, row)| row.as_ref())
            .chain(partial_row.iter().map(Option::as_ref))
            .take(ROWS_CAP);
        for row in iter.flatten() {
            for (ask, n) in asks.iter().zip(ns) {
                if out.contains_key(&ask.id) || !n.iter().any(|needle| row.low.contains(needle.as_str())) {
                    continue;
                }
                let cand = Answered {
                    kind: "row",
                    cite: row.id.clone(),
                    state: row.state.clone(),
                    at: row.at.clone(),
                };
                if out.get(&ask.id).is_none_or(|prev: &Answered| prev.at <= cand.at) {
                    out.insert(ask.id.clone(), cand);
                }
            }
        }
        out
    }
}

fn follow_tail_cache() -> &'static AppendLogCache<FollowTailState> {
    static CACHE: OnceLock<AppendLogCache<FollowTailState>> = OnceLock::new();
    CACHE.get_or_init(|| AppendLogCache::new(FOLLOW_CACHE_CAP))
}

/// What the ledger's tail says about these asks, keyed by the ask's id: uses [`AppendLogCache`] so
/// steady-state calls read 0 B when settled and only appended bytes on growth.
fn answered_in_follow_cached(path: &Path, asks: &[OpenAsk], ns: &[Vec<String>]) -> BTreeMap<String, Answered> {
    let cache = follow_tail_cache();
    if let Some(state) = cache.settled_hit(path) {
        if state.covers(state.end_offset) {
            return state.match_asks(asks, ns);
        }
    }
    // fail-open-allow: advisory aftlog cross-check treats missing or unreadable follow.jsonl as no row match
    let Ok(mut file) = open_no_follow(path, OpenOptions::new().read(true), true) else {
        return BTreeMap::new();
    };
    let Ok(meta) = file.metadata() else {
        return BTreeMap::new();
    };
    if !meta.is_file() {
        return BTreeMap::new();
    }
    let post_stamp = FileStamp::from_meta(&meta);
    let file_len = post_stamp.len;
    if file_len == 0 {
        return BTreeMap::new();
    }
    match cache.resume_or_hit(path, &mut file, post_stamp) {
        Ok(state) if state.covers(file_len) => {
            return state.match_asks(asks, ns);
        }
        Err((mut state, read_to))
            if read_to > 0
                && file_len.saturating_sub(read_to) < ROW_SCAN_BYTES
                && state.covers(file_len) =>
        {
            let span = file_len.saturating_sub(read_to);
            if let Ok(appended) = read_exact_slice(&mut file, read_to, span) {
                if file_len >= COLD_FADVISE_BYTES && !appended.is_empty() {
                    fadvise_dontneed_range(&file, read_to, appended.len() as u64);
                }
                state.ingest_chunk(&appended, read_to);
                state.evict_to_tail();
                let out = state.match_asks(asks, ns);
                if (state.partial.len() as u64) <= ROW_SCAN_BYTES {
                    cache.store(path, &mut file, post_stamp, state.end_offset, state);
                }
                return out;
            }
        }
        _ => {}
    }
    let truncated = file_len > ROW_SCAN_BYTES;
    let read_start = if truncated { file_len - ROW_SCAN_BYTES } else { 0 };
    let read_len = file_len.saturating_sub(read_start);
    let Ok(raw) = read_exact_slice(&mut file, read_start, read_len) else {
        return BTreeMap::new();
    };
    if file_len >= COLD_FADVISE_BYTES && !raw.is_empty() {
        fadvise_dontneed_range(&file, read_start, raw.len() as u64);
    }
    let mut state = FollowTailState {
        window_cut: read_start,
        window_truncated: truncated,
        partial_start: read_start,
        ..FollowTailState::default()
    };
    state.ingest_chunk(&raw, read_start);
    state.evict_to_tail();
    let out = state.match_asks(asks, ns);
    if (state.partial.len() as u64) <= ROW_SCAN_BYTES {
        cache.store(path, &mut file, post_stamp, state.end_offset, state);
    }
    out
}

#[derive(Clone)]
struct MeldLaneCheck {
    probe: AppendProbe,
    matched: bool,
}

#[derive(Clone)]
struct MeldAskEntry {
    key: (PathBuf, String),
    lanes: HashMap<PathBuf, MeldLaneCheck>,
}

fn meld_ask_cache() -> &'static Mutex<Vec<MeldAskEntry>> {
    static CACHE: OnceLock<Mutex<Vec<MeldAskEntry>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(Vec::new()))
}

/// Process-wide heap census for aftlog's bounded meld-lane check memo.
pub(crate) fn census() -> Vec<fleetd_infra::heap::Reading> {
    use fleetd_infra::heap::{bytes_of, Reading};
    let reading = Reading::new(
        "hooks.aftlog.meld_checks",
        "aftlog.rs:MELD_ASK_CACHE",
        "MELD_CACHE_MAX_ASKS (64) x MELD_CACHE_MAX_LANES_PER_ASK (1024)",
    )
    .bound(MELD_CACHE_MAX_ASKS)
    .read(meld_ask_cache(), |r, held| {
        let mut total_lanes = 0usize;
        let mut bytes: u64 = 0;
        for entry in held.iter() {
            total_lanes = total_lanes.saturating_add(entry.lanes.len());
            bytes = bytes
                .saturating_add(bytes_of(&entry.key.0))
                .saturating_add(bytes_of(&entry.key.1))
                .saturating_add((entry.lanes.capacity() * (std::mem::size_of::<PathBuf>() + std::mem::size_of::<MeldLaneCheck>() + 160)) as u64);
        }
        r.entries(total_lanes).bytes(bytes)
    });
    vec![reading]
}

fn needles_key(ns: &[String]) -> String {
    let mut joined = String::new();
    for (i, n) in ns.iter().enumerate() {
        if i > 0 {
            joined.push('\0');
        }
        joined.push_str(n);
    }
    sha256_hex(joined.as_bytes())
}

fn lane_label(path: &Path) -> String {
    let name = path.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
    if path.parent().is_some_and(|p| p.file_name().is_some_and(|f| f == "dm")) {
        format!("dm/{name}")
    } else {
        name
    }
}

fn meld_answered(cite: String) -> Answered {
    Answered { kind: "meld", cite, state: "a meld holds these words".into(), at: String::new() }
}

/// What the melds say about every remaining ask: scans each chat/dm lane AT MOST ONCE across all
/// remaining asks, skipping settled unchanged lanes with 0 read bytes and scanning only the appended
/// delta (+ overlap) on append-only growth.
fn answered_in_melds_batch(
    chat_dir: &Path,
    asks: &[(&OpenAsk, &[String])],
    out: &mut BTreeMap<String, Answered>,
) {
    if asks.is_empty() {
        return;
    }
    let mut lanes: Vec<PathBuf> = Vec::new();
    for dir in [chat_dir.to_path_buf(), chat_dir.join("dm")] {
        if let Ok(mut entries) = fleetd_infra::fs::regular_files(&dir) {
            entries.retain(|p| p.extension().is_some_and(|e| e == "jsonl"));
            entries.sort();
            lanes.extend(entries);
        }
    }
    if lanes.is_empty() {
        return;
    }

    let keys: Vec<(PathBuf, String)> = asks
        .iter()
        .map(|(_, ns)| (chat_dir.to_path_buf(), needles_key(ns)))
        .collect();
    let mut cached_maps: Vec<HashMap<PathBuf, MeldLaneCheck>> = {
        let mut held = meld_ask_cache().lock().unwrap_or_else(|e| e.into_inner());
        keys.iter()
            .map(|k| {
                if let Some(pos) = held.iter().position(|e| &e.key == k) {
                    touch(&mut held, pos);
                    held.last().map(|e| e.lanes.clone()).unwrap_or_default()
                } else {
                    HashMap::new()
                }
            })
            .collect()
    };
    let mut dirty = vec![false; asks.len()];
    let mut pending: Vec<usize> = (0..asks.len()).collect();

    for lane in &lanes {
        if pending.is_empty() {
            break;
        }
        let Some(stat) = FileStamp::of_file(lane) else {
            continue;
        };
        let settled = stat.settled();
        let mut need_open: Vec<usize> = Vec::new();
        let mut next_pending: Vec<usize> = Vec::with_capacity(pending.len());
        let label = lane_label(lane);

        for &idx in &pending {
            if settled {
                if let Some(prev) = cached_maps[idx].get(lane) {
                    if prev.probe.stamp == stat {
                        if prev.matched {
                            out.insert(asks[idx].0.id.clone(), meld_answered(label.clone()));
                        } else {
                            next_pending.push(idx);
                        }
                        continue;
                    }
                }
            }
            need_open.push(idx);
        }

        if !need_open.is_empty() {
            // fail-open-allow: advisory aftlog cross-check skips an unreadable chat/dm lane rather than failing the reading
            let Ok(mut file) = open_no_follow(lane, OpenOptions::new().read(true), true) else {
                next_pending.extend(need_open);
                pending = next_pending;
                continue;
            };
            let Ok(meta) = file.metadata() else {
                next_pending.extend(need_open);
                pending = next_pending;
                continue;
            };
            if !meta.is_file() {
                next_pending.extend(need_open);
                pending = next_pending;
                continue;
            }
            let post_stamp = FileStamp::from_meta(&meta);
            let file_len = post_stamp.len;
            let tail_from = file_len.saturating_sub(MELD_SCAN_BYTES);

            let mut need_full_tail: Vec<usize> = Vec::new();
            let mut delta_slices: BTreeMap<u64, String> = BTreeMap::new();
            let mut current_probe: Option<Option<AppendProbe>> = None;
            let mut capture_probe = |file: &mut fs::File| -> Option<AppendProbe> {
                current_probe
                    .get_or_insert_with(|| {
                        if file_len == 0 {
                            return None;
                        }
                        let end_ok = file.metadata().ok().is_some_and(|m| FileStamp::from_meta(&m) == post_stamp);
                        end_ok.then(|| AppendProbe::capture(file, post_stamp, file_len).ok()).flatten()
                    })
                    .clone()
            };

            for idx in need_open {
                let prev = cached_maps[idx].get(lane).cloned();
                let Some(prev) = prev else {
                    need_full_tail.push(idx);
                    continue;
                };
                if !prev.probe.prefix_matches(&mut file, post_stamp) {
                    need_full_tail.push(idx);
                    continue;
                }
                // Exact same bytes as last scan (inside racy window, verified by head+tail probe).
                if file_len == prev.probe.read_to {
                    if prev.matched {
                        out.insert(asks[idx].0.id.clone(), meld_answered(label.clone()));
                    } else {
                        next_pending.push(idx);
                    }
                    continue;
                }
                // Append-only growth on same inode.
                let delta = file_len.saturating_sub(prev.probe.read_to);
                if prev.matched {
                    if file_len <= MELD_SCAN_BYTES {
                        // Nothing has aged out of the 1 MiB tail yet; match still holds.
                        if let Some(probe) = capture_probe(&mut file) {
                            cached_maps[idx].insert(lane.clone(), MeldLaneCheck { probe, matched: true });
                            dirty[idx] = true;
                        }
                        out.insert(asks[idx].0.id.clone(), meld_answered(label.clone()));
                    } else {
                        // Positive match may have aged out of the 1 MiB tail: re-verify once.
                        need_full_tail.push(idx);
                    }
                    continue;
                }
                if delta >= MELD_SCAN_BYTES {
                    need_full_tail.push(idx);
                    continue;
                }
                // Previously absent: scan only `[read_to - overlap .. file_len]` (bounded by tail_from).
                let start = prev.probe.read_to.saturating_sub(MELD_OVERLAP_BYTES).max(tail_from);
                let low = match delta_slices.get(&start) {
                    Some(s) => Some(s.as_str()),
                    None => {
                        let span = file_len.saturating_sub(start);
                        match read_exact_slice(&mut file, start, span) {
                            Ok(bytes) => {
                                if file_len >= COLD_FADVISE_BYTES && !bytes.is_empty() {
                                    fadvise_dontneed_range(&file, start, bytes.len() as u64);
                                }
                                let norm_s = norm(&String::from_utf8_lossy(&bytes));
                                delta_slices.insert(start, norm_s);
                                delta_slices.get(&start).map(String::as_str)
                            }
                            Err(_) => None,
                        }
                    }
                };
                let Some(low) = low else {
                    need_full_tail.push(idx);
                    continue;
                };
                let matched = asks[idx].1.iter().any(|n| low.contains(n.as_str()));
                if let Some(probe) = capture_probe(&mut file) {
                    if cached_maps[idx].len() < MELD_CACHE_MAX_LANES_PER_ASK || cached_maps[idx].contains_key(lane) {
                        cached_maps[idx].insert(lane.clone(), MeldLaneCheck { probe, matched });
                        dirty[idx] = true;
                    }
                }
                if matched {
                    out.insert(asks[idx].0.id.clone(), meld_answered(label.clone()));
                } else {
                    next_pending.push(idx);
                }
            }

            if !need_full_tail.is_empty() {
                if let Ok(bytes) = tail_bytes_open(&mut file, file_len, MELD_SCAN_BYTES) {
                    let low = norm(&String::from_utf8_lossy(&bytes));
                    let probe = capture_probe(&mut file);
                    for idx in need_full_tail {
                        let matched = asks[idx].1.iter().any(|n| low.contains(n.as_str()));
                        if let Some(ref p) = probe {
                            if cached_maps[idx].len() < MELD_CACHE_MAX_LANES_PER_ASK || cached_maps[idx].contains_key(lane) {
                                cached_maps[idx].insert(lane.clone(), MeldLaneCheck { probe: p.clone(), matched });
                                dirty[idx] = true;
                            }
                        } else if cached_maps[idx].remove(lane).is_some() {
                            dirty[idx] = true;
                        }
                        if matched {
                            out.insert(asks[idx].0.id.clone(), meld_answered(label.clone()));
                        } else {
                            next_pending.push(idx);
                        }
                    }
                } else {
                    next_pending.extend(need_full_tail);
                }
            }
        }
        pending = next_pending;
    }

    if dirty.iter().any(|&d| d) {
        let mut held = meld_ask_cache().lock().unwrap_or_else(|e| e.into_inner());
        for ((key, map), was_dirty) in keys.into_iter().zip(cached_maps).zip(dirty) {
            if was_dirty {
                hold_newest(&mut held, MELD_CACHE_MAX_ASKS, MeldAskEntry { key, lanes: map }, |a, b| a.key == b.key);
            }
        }
    }
}

/// What main says about these asks: runs `git log -n 400` AT MOST ONCE across all remaining asks.
fn answered_on_main_batch(
    cwd: &Path,
    asks: &[(&OpenAsk, &[String])],
    out: &mut BTreeMap<String, Answered>,
) {
    if asks.is_empty() {
        return;
    }
    let mut cmd = std::process::Command::new("git");
    cmd.arg("-C").arg(cwd).args(["log", "-n", &MAIN_LOG.to_string(), "--format=%h%x1f%cs%x1f%s"]);
    cmd.env("GIT_CONFIG_GLOBAL", "/dev/null").env("GIT_OPTIONAL_LOCKS", "0").env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_CONFIG_NOSYSTEM", "1");
    let Ok(got) = fleetd_infra::child::capped(&mut cmd, None, Duration::from_secs(10), 4 << 20) else { return };
    let mut remaining: Vec<usize> = (0..asks.len()).collect();
    for line in String::from_utf8_lossy(&got.out).lines() {
        if remaining.is_empty() {
            break;
        }
        let mut parts = line.split('\x1f');
        let (Some(sha), Some(at), Some(subject)) = (parts.next(), parts.next(), parts.next()) else { continue };
        let low = norm(subject);
        remaining.retain(|&idx| {
            if asks[idx].1.iter().any(|n| low.contains(n.as_str())) {
                out.insert(
                    asks[idx].0.id.clone(),
                    Answered { kind: "main", cite: sha.to_string(), state: "landed on main".into(), at: at.to_string() },
                );
                false
            } else {
                true
            }
        });
    }
}

/// What already answers each of these asks, keyed by the ask's id: the ledger first (a row holds the landing and the
/// state), then main, then the melds. An ask nothing cites is `None`, and is the reader's to name.
pub fn answers_for(
    global_dir: &Path,
    cwd: Option<&Path>,
    chat_dir: Option<&Path>,
    asks: &[OpenAsk],
) -> BTreeMap<String, Answered> {
    if asks.is_empty() {
        return BTreeMap::new();
    }
    let ns: Vec<Vec<String>> = asks.iter().map(needles).collect();
    let mut out = answered_in_follow_cached(&global_dir.join("follow.jsonl"), asks, &ns);
    // The native record is HALF the rows (fleetd-tasks lib.rs:751): an id its routed ledger holds alone reads as
    // unstarted here.
    let routed = answered_in_routed_rows(global_dir, asks, &ns);
    for (ask, hit) in asks.iter().zip(routed) {
        if !out.contains_key(&ask.id) {
            if let Some(hit) = hit {
                out.insert(ask.id.clone(), hit);
            }
        }
    }
    if let Some(dir) = cwd {
        let rem: Vec<(&OpenAsk, &[String])> = asks
            .iter()
            .zip(&ns)
            .filter(|(ask, _)| !out.contains_key(&ask.id))
            .map(|(ask, n)| (ask, n.as_slice()))
            .collect();
        answered_on_main_batch(dir, &rem, &mut out);
    }
    if let Some(dir) = chat_dir {
        let rem: Vec<(&OpenAsk, &[String])> = asks
            .iter()
            .zip(&ns)
            .filter(|(ask, _)| !out.contains_key(&ask.id))
            .map(|(ask, n)| (ask, n.as_slice()))
            .collect();
        answered_in_melds_batch(dir, &rem, &mut out);
    }
    out
}

/// What the ROUTED record answers for each ask, keyed the same way, `None` where nothing cites it. The routed union is
/// read through [`fleetd_tasks::Tasks::open`]'s own door ([`Tasks::union_rows`]), so the route index, the project
/// ledgers and the native-vs-routed tie-break ([`fleetd_tasks::legacy`]) are the fleet's, not a second reader's.
///
/// The union is folded once per reading and kept in the resident fold checkpoint (`.state/folds/task-union-*.ckpt`),
/// which is what makes it affordable: the cold fold reads every routed ledger whole. A union that does not read is
/// `None` for every ask (fail-open-allow: the aftlog is advisory, and a fold that does not read must not silence the
/// reading), which leaves main and the melds to answer the ask as before.
fn answered_in_routed_rows(
    global_dir: &Path,
    asks: &[OpenAsk],
    ns: &[Vec<String>],
) -> Vec<Option<Answered>> {
    let settings = match fleetd_tasks::settings::Settings::load(global_dir) {
        Ok(s) => s,
        Err(_) => return vec![None; asks.len()],
    };
    let rows = match fleetd_tasks::Tasks::open(global_dir).union_rows(&settings) {
        Ok(rows) => rows,
        Err(_) => return vec![None; asks.len()],
    };
    asks.iter()
        .zip(ns)
        .map(|(ask, needles)| {
            let cites = |row: &fleetd_tasks::record::Row| needles.iter().any(|n| row_low(row).contains(n.as_str()));
            // The id's own row first, then the newest routed row anywhere that cites the ask: a row's own stamp is its
            // word, as the native tail's is.
            let mut best: Option<&fleetd_tasks::record::Row> = rows.rows.get(&ask.id).filter(|row| cites(row)).map(Arc::as_ref);
            for row in rows.rows.values().filter(|row| cites(row)) {
                if best.is_none_or(|prev| stamp_of(prev) <= stamp_of(row)) {
                    best = Some(row);
                }
            }
            best.map(|row| Answered {
                kind: "row",
                cite: fleetd_tasks::record::s(row, "id").to_owned(),
                state: fleetd_tasks::record::state_word(row).unwrap_or_default().to_owned(),
                at: stamp_of(row).to_owned(),
            })
        })
        .collect()
}

/// A routed row's stamp as text: its `last_updated`, else its `ts` (a routed row carries neither `at` nor a formatted
/// `ts`). Compared as text so the newest wins without a parse the advisory reading cannot afford to refuse on.
fn stamp_of(row: &fleetd_tasks::record::Row) -> String {
    let text = fleetd_tasks::record::s(row, "last_updated");
    if !text.is_empty() {
        return text.to_owned();
    }
    fleetd_tasks::record::f(row, "ts").map(|ts| format!("{ts}")).unwrap_or_default()
}

/// A routed row's words in the needles' register: every string it holds, lowercased and stripped of everything that is
/// not a letter or a digit, so a quote of the ask matches wherever the row's own sentence starts.
fn row_low(row: &fleetd_tasks::record::Row) -> String {
    let mut out = String::new();
    for value in row.values() {
        match value {
            Value::String(s) => out.push_str(s),
            Value::Array(items) => {
                for item in items {
                    if let Value::String(s) = item {
                        out.push_str(s);
                    }
                }
            }
            _ => {}
        }
    }
    norm(&out)
}

// ---------- the per-session state ----------

fn dir(global_dir: &Path) -> PathBuf {
    global_dir.join(".state").join("aftlog")
}

fn state_path(global_dir: &Path, session: &str) -> PathBuf {
    dir(global_dir).join(format!("{}.json", fleetd_infra::text::pk_slug(session, 60)))
}

/// The ledger of what readings named as slipped, one row per item.
pub fn cuts_path(global_dir: &Path) -> PathBuf {
    global_dir.join(".state").join("aftlog-cuts.jsonl")
}

fn with_state<R>(global_dir: &Path, session: &str, f: impl FnOnce(&mut Map<String, Value>) -> (bool, R)) -> Option<R> {
    let d = dir(global_dir);
    fleetd_infra::fs::create_private_dirs(&d).ok()?;
    let path = state_path(global_dir, session);
    let lock = PathBuf::from(format!("{}.lock", path.display()));
    let _held = LockGuard::exclusive_until(&lock, Instant::now() + LOCK_WAIT, LOCK_STEP).ok()?;
    let mut doc = match read_regular(&path).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok()) {
        Some(Value::Object(m)) => m,
        _ => Map::new(),
    };
    let (write, out) = f(&mut doc);
    if write {
        doc.insert("v".into(), json!(1));
        doc.insert("session".into(), json!(session));
        let bytes = serde_json::to_vec(&Value::Object(doc)).ok()?;
        replace_atomic(&path, &bytes, ReplaceOptions { mode: 0o600 }).ok()?;
    }
    Some(out)
}

/// Count one Stop that ended a turn; true when this Stop is due a reading (every `every`-th; 0 never).
pub fn count_stop(global_dir: &Path, session: &str, every: u64) -> bool {
    if every == 0 || session.is_empty() {
        return false;
    }
    with_state(global_dir, session, |doc| {
        let stops = doc.get("stops").and_then(Value::as_u64).unwrap_or(0) + 1;
        doc.insert("stops".into(), json!(stops));
        // A full prompt can defer a line across an entire cadence. Do not spend another
        // reading or overwrite the one slot until settlement records its delivery.
        let waiting = doc.get("pending").and_then(|p| p.get("delivered")).and_then(Value::as_bool) == Some(false);
        (true, !waiting && stops % every == 0)
    })
    .unwrap_or(false)
}

/// What one reading came to, recorded on the session's state whatever it was.
fn note(global_dir: &Path, session: &str, at: &str, outcome: &str, route: &str, pending: Option<Value>) {
    with_state(global_dir, session, |doc| {
        doc.insert("last".into(), json!({"at": at, "outcome": outcome, "route": route}));
        if let Some(p) = pending {
            doc.insert("pending".into(), p);
        }
        (true, ())
    });
}

/// The input of one reading.
pub struct Ask<'a> {
    pub global_dir: &'a Path,
    pub session: &'a str,
    pub seat: Option<&'a str>,
    pub cwd: Option<&'a Path>,
    pub chat_dir: Option<&'a Path>,
    pub transcript: &'a Path,
    pub asks: &'a [OpenAsk],
    pub knobs: &'a Knobs,
    pub at: &'a str,
}

/// One reading, start to end: read the tail, refuse to judge when the seat's family is unknown, ask each route of another
/// family in order until one answers, keep the line for the next prompt and its items in the cuts ledger. The outcome and
/// the route that answered are recorded on the session's state (and returned) whatever they are.
pub fn produce(ask: &Ask<'_>, judge: &dyn Fn(&str, &str) -> Result<String, String>) -> Result<Option<Reading>, String> {
    let k = ask.knobs;
    let done = |outcome: &str, route: &str, pending: Option<Value>| note(ask.global_dir, ask.session, ask.at, outcome, route, pending);
    if ask.asks.is_empty() {
        done("skipped: no open owner asks to read against", "", None);
        return Ok(None);
    }
    let (turns, seat_model) = match read_turns(ask.transcript, k.tail_bytes) {
        Ok(got) => got,
        Err(e) => {
            let why = format!("transcript unreadable: {e}");
            done(&format!("skipped: {why}"), "", None);
            return Err(why);
        }
    };
    if turns.is_empty() {
        done("skipped: no turns in the transcript's tail", "", None);
        return Ok(None);
    }
    let Some(seat_family) = seat_model.as_deref().map(family).filter(|f| !f.is_empty()) else {
        let why = "family unknown: the transcript's tail names no model, so no reader can be shown to be of another family".to_string();
        done(&format!("refused: {why}"), "", None);
        return Err(why);
    };
    let prompt = build_prompt(ask.asks, &turns);
    let mut misses = Vec::new();
    let mut answered = None;
    for route in &k.routes {
        match route_family(route, &k.router_model) {
            None => misses.push(format!("{route}: family unknown")),
            Some(f) if f == seat_family => misses.push(format!("{route}: same family as the seat ({f})")),
            Some(_) => match judge(route, &prompt) {
                Ok(answer) => {
                    answered = Some((route.clone(), answer));
                    break;
                }
                Err(why) => misses.push(format!("{route}: {why}")),
            },
        }
    }
    let Some((route, answer)) = answered else {
        let why = format!("no route answered: {}", misses.join("; "));
        done(&format!("failed: {why}"), "", None);
        return Err(why);
    };
    let (route, answer) = if says_nothing(&answer) {
        match judge(&route, &format!("{prompt}{ASK_AGAIN}")) {
            Ok(again) if !says_nothing(&again) => (route, again),
            _ => {
                done("bare: the reader named only the ask id, or said nothing", &route, None);
                return Ok(None);
            }
        }
    } else {
        (route, answer)
    };
    let Some(mut reading) = parse_answer(&answer, k.max_bytes) else {
        done("none", &route, None);
        return Ok(None);
    };
    let head = |a: &OpenAsk| a.id.chars().filter(|c| *c != '-').take(6).collect::<String>();
    let mut cited_ids = HashSet::new();
    let mut cited_asks: Vec<OpenAsk> = Vec::new();
    let item_lows: Vec<String> = reading.items.iter().map(|i| i.to_lowercase()).collect();
    for low in &item_lows {
        if let Some(a) = ask.asks.iter().find(|a| low.contains(&head(a))) {
            if cited_ids.insert(a.id.clone()) {
                cited_asks.push(a.clone());
            }
        }
    }
    let answers = if cited_asks.is_empty() {
        BTreeMap::new()
    } else {
        answers_for(ask.global_dir, ask.cwd, ask.chat_dir, &cited_asks)
    };
    let mut checked = Vec::with_capacity(reading.items.len());
    for (item, low) in reading.items.iter().zip(&item_lows) {
        let asked = ask.asks.iter().find(|a| low.contains(&head(a)));
        match asked.and_then(|a| answers.get(&a.id)) {
            // The ask is answered: say what answers it, with its state and its stamp, and never the reader's word over it.
            Some(e) => checked.push(format!("[{}] {} {}: {}{}", head(asked.unwrap()), e.kind, e.cite, e.state,
                                            if e.at.is_empty() { String::new() } else { format!(" at {}", e.at) })),
            None => checked.push(item.clone()),
        }
    }
    reading = Reading { line: render_line(&checked, k.max_bytes), items: checked };
    // An item said to this session in its last `repeat` readings is not said again: a repeated item is noise.
    let said = remember(ask.global_dir, ask.session, k.repeat, &reading.items);
    let fresh: Vec<String> = reading.items.iter().filter(|i| !said.contains(&item_key(i))).cloned().collect();
    if fresh.is_empty() {
        done(&format!("repeats: every item was said in the last {} readings", k.repeat), &route, None);
        return Ok(None);
    }
    if fresh.len() < reading.items.len() {
        reading = Reading { line: render_line(&fresh, k.max_bytes), items: fresh };
    }
    let id = sha256_hex(format!("{}\n{}", ask.at, reading.line).as_bytes())[..12].to_string();
    let pending = json!({
        "id": id, "line": reading.line, "items": reading.items, "route": route, "at": ask.at, "skipped": misses,
        "seat": ask.seat, "delivered": false, "prompt_sha": sha256_hex(prompt.as_bytes())[..12].to_string(),
    });
    let mut rows = String::new();
    for item in &reading.items {
        rows.push_str(&json!({"v": 1, "ts": ask.at, "session": ask.session, "seat": ask.seat, "id": id, "route": route, "item": item}).to_string());
        rows.push('\n');
    }
    append_bounded(&cuts_path(ask.global_dir), rows.as_bytes());
    done("named", &route, Some(pending));
    Ok(Some(reading))
}

/// The item keys said in this session's last `k` readings (before this one), and this reading's fresh keys kept as the
/// newest. k == 0 remembers nothing.
fn remember(global_dir: &Path, session: &str, k: usize, items: &[String]) -> HashSet<String> {
    if k == 0 {
        return HashSet::new();
    }
    with_state(global_dir, session, |doc| {
        let mut recent: Vec<Vec<String>> = doc
            .get("said")
            .and_then(Value::as_array)
            .map(|a| a.iter().map(|r| r.as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_string).collect()).collect())
            .unwrap_or_default();
        let said: HashSet<String> = recent.iter().flatten().cloned().collect();
        let fresh: Vec<String> = items.iter().map(|i| item_key(i)).filter(|key| !said.contains(key)).collect();
        if !fresh.is_empty() {
            recent.insert(0, fresh);
            recent.truncate(k);
            doc.insert("said".into(), json!(recent));
        }
        (!items.is_empty(), said)
    })
    .unwrap_or_default()
}

/// Append to a private ledger in the state dir, rolled to `.1` at its size bound.
pub(crate) fn append_bounded(path: &Path, data: &[u8]) {
    if fleetd_infra::fs::create_private_dirs(path.parent().unwrap_or(path)).is_err() {
        return;
    }
    if fs::symlink_metadata(path).is_ok_and(|m| m.is_file() && m.len().saturating_add(data.len() as u64) > CUTS_MAX_BYTES) {
        let _ = fs::rename(path, format!("{}.1", path.display()));
    }
    let mut options = OpenOptions::new();
    options.append(true).create(true).mode(0o600);
    if let Ok(mut f) = open_no_follow(path, &mut options, true) {
        if f.metadata().is_ok_and(|m| m.is_file()) {
            let _ = f.write_all(data);
        }
    }
}

/// The line the session's next prompt carries, with its id: a reading not yet delivered.
pub fn pending(global_dir: &Path, session: &str) -> Option<(String, String)> {
    if session.is_empty() {
        return None;
    }
    let doc = read_regular(&state_path(global_dir, session)).ok()?;
    let doc: Value = serde_json::from_slice(&doc).ok()?;
    let p = doc.get("pending")?;
    if p.get("delivered").and_then(Value::as_bool) != Some(false) {
        return None;
    }
    Some((p.get("id")?.as_str()?.to_string(), p.get("line")?.as_str()?.to_string()))
}

/// Once the prompt's answer that carried it has left: the reading `id` is delivered and is not said again.
pub fn delivered(global_dir: &Path, session: &str, id: &str, at: &str) {
    with_state(global_dir, session, |doc| {
        let Some(p) = doc.get_mut("pending").and_then(Value::as_object_mut) else { return (false, ()) };
        if p.get("id").and_then(Value::as_str) != Some(id) {
            return (false, ());
        }
        p.insert("delivered".into(), json!(true));
        p.insert("delivered_at".into(), json!(at));
        (true, ())
    });
}

/// The newest `n` cuts the ledger holds for `session`, newest first, for the power-compact carry.
pub fn cuts_for(global_dir: &Path, session: &str, n: usize) -> Vec<Value> {
    if session.is_empty() || n == 0 {
        return Vec::new();
    }
    let Ok((raw, truncated)) = read_no_follow(&cuts_path(global_dir), CUTS_SCAN_BYTES, true) else { return Vec::new() };
    let text = String::from_utf8_lossy(&raw);
    let mut lines: Vec<&str> = text.split('\n').collect();
    if truncated && !lines.is_empty() {
        lines.remove(0);
    }
    lines
        .iter()
        .rev()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter(|r| r.get("session").and_then(Value::as_str) == Some(session))
        .take(n)
        .collect()
}

#[cfg(test)]
mod pending_tests {
    use super::*;

    #[test]
    fn a_deferred_line_survives_another_due_stop() {
        let dir = std::env::temp_dir().join(format!("aftlog-deferred-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let sid = "deferred";
        assert!(!count_stop(&dir, sid, 2));
        assert!(count_stop(&dir, sid, 2));
        note(&dir, sid, "t1", "named", "fixture", Some(json!({"id":"A", "line":"line A", "delivered":false})));
        assert!(!count_stop(&dir, sid, 2));
        assert!(!count_stop(&dir, sid, 2), "the next reading would replace A before delivery");
        assert_eq!(pending(&dir, sid), Some(("A".into(), "line A".into())));
        delivered(&dir, sid, "A", "t2");
        assert!(!count_stop(&dir, sid, 2));
        assert!(count_stop(&dir, sid, 2));
        std::fs::remove_dir_all(dir).unwrap();
    }

    fn pad_row(fill: &str) -> String {
        json!({"type": "user", "timestamp": "2026-12-24T01:00:00Z", "message": {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t", "content": fill.repeat(4000)}]}}).to_string() + "\n"
    }

    /// danger: stuck: aftlog::read_turns re-reads the full 3 MiB transcript tail on every due Stop instead of only the appended delta
    #[test]
    fn read_turns_reads_only_appended_tail_delta_on_repeat_calls() {
        let dir = std::env::temp_dir().join(format!("aftlog-inc-{}-{}", std::process::id(), fleetd_infra::time::unix_now_ns().unwrap_or(0)));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("t.jsonl");
        let pad = pad_row("X");
        let turn_row = |n: u32, m: &str| {
            json!({"type": "assistant", "timestamp": format!("2026-12-24T02:00:{:02}Z", n % 60), "message": {"model": m, "content": [{"type": "text", "text": format!("claim-{n:03}")}]}}).to_string() + "\n"
        };
        // First turn sits inside the initial 1 MiB tail (text_budget=16_000 -> raw_cap=1_048_576), then gets pushed out by growth.
        let body = pad.repeat(30) + &turn_row(1, "claude-opus-4-6") + &pad.repeat(240) + &turn_row(2, "claude-opus-4-6");
        fs::write(&path, body.as_bytes()).unwrap();
        let (t1, m1) = read_turns(&path, 16_000).unwrap();
        assert_eq!(m1.as_deref(), Some("claude-opus-4-6"));
        assert!(t1.iter().any(|t| t.text == "claim-001") && t1.iter().any(|t| t.text == "claim-002"));

        // Append ~40 KiB + a new turn: pushes claim-001 past the 1 MiB window boundary.
        let extra = pad.repeat(12) + &turn_row(3, "claude-sonnet-4-6");
        let mut f = OpenOptions::new().append(true).open(&path).unwrap();
        f.write_all(extra.as_bytes()).unwrap();
        drop(f);

        let mark = fleetd_infra::proc::thread_read_mark();
        let (t2, m2) = read_turns(&path, 16_000).unwrap();
        let delta = fleetd_infra::proc::thread_read_delta(mark).unwrap_or(0);
        // Exact parity with uncached read_no_follow + turns_of.
        let (raw, cut) = read_no_follow(&path, 1 << 20, true).unwrap();
        let raw_s = String::from_utf8_lossy(&raw);
        let mut lines: Vec<&str> = raw_s.split('\n').collect();
        if cut && !lines.is_empty() { lines.remove(0); }
        let expected = turns_of(lines.iter().copied(), 16_000);
        assert_eq!((&t2, &m2), (&expected.0, &expected.1));
        assert!(delta < 128 * 1024, "repeat read_turns should read only the appended delta (< 128 KiB, got {delta} B)");

        // Overwrite in place (shorter/different content): cache must invalidate cleanly.
        fs::write(&path, turn_row(9, "gpt-5")).unwrap();
        let (t3, m3) = read_turns(&path, 16_000).unwrap();
        let _ = fs::remove_dir_all(&dir);
        assert_eq!(m3.as_deref(), Some("gpt-5"));
        assert_eq!(t3.len(), 1);
        assert_eq!(t3[0].text, "claim-009");
    }

    /// danger: stuck: aftlog::produce reads 3 MiB of transcript even when there are no open owner asks
    #[test]
    fn produce_skips_transcript_read_when_no_open_asks() {
        let dir = std::env::temp_dir().join(format!("aftlog-noask-{}-{}", std::process::id(), fleetd_infra::time::unix_now_ns().unwrap_or(0)));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("t.jsonl");
        fs::write(&path, pad_row("Z").repeat(400).as_bytes()).unwrap();
        let k = Knobs { every: 1, routes: vec!["codex".into()], router_model: String::new(), max_bytes: 400, tail_bytes: 48_000, repeat: 3 };
        let ask = Ask { global_dir: &dir, session: "no-ask-sess", seat: None, cwd: None, chat_dir: None, transcript: &path, asks: &[], knobs: &k, at: "2026-12-24T02:00:00Z" };
        let mark = fleetd_infra::proc::thread_read_mark();
        let got = produce(&ask, &|_, _| Ok("none".into())).unwrap();
        let delta = fleetd_infra::proc::thread_read_delta(mark).unwrap_or(0);
        let _ = fs::remove_dir_all(&dir);
        assert_eq!(got, None);
        assert!(delta < 64 * 1024, "produce with empty asks must not read transcript (< 64 KiB, got {delta} B)");
    }

    /// danger: stuck: aftlog::answers_for re-reads follow.jsonl (8 MiB) and every chat/dm lane per unmatched ask (up to 8x38 MiB per due Stop on hook-after-slow)
    #[test]
    fn answers_for_scans_chat_lanes_once_and_reads_only_deltas_on_repeat_calls() {
        let dir = std::env::temp_dir().join(format!(
            "aftlog-answers-{}-{}",
            std::process::id(),
            fleetd_infra::time::unix_now_ns().unwrap_or(0)
        ));
        let _ = fs::remove_dir_all(&dir);
        let chat = dir.join("chat");
        let dm = chat.join("dm");
        fs::create_dir_all(&dm).unwrap();

        // ~2 MiB follow.jsonl with one matching task row for ask0.
        let mut follow = String::new();
        let filler = "f".repeat(4000);
        for i in 0..500 {
            follow.push_str(&json!({"kind": "note", "id": format!("n-{i}"), "ts": "2026-12-24T01:00:00Z", "body": filler}).to_string());
            follow.push('\n');
        }
        follow.push_str(&json!({"kind": "task", "id": "task/99001", "state": "open", "owner": "seat-a", "ts": "2026-12-24T02:00:00Z", "title": "covering ask00001 alpha beta gamma delta epsilon"}).to_string());
        follow.push('\n');
        fs::write(dir.join("follow.jsonl"), follow.as_bytes()).unwrap();

        // 16 chat/dm lanes x ~256 KiB = ~4 MiB total; none match initially.
        let chat_line = format!("{}\n", json!({"ts": "2026-12-24T01:00:00Z", "text": "c".repeat(2000)}));
        let chat_body = chat_line.repeat(128);
        for i in 0..12 {
            fs::write(chat.join(format!("room-{i:02}.jsonl")), chat_body.as_bytes()).unwrap();
        }
        for i in 0..4 {
            fs::write(dm.join(format!("seat-{i:02}.jsonl")), chat_body.as_bytes()).unwrap();
        }

        let asks = vec![
            OpenAsk { slug: "s0".into(), id: "ask00001-aaaa".into(), at: "2026-12-24T01:00".into(), words: "alpha beta gamma delta epsilon zeta".into() },
            OpenAsk { slug: "s1".into(), id: "ask00002-bbbb".into(), at: "2026-12-24T01:01".into(), words: "unmatched_one unique_phrase_alpha beta gamma".into() },
            OpenAsk { slug: "s2".into(), id: "ask00003-cccc".into(), at: "2026-12-24T01:02".into(), words: "unmatched_two unique_phrase_delta epsilon".into() },
            OpenAsk { slug: "s3".into(), id: "ask00004-dddd".into(), at: "2026-12-24T01:03".into(), words: "unmatched_three unique_phrase_theta iota".into() },
            OpenAsk { slug: "s4".into(), id: "ask00005-eeee".into(), at: "2026-12-24T01:04".into(), words: "unmatched_four unique_phrase_kappa lambda".into() },
        ];

        // 1. Cold call: must scan follow.jsonl once (~2 MiB) + chat lanes ONCE (~4 MiB), NOT 4x (~16 MiB).
        let m0 = fleetd_infra::proc::thread_read_mark();
        let a1 = answers_for(&dir, None, Some(&chat), &asks);
        let cold_read = fleetd_infra::proc::thread_read_delta(m0).unwrap_or(0);
        assert_eq!(a1.get("ask00001-aaaa").map(|a| (a.kind, a.cite.as_str())), Some(("row", "task/99001")));
        assert_eq!(a1.len(), 1, "only ask0 should match initially: {a1:?}");
        assert!(
            cold_read < 9 * 1024 * 1024,
            "cold answers_for must scan chat lanes once (< 9 MiB, got {cold_read} B)"
        );

        // 2. Unchanged repeat call: must hit caches and read < 64 KiB (not 18 MiB).
        let m1 = fleetd_infra::proc::thread_read_mark();
        let a2 = answers_for(&dir, None, Some(&chat), &asks);
        let warm_read = fleetd_infra::proc::thread_read_delta(m1).unwrap_or(0);
        assert_eq!(a2, a1);
        assert!(
            warm_read < 64 * 1024,
            "unchanged repeat answers_for must read < 64 KiB, got {warm_read} B"
        );

        // 3. Append a matching task row to follow.jsonl and a matching message to one DM lane:
        //    must read only deltas (< 128 KiB) and immediately see both matches.
        {
            let mut f = OpenOptions::new().append(true).open(dir.join("follow.jsonl")).unwrap();
            f.write_all(b"{\"kind\":\"task\",\"id\":\"task/99002\",\"state\":\"done\",\"owner\":\"seat-b\",\"ts\":\"2026-12-24T03:00:00Z\",\"title\":\"resolving ask00002\"}\n").unwrap();
        }
        {
            let mut f = OpenOptions::new().append(true).open(dm.join("seat-02.jsonl")).unwrap();
            f.write_all(b"{\"ts\":\"2026-12-24T03:01:00Z\",\"text\":\"meld notes for ask00003\"}\n").unwrap();
        }
        let m2 = fleetd_infra::proc::thread_read_mark();
        let a3 = answers_for(&dir, None, Some(&chat), &asks);
        let append_read = fleetd_infra::proc::thread_read_delta(m2).unwrap_or(0);
        assert_eq!(a3.get("ask00002-bbbb").map(|a| (a.kind, a.cite.as_str())), Some(("row", "task/99002")));
        assert_eq!(a3.get("ask00003-cccc").map(|a| (a.kind, a.cite.as_str())), Some(("meld", "dm/seat-02")));
        assert_eq!(a3.len(), 3, "{a3:?}");
        assert!(
            append_read < 256 * 1024,
            "append-only repeat answers_for must read only deltas (< 256 KiB, got {append_read} B)"
        );

        // 4. Overwrite dm/seat-02.jsonl removing the match: stale positive hit must clear immediately.
        fs::write(dm.join("seat-02.jsonl"), b"{\"ts\":\"2026-12-24T04:00:00Z\",\"text\":\"rewritten clean\"}\n").unwrap();
        let a4 = answers_for(&dir, None, Some(&chat), &asks);
        let _ = fs::remove_dir_all(&dir);
        assert!(!a4.contains_key("ask00003-cccc"), "overwritten lane must invalidate cached positive hit: {a4:?}");
        assert_eq!(a4.len(), 2, "{a4:?}");
    }

    /// danger: stuck: aftlog::produce runs answers_for on all open asks (up to 8) instead of only the asks cited in reading.items
    #[test]
    fn produce_checks_answers_only_for_asks_cited_in_reading() {
        let dir = std::env::temp_dir().join(format!(
            "aftlog-cited-only-{}-{}",
            std::process::id(),
            fleetd_infra::time::unix_now_ns().unwrap_or(0)
        ));
        let _ = fs::remove_dir_all(&dir);
        let chat = dir.join("chat");
        fs::create_dir_all(&chat).unwrap();

        let transcript = dir.join("t.jsonl");
        let turn = json!({
            "type": "assistant",
            "timestamp": "2026-12-24T02:00:00Z",
            "message": {"model": "claude-opus-4-6", "content": [{"type": "text", "text": "done checking"}]}
        })
        .to_string()
            + "\n";
        fs::write(&transcript, turn.as_bytes()).unwrap();

        // follow.jsonl answers ONLY ask0.
        fs::write(
            dir.join("follow.jsonl"),
            b"{\"kind\":\"task\",\"id\":\"task/99100\",\"state\":\"open\",\"owner\":\"seat-a\",\"ts\":\"2026-12-24T02:00:00Z\",\"title\":\"covers c1ted001\"}\n",
        )
        .unwrap();

        // 4 MiB of chat rooms that should NOT be touched at all when the judge cites only ask0.
        let chat_body = format!("{}\n", json!({"ts": "2026-12-24T01:00:00Z", "text": "m".repeat(2000)})).repeat(256);
        for i in 0..8 {
            fs::write(chat.join(format!("meld-{i:02}.jsonl")), chat_body.as_bytes()).unwrap();
        }

        let asks = vec![
            OpenAsk { slug: "s0".into(), id: "c1ted001-aaaa".into(), at: "2026-12-24T01:00".into(), words: "first cited ask words".into() },
            OpenAsk { slug: "s1".into(), id: "uncit002-bbbb".into(), at: "2026-12-24T01:01".into(), words: "second uncited ask words".into() },
            OpenAsk { slug: "s2".into(), id: "uncit003-cccc".into(), at: "2026-12-24T01:02".into(), words: "third uncited ask words".into() },
            OpenAsk { slug: "s3".into(), id: "uncit004-dddd".into(), at: "2026-12-24T01:03".into(), words: "fourth uncited ask words".into() },
            OpenAsk { slug: "s4".into(), id: "uncit005-eeee".into(), at: "2026-12-24T01:04".into(), words: "fifth uncited ask words".into() },
        ];
        let k = Knobs { every: 1, routes: vec!["codex".into()], router_model: String::new(), max_bytes: 400, tail_bytes: 48_000, repeat: 3 };
        let ask = Ask {
            global_dir: &dir,
            session: "cited-only-sess",
            seat: Some("seat-a"),
            cwd: None,
            chat_dir: Some(&chat),
            transcript: &transcript,
            asks: &asks,
            knobs: &k,
            at: "2026-12-24T02:00:00Z",
        };
        let mark = fleetd_infra::proc::thread_read_mark();
        let got = produce(&ask, &|_, _| Ok("[c1ted0] still unstarted".into())).unwrap();
        let delta = fleetd_infra::proc::thread_read_delta(mark).unwrap_or(0);
        let _ = fs::remove_dir_all(&dir);
        let reading = got.expect("expected reading");
        assert!(reading.line.contains("task/99100"), "cited ask answered by follow.jsonl: {}", reading.line);
        assert!(
            delta < 256 * 1024,
            "produce must not scan chat lanes for uncited asks (< 256 KiB, got {delta} B)"
        );
    }
}
