//! A resting seat refuses its own in-session schedule before any model call (gen3 fleetd/hooks/prompt_hold.py, f4da83fd9b,
//! and db4ca11da303: fleetd-rs answered UserPromptSubmit natively and never ran the hold, so a hard-reserve rest's own
//! 6-hourly `/loop` ran at 14:30Z and 20:30Z on 12-05).
//!
//! THE PROOF IS POSITIVE, NEVER "not the owner's". The harness writes a prompt's own record AFTER UserPromptSubmit, so no
//! test of the prompt record can tell the owner's words from a cron's. This reads the one record the harness writes BEFORE
//! the hook: `{"type": "system", "subtype": "scheduled_task_fire", "prompt": <the text it is about to deliver>}`. Only the
//! NEWEST such record in the bounded transcript tail is read, only when no prompt record was written after it, only when
//! its prompt is this hook's own text, and only when it is fresh: a scheduler older than the window is absent, and absence
//! refuses nothing. FAIL OPEN: a seat this call cannot name, an unread transcript or any fault refuses nothing; an
//! unreadable rest record holds as if the seat rests (unreadable owner intent holds wakers).
//!
//! Not carried here: gen3's second branch, a seat whose provider is cooling down (the posting pass's proxywatch record);
//! gen5's hook duty reads no proxywatch state yet.

// The rest record is wake::rest, the one model of the file (main, rescue-1210 a d2-rest-readers).
use fleetd_seats::lifecycle::{epoch_ts, rest_path};
use fleetd_seats::wake::rest::{invalid, kind_words, over, RestRecord};
use serde_json::{Map, Value};
use std::path::Path;

/// How old a fire record may be and still be this prompt's (gen3 FIRE_MAX_AGE_S: the harness writes the prompt record
/// 0-1 s after the fire, p99 1 s over 72 live pairs).
const FIRE_MAX_AGE_S: f64 = 300.0;
/// The harness truncates a fire record's `prompt` to this many characters, so a delivered text may OPEN with it.
const FIRE_PROMPT_CHARS: usize = 200;
/// The transcript tail read (gen3 `punt.prompt_tail_bytes` default).
const TAIL_BYTES: u64 = 8 << 20;
/// The harness-generated openings of a `/loop` wake's delivered text.
const LOOP_HEADS: &[&str] = &["# Autonomous loop tick", "# Autonomous loop check"];
const NEEDLE: &[u8] = b"\"scheduled_task_fire\"";

/// The seat's rest, as the hold reads it: Ok(Some) resting, Ok(None) not resting, Err(why) a record that does not read
/// (which holds as if the seat rests).
fn rest(global_dir: &Path, seat: &str, now: f64) -> Result<Option<RestRecord>, String> {
    if seat.is_empty() || seat == "." || seat == ".." || seat.contains(['/', '\\', '\0']) {
        return Ok(None);
    }
    let where_ = rest_path(global_dir, seat);
    // No-follow and fail closed: a symlink (dangling or not), a FIFO or an unreadable file holds as if the seat rests.
    let raw = match fleetd_infra::fs::read_regular(&where_) {
        Ok(raw) => raw,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("{} unreadable ({e})", where_.display())),
    };
    let doc: Value = serde_json::from_slice(&raw).map_err(|e| format!("{} unreadable (JSONDecodeError: {e})", where_.display()))?;
    if let Some(why) = invalid(&doc, seat) {
        return Err(format!("{} is not a rest record ({why})", where_.display()));
    }
    let rec: RestRecord = serde_json::from_value(doc).map_err(|e| format!("{} is not a rest record ({e})", where_.display()))?;
    Ok((!over(&rec, now)).then_some(rec))
}

/// The transcript's last `limit` bytes and whether it was cut (via the shared incremental tail cache).
fn tail(path: &Path, limit: u64) -> Option<crate::transcript_tail::TailRead> {
    // fail-open-allow: positive proof only (gen3 prompt_hold._newest_fire answers None on OSError): a transcript that does not read proves no fire, so nothing is refused
    crate::transcript_tail::read_tail_default(path, limit).ok()
}

fn find_from(hay: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    hay.get(from..)?.windows(needle.len()).position(|w| w == needle).map(|p| p + from)
}

fn rfind_before(hay: &[u8], needle: &[u8], before: usize) -> Option<usize> {
    hay.get(..before)?.windows(needle.len()).rposition(|w| w == needle)
}

/// Is a PROMPT record written after byte `at`? A fire whose prompt was already written announced an earlier prompt. A tool
/// result carries the promptId too and is not one.
fn prompt_after(raw: &[u8], at: usize) -> bool {
    let mut pos = at;
    while let Some(found) = find_from(raw, b"\"promptId\"", pos) {
        let lo = raw[..found].iter().rposition(|b| *b == b'\n').map_or(0, |p| p + 1);
        let Some(hi) = raw[found..].iter().position(|b| *b == b'\n').map(|p| p + found) else { return false };
        pos = hi;
        let Ok(record) = serde_json::from_slice::<Value>(&raw[lo..hi]) else { continue };
        if record.get("type").and_then(Value::as_str) == Some("user") && record.get("promptId").is_some_and(|p| !p.is_null() && p != "") {
            let tool_results = record.pointer("/message/content").and_then(Value::as_array)
                .is_some_and(|c| !c.is_empty() && c.iter().all(|b| b.get("type").and_then(Value::as_str) == Some("tool_result")));
            if !tool_results {
                return true;
            }
        }
    }
    false
}

/// The newest `scheduled_task_fire` record in the bounded transcript tail, or None.
/// Expands progressively (`64 KiB -> 512 KiB -> TAIL_BYTES`): if the suffix already contains a
/// matching fire OR any non-`tool_result` user `promptId` record (which proves any earlier fire has
/// a prompt after it), stop immediately without reading or caching an 8 MiB tail.
fn newest_fire(transcript: &Path) -> Option<Value> {
    for limit in [65_536u64, 524_288, TAIL_BYTES] {
        let got = tail(transcript, limit)?;
        let (raw, truncated) = (got.as_slice(), got.truncated);
        let partial_tail = !raw.is_empty() && !raw.ends_with(b"\n");
        let mut pos = raw.len();
        while let Some(at) = rfind_before(raw, NEEDLE, pos) {
            let lo = raw[..at].iter().rposition(|b| *b == b'\n').map_or(0, |p| p + 1);
            let hi = raw[at..].iter().position(|b| *b == b'\n').map_or(raw.len(), |p| p + at);
            pos = at;
            if (lo == 0 && truncated) || (hi == raw.len() && partial_tail) {
                continue; // a fragment at the window's own edge
            }
            let Ok(record) = serde_json::from_slice::<Value>(&raw[lo..hi]) else { continue };
            if record.get("type").and_then(Value::as_str) == Some("system")
                && record.get("subtype").and_then(Value::as_str) == Some("scheduled_task_fire")
            {
                return if prompt_after(raw, hi) { None } else { Some(record) };
            }
        }
        if !truncated || limit >= TAIL_BYTES {
            return None;
        }
        // Any complete non-tool_result user prompt inside this suffix proves any earlier fire is shadowed.
        let body_start = raw.iter().position(|&b| b == b'\n').map_or(raw.len(), |p| p + 1);
        if prompt_after(raw, body_start) {
            return None;
        }
    }
    None
}

/// The harness's slash-command envelope a delivered text carries: (name as spelled, `/loop`; args), or None. A content
/// that opens with a machine frame (any other leading tag) is no typed command.
fn command_envelope(text: &str) -> Option<(String, String)> {
    let lead = text.trim_start();
    if lead.starts_with('<') && !lead.starts_with("<command-") {
        return None;
    }
    let between = |open: &str, close: &str| {
        let a = text.find(open)? + open.len();
        let b = text[a..].find(close)? + a;
        Some(text[a..b].trim().to_owned())
    };
    let name = between("<command-name>", "</command-name>")?;
    Some((name, between("<command-args>", "</command-args>").unwrap_or_default()))
}

/// Is `text` the prompt `fire` announced? Exact, the harness's 200-character truncation of a longer one, the harness's own
/// `/loop` wake header under a `/loop` fire, or a slash command the harness delivers as its envelope.
fn matches(fire: &Value, text: &str) -> bool {
    let Some(fp) = fire.get("prompt").and_then(Value::as_str).filter(|p| !p.trim().is_empty()) else { return false };
    if text == fp {
        return true;
    }
    if fp.chars().count() == FIRE_PROMPT_CHARS && text.starts_with(fp) {
        return true;
    }
    if fp.trim() == "/loop" && LOOP_HEADS.iter().any(|h| text.starts_with(h)) {
        return true;
    }
    let Some((name, args)) = command_envelope(text) else { return false };
    let (head, rest) = fp.trim().split_once(' ').map_or((fp.trim(), ""), |(h, r)| (h, r));
    if head != name {
        return false;
    }
    let rest = rest.trim();
    rest.is_empty() || rest == args || (rest.chars().count() >= 16 && args.starts_with(rest)) || (args.chars().count() >= 16 && rest.starts_with(&*args))
}

/// The fire record that announced this prompt, or None: the newest fire in the tail, its prompt this hook's own text, and
/// fresh.
fn scheduled(transcript: &Path, text: &str, now: f64) -> Option<Value> {
    let newest = newest_fire(transcript)?;
    if !matches(&newest, text) {
        return None;
    }
    let stamp = newest.get("timestamp").and_then(Value::as_str)?;
    let at = fleetd_infra::time::UtcTimestamp::parse_rfc3339(stamp).or_else(|| fleetd_infra::time::UtcTimestamp::parse_iso_utc(stamp))?.as_unix_f64();
    (0.0..=FIRE_MAX_AGE_S).contains(&(now - at)).then_some(newest)
}

fn ts(epoch: Option<f64>) -> String { epoch.and_then(epoch_ts).unwrap_or_else(|| "None".into()) }

fn cut(text: &str, n: usize) -> String { text.chars().take(n).collect() }

/// The one line a held prompt is refused with (gen3 `_rest_line`).
fn rest_line(seat: &str, rec: &Result<Option<RestRecord>, String>) -> Option<String> {
    match rec {
        Ok(None) => None,
        Err(why) => Some(format!("fleet: this prompt is your own session schedule, and seat '{seat}' is held: its rest record does not \
                                  read ({why}). It is refused before any model call; the schedule resumes by itself when the record is \
                                  repaired or the rest ends.")),
        Ok(Some(rec)) => {
            let lifts = rec.until.map_or("no expiry recorded".to_owned(), |u| format!("until {}", ts(Some(u))));
            Some(format!("fleet: this prompt is your own session schedule, and seat '{seat}' is RESTING ({} since {}: \"{}\"; recorded by \
                          {}; {lifts}). It is refused before any model call; the schedule resumes by itself when the rest ends.",
                         kind_words(rec), ts(Some(rec.at)), cut(&rec.because, 200), cut(&rec.by, 64)))
        }
    }
}

/// The block reason for a positively-identified scheduled prompt at a resting seat, else None. The cheap read (the rest
/// record) runs before the transcript read, so an ordinary prompt at a seat that does not rest pays none.
pub fn refusal(global_dir: &Path, seat: Option<&str>, payload: &Map<String, Value>, now: f64) -> Option<String> {
    let seat = seat.filter(|s| !s.is_empty())?;
    let held = rest(global_dir, seat, now);
    if matches!(held, Ok(None)) {
        return None;
    }
    let text = payload.get("prompt").and_then(Value::as_str)?;
    let transcript = payload.get("transcript_path").and_then(Value::as_str).filter(|p| !p.is_empty())?;
    scheduled(Path::new(transcript), text, now)?;
    rest_line(seat, &held)
}
