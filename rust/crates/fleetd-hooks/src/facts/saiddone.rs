
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use fleetd_infra::pyjson::{self, PyJson};
use fleetd_infra::shell::is_py_space;
use fleetd_infra::time::{days_from_civil, UtcTimestamp, Zone};
use serde_json::{Map, Value};

use super::LiveFactContext;
use fleetd_infra::pyjson::truthy_opt as truthy;

/// `promises.RESULT_CHARS`: how much of one tool result a turn keeps.
const RESULT_CHARS: usize = 4000;
const AGY_TYPES: [&str; 4] = ["USER_INPUT", "SYSTEM_MESSAGE", "PLANNER_RESPONSE", "GENERIC"];
/// `saiddone.seat_path`: `<global>/.state/said-done/<seat>.json`.
pub fn seat_path(global_dir: &Path, seat: &str) -> PathBuf {
    global_dir.join(".state").join("said-done").join(format!("{seat}.json"))
}

/// A seat name a file under `.state/said-done/` can carry and stay there: the state read and the `saiddone_record`
/// writer (crate::settle::saiddone) refuse the same names.
pub fn seat_file_name(seat: &str) -> bool {
    !seat.is_empty() && seat != "." && seat != ".." && !seat.contains(['/', '\0'])
}

/// What said_done.ts `acts` and `match` read of a turn, by the settings they read: the tools that are acts beside Bash,
/// and how many leading characters of an act's text give its words.
struct Acts {
    tools: Vec<String>,
    chars: usize,
}

/// Direct-edit tool names that count as starting a promise (formerly `saiddone.do_tools`).
const SAIDDONE_DO_TOOLS: &[&str] = &["Edit", "Write", "MultiEdit", "NotebookEdit"];
/// Leading characters of an act's text kept for promise matching (formerly `saiddone.act_chars`).
const SAIDDONE_ACT_CHARS: usize = 1200;

impl Acts {
    fn of(settings: &BTreeMap<String, Value>) -> Self {
        let mut tools: Vec<String> = settings
            .get("saiddone.delegate_tools")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect();
        tools.extend(SAIDDONE_DO_TOOLS.iter().map(|s| (*s).to_string()));
        Self { tools, chars: SAIDDONE_ACT_CHARS }
    }
}

/// Try answering `saiddone.turn` from a suffix window. Returns `None` only when the window was
/// truncated AND no turn boundary was found inside it, signalling the caller to widen the window.
fn eval_turn_window(
    raw: &[u8],
    truncated: bool,
    acts: Option<&Acts>,
    final_window: bool,
    owner_ctx: Option<(&Path, &BTreeMap<String, Value>, Option<&str>)>,
) -> Option<Value> {
    let lines = tail_slices(raw, truncated);
    if is_agy(&lines) {
        if !truncated || final_window {
            return Some(agy_turn_with_owner(&lines, acts, owner_ctx));
        }
        let has_opener = lines.iter().rev().any(|line| {
            contains(line, b"\"USER_INPUT\"") && load(line).is_some_and(|d| type_is(&d, "USER_INPUT"))
        });
        return has_opener.then(|| agy_turn_with_owner(&lines, acts, owner_ctx));
    }
    let val = claude_turn_with_owner(&lines, acts, owner_ctx);
    if !val.is_null() || !truncated || final_window {
        Some(val)
    } else {
        None
    }
}

/// `saiddone.turn`.
pub(super) fn read_turn(ctx: &LiveFactContext, args: &Value) -> Result<Value, String> {
    let want = "saiddone.turn wants {path, scan_bytes, whole?}";
    let (Some(path_str), Some(scan)) = (args.get("path").and_then(Value::as_str), args.get("scan_bytes").and_then(Value::as_i64)) else {
        return Err(want.into());
    };
    let acts = (args.get("whole") != Some(&Value::Bool(true))).then(|| Acts::of(&ctx.settings));
    let session = ctx.payload.get("session_id").and_then(Value::as_str).filter(|s| !s.is_empty());
    let owner_ctx = Some((ctx.global_dir.as_path(), ctx.settings.as_ref(), session));
    let path = Path::new(path_str);
    let scan_u64 = scan.max(0) as u64;
    if scan_u64 == 0 {
        return Ok(Value::Null);
    }
    let mut tried = 0u64;
    if let Some(warm) = crate::transcript_tail::read_warm_suffix(path, &ctx.settings) {
        let full = warm.as_slice();
        let take = full.len().min(scan_u64 as usize);
        let skip = full.len() - take;
        let raw = &full[skip..];
        let truncated = warm.file_start.saturating_add(skip as u64) > 0;
        let final_window = !truncated || take as u64 >= scan_u64;
        if let Some(val) = eval_turn_window(raw, truncated, acts.as_ref(), final_window, owner_ctx) {
            return Ok(val);
        }
        tried = take as u64;
    }
    for step in [256 << 10, 1 << 20, 4 << 20, scan_u64] {
        let want_bytes = step.min(scan_u64);
        if want_bytes <= tried {
            continue;
        }
        let Ok(tail) = crate::transcript_tail::read_tail(path, want_bytes, &ctx.settings) else {
            return Ok(Value::Null);
        };
        let final_window = !tail.truncated || want_bytes >= scan_u64;
        if let Some(val) = eval_turn_window(tail.as_slice(), tail.truncated, acts.as_ref(), final_window, owner_ctx) {
            return Ok(val);
        }
        tried = want_bytes;
    }
    Ok(Value::Null)
}

/// `saiddone.state`.
pub(super) fn read_state(ctx: &LiveFactContext, args: &Value) -> Result<Value, String> {
    let seat = args.as_str().ok_or("saiddone.state wants one seat name")?;
    if !seat_file_name(seat) { return Err(format!("saiddone.state: a seat name no file can carry: {seat:?}")); }
    Ok(match read_state_doc(&ctx.global_dir, seat).as_deref() {
        Some(Value::Null) | Some(Value::Bool(false)) | None => Value::Object(Map::new()),
        Some(doc) => doc.clone(),
    })
}

/// Where the owner's zone rules are read, the planner's own default (`fleetd-planner/src/settings.rs` `clock.zoneinfo_dir`),
/// which no shipped catalog carries.
const ZONEINFO_DIR: &str = "/usr/share/zoneinfo";

/// The instant `text` names as a clock time in the owner's zone (`clock.zone`, the Pacific the owner reads), or none when
/// it names no clock time. The rule asks this instead of computing a zone offset itself: QuickJS holds no `Date`
/// (crate::quickjs), so a wall clock arithmetic a rule does is a wall clock arithmetic it cannot do.
pub fn read_clock_sentence_due_at(ctx: &LiveFactContext, args: &Value) -> Result<Value, String> {
    let text = args.as_str().ok_or("saiddone.clock_due_at wants the promise's sentence")?;
    let dir = zone_setting(ctx, "clock.zoneinfo_dir", ZONEINFO_DIR);
    let name = super::seat::live_setting(ctx, "clock.zone")
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_else(|| fleetd_infra::settings_read::fleet_default_text("clock.zone"));
    let zone = Zone::load(Path::new(&dir), &name).unwrap_or_else(|_| Zone::utc());
    let now = UtcTimestamp::now().map(|t| t.unix_parts().0).unwrap_or(ctx.now_epoch as i64);
    Ok(clock_due_at_in(&zone, text, now).map_or(Value::Null, |at| Value::from(at as f64)))
}

/// The instant `text` names, read at `now` in `zone`: the next time its clock face comes round. A stated time has one
/// face a day; a bare hour has two ("by 3:30" said at noon is this afternoon). A time that has gone by and is said of
/// `today` ("the count began at 10:59 AM today") reports the past and names no instant.
fn clock_due_at_in(zone: &Zone, text: &str, now: i64) -> Option<i64> {
    let (utc_marked, hours, stated) = named_hour(text)?;
    // A time carrying `Z`/`UTC` names UTC, so the owner's zone is not read for it: the wall is UTC's own. Built only
    // for a marked time, so the everyday path allocates nothing.
    let utc = utc_marked.then(Zone::utc);
    let zone = utc.as_ref().unwrap_or(zone);
    let (y, m, d) = zone.date_at(now);
    let midnight = days_from_civil(y, m, d) * 86_400;
    let at = |seconds: i64| zone.wall_to_utc(midnight + seconds);
    let other_half = (!stated).then(|| hours + 12 * 3600);
    [Some(hours), other_half].into_iter().flatten().map(at).find(|&t| t >= now).or_else(|| {
        let low = text.to_ascii_lowercase();
        let today = low.split(|c: char| !c.is_ascii_alphanumeric() && c != '\'' && c != '’').any(|w| w == "today");
        (!today).then(|| at(86_400 + hours))
    })
}

/// A `clock.*` setting read as owned text: `live_setting` hands back the settings document's own `Value`, so its
/// `&str` borrows a temporary the caller's expression does not live past (E0515). The owned copy is the one that
/// outlives the read.
fn zone_setting(ctx: &LiveFactContext, key: &str, fallback: &str) -> String {
    super::seat::live_setting(ctx, key)
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_else(|| fallback.to_owned())
}

/// The seconds past the midnight of the zone the sentence's own marker names, whether that is one moment a day (an
/// am/pm, a 24-hour hour, a `Z`/`UTC`, noon, midnight) or a bare hour of either half ("by 3:30", "6 o'clock"), or none
/// when it names no clock time.
///
/// A digit run is an hour only when it carries a clock marker — an am/pm, `o'clock`, `:MM`, or a trailing `Z`/`UTC`
/// (`saiddone.time_pattern`'s own spellings) — so a task number ("task/77", "at 11 files"), a version ("1.2") and a
/// span ("in 3 days") read as no time, and the promise is reminded as today rather than at a guess. `noon` and
/// `midnight` are the words themselves. The instant is read in the zone in force at the candidate, as Python's
/// `datetime(..., tzinfo=ZoneInfo(zone)).timestamp()` reads it (`Zone::wall_to_utc`, fold=0).
fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn has_word(hay: &str, needle: &str) -> bool {
    let bytes = hay.as_bytes();
    let mut from = 0;
    while let Some(rel) = hay[from..].find(needle) {
        let start = from + rel;
        let end = start + needle.len();
        let before_ok = start == 0 || !is_word_byte(bytes[start - 1]);
        let after_ok = end == bytes.len() || !is_word_byte(bytes[end]);
        if before_ok && after_ok {
            return true;
        }
        from = start + 1;
    }
    false
}

fn starts_marker(rest: &str, marker: &str) -> bool {
    rest.strip_prefix(marker).is_some_and(|rem| rem.as_bytes().first().is_none_or(|&b| !is_word_byte(b)))
}

fn starts_meridian(rest: &str, letter: &str) -> bool {
    let dotted = format!("{letter}.m.");
    let half_dotted = format!("{letter}.m");
    let plain = format!("{letter}m");
    if rest.starts_with(&dotted) {
        starts_marker(rest, &dotted)
    } else if rest.starts_with(&half_dotted) {
        starts_marker(rest, &half_dotted)
    } else {
        starts_marker(rest, &plain)
    }
}

fn named_hour(text: &str) -> Option<(bool, i64, bool)> {
    let low = text.to_ascii_lowercase();
    if has_word(&low, "noon") {
        return Some((false, 12 * 3600, true));
    }
    if has_word(&low, "midnight") {
        return Some((false, 0, true));
    }
    let bytes = low.as_bytes();
    let mut at = 0;
    while at < bytes.len() {
        if !bytes[at].is_ascii_digit() {
            at += 1;
            continue;
        }
        let end = bytes[at..].iter().position(|b| !b.is_ascii_digit()).map_or(bytes.len(), |n| at + n);
        let iso_t = at >= 2 && bytes[at - 1] == b't' && bytes[at - 2].is_ascii_digit();
        let prev_colon = at > 0 && bytes[at - 1] == b':';
        let prev_word = at > 0 && is_word_byte(bytes[at - 1]);
        if prev_colon || (prev_word && !iso_t) {
            at = end;
            continue;
        }
        let Ok(value) = low[at..end].parse::<i64>() else { at = end; continue };
        // A `:MM` run must immediately follow the hour digits with exactly two minute digits, then LOOK ON for the
        // meridian or zone marker, because those belong to the whole time.
        let mut tail = end;
        let mut minutes: Option<i64> = None;
        if let Some(after_colon) = low[tail..].strip_prefix(':') {
            if let Some(mm) = after_colon.get(..2).filter(|m| m.bytes().all(|b| b.is_ascii_digit())) {
                let third_is_digit = after_colon.as_bytes().get(2).is_some_and(u8::is_ascii_digit);
                if !third_is_digit {
                    if let Ok(parsed) = mm.parse::<i64>() {
                        if value < 24 && parsed < 60 {
                            minutes = Some(parsed);
                            tail += 3;
                            if let Some(after_sec_colon) = low[tail..].strip_prefix(':') {
                                let sec_ok = after_sec_colon
                                    .get(..2)
                                    .filter(|s| s.bytes().all(|b| b.is_ascii_digit()))
                                    .and_then(|s| s.parse::<i64>().ok())
                                    .is_some_and(|s| s < 60);
                                let sec_third = after_sec_colon.as_bytes().get(2).is_some_and(u8::is_ascii_digit);
                                if sec_ok && !sec_third {
                                    tail += 3;
                                }
                            }
                        }
                    }
                }
            }
        }
        if iso_t && minutes.is_none() {
            at = end;
            continue;
        }
        while tail < bytes.len() && (bytes[tail] == b' ' || bytes[tail] == b'\t') {
            tail += 1;
        }
        let rest = &low[tail..];
        let utc = starts_marker(rest, "z") || starts_marker(rest, "utc");
        let is_pm = starts_meridian(rest, "p");
        let is_am = starts_meridian(rest, "a");
        // Under 12 with no leading zero, the digits alone do not say which half of the day. A `Z`/`UTC` marker says
        // it does: that spelling is a 24-hour clock, one moment a day, never "either half" rolled twelve hours on.
        let stated = utc || value >= 12 || low[at..end].starts_with('0');
        if let Some(minutes) = minutes {
            let (hour, stated) = if is_pm && (1..=12).contains(&value) {
                ((value % 12) + 12, true)
            } else if is_am && (1..=12).contains(&value) {
                (value % 12, true)
            } else {
                (value, stated)
            };
            return Some((utc, hour * 3600 + minutes * 60, stated));
        }
        if is_pm && (1..=12).contains(&value) {
            return Some((false, ((value % 12) + 12) * 3600, true));
        }
        if is_am && (1..=12).contains(&value) {
            return Some((false, (value % 12) * 3600, true));
        }
        if starts_marker(rest, "o'clock") && (1..=12).contains(&value) {
            return Some((false, (value % 12) * 3600, false));
        }
        if value < 24 && utc {
            return Some((true, value * 3600, true));
        }
        at = end;
    }
    None
}

/// The seat's state document as it stands, or none when it is absent, unreadable or not JSON. Read through the
/// seat-record cache (gate-2 read rate): a settled file's repeat reads cost one stat, and the settle writer notes
/// its own `replace_atomic` so the next read hits inside the racy window; any other writer's stamp move reads
/// through, failing closed on (dev, ino, len, mtime, ctime).
pub(crate) fn read_state_doc(global_dir: &Path, seat: &str) -> Option<std::sync::Arc<Value>> {
    super::seat::read_json_cached(&seat_path(global_dir, seat)).ok().flatten()
}

fn tail_slices(raw: &[u8], cut: bool) -> Vec<&[u8]> {
    let body = if cut {
        let Some(nl) = raw.iter().position(|&b| b == b'\n') else { return Vec::new() };
        &raw[nl + 1..]
    } else { raw };
    let Some(nl) = body.iter().rposition(|&b| b == b'\n') else { return Vec::new() };
    body[..nl].split(|&b| b == b'\n').collect()
}

// Per thread, not per process: libtest runs fleetd-hooks unit tests in parallel, so a sibling test's
// saiddone.turn reads must not inflate or zero another test's pyjson load count.
#[cfg(test)]
thread_local! {
    static TEST_PYJSON_LOADS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn test_take_pyjson_loads() -> usize {
    TEST_PYJSON_LOADS.with(|c| c.replace(0))
}

/// `promises._load`: one line as a dict, or none.
fn load(raw: &[u8]) -> Option<PyJson> {
    #[cfg(test)]
    TEST_PYJSON_LOADS.with(|c| c.set(c.get() + 1));
    match pyjson::loads(std::str::from_utf8(raw).ok()?)? { d @ PyJson::Object(_) => Some(d), _ => None }
}

fn contains(raw: &[u8], needle: &[u8]) -> bool {
    needle.is_empty() || raw.windows(needle.len()).any(|w| w == needle)
}

fn has_agy_type_bytes(raw: &[u8]) -> bool {
    [b"\"USER_INPUT\"".as_slice(), b"\"SYSTEM_MESSAGE\"", b"\"PLANNER_RESPONSE\"", b"\"GENERIC\""]
        .iter().any(|n| contains(raw, n))
}

/// Python truthiness of a parsed value.
fn type_is(d: &PyJson, want: &str) -> bool { d.get("type").and_then(PyJson::as_str) == Some(want) }

/// A parsed value as the rule receives it; an integer too wide for JSON's number is its digits as a float.
fn to_json(v: &PyJson) -> Value {
    match v {
        PyJson::Null => Value::Null,
        PyJson::Bool(b) => Value::Bool(*b),
        PyJson::Int(d) => d.parse::<i64>().map(Value::from).or_else(|_| d.parse::<u64>().map(Value::from))
            .unwrap_or_else(|_| d.parse::<f64>().ok().and_then(serde_json::Number::from_f64).map_or(Value::Null, Value::Number)),
        PyJson::Float(f) => serde_json::Number::from_f64(*f).map_or(Value::Null, Value::Number),
        PyJson::Str(s) => Value::String(s.clone()),
        PyJson::Array(items) => Value::Array(items.iter().map(to_json).collect()),
        PyJson::Object(pairs) => Value::Object(pairs.iter().map(|(k, v)| (k.clone(), to_json(v))).collect()),
    }
}

fn json(v: Option<&PyJson>) -> Value { v.map_or(Value::Null, to_json) }

/// `acts` joins string values in written order, except Bash, which reads only `command`.
/// `agyPart` replaces remapped calls' inputs with just the named arguments below, coercing even non-strings.
/// Under `acts`, a call that is no act has no input. A `to` is read by name, so it stays whole, and so does an agy
/// argument, which is JSON the rule decodes.
fn pairs(call: &PyJson, agy: bool, acts: Option<&Acts>) -> Value {
    let Some(PyJson::Object(items)) = call.get(if agy { "args" } else { "input" }) else {
        return if agy { Value::Array(Vec::new()) } else { Value::Null };
    };
    let name = call.get("name").and_then(PyJson::as_str).unwrap_or_default();
    Value::Array(items.iter().filter(|(k, v)| match (agy, name) {
        (_, "Bash") => k == "command",
        (true, "run_command") => k == "CommandLine",
        (true, "edit_file" | "write_file") => k == "Path",
        (true, "send_message") => k == "Recipient" || k == "Message",
        (true, "invoke_subagent") => k == "Prompt",
        (true, "post_message") => k == "text",
        _ => matches!(v, PyJson::Str(_)) && acts.is_none_or(|a| a.tools.iter().any(|t| t == name)),
    }).map(|(k, v)| Value::Array(vec![Value::String(k.clone()), match (acts, v) {
        (Some(a), PyJson::Str(s)) if !agy && name != "Bash" && k != "to" => Value::String(act_text(s, a.chars)),
        _ => to_json(v),
    }])).collect())
}

/// A long text as said_done.ts `acts` and `match` read it: the first `chars` characters, to the end of the word they stop
/// in, then every word past them that its TASK or ADDRESSED pattern can match in, each run on a line of its own.
/// Neither pattern can tell this from the whole text. A `task/N` or an `@name` holds no space, so it lies in one word; the
/// handoff spelling is `fab task handoff` with single spaces and the two words after it. The rule joins a call's texts with
/// one space, so the first and last four words stay too: a spelling that runs from one text into the next is still there.
fn act_text(s: &str, chars: usize) -> String {
    let Some((cut, _)) = s.char_indices().nth(chars) else { return s.to_string() };
    let mut words: Vec<(usize, usize)> = Vec::new();
    let mut from = None;
    for (i, c) in s.char_indices() {
        match (is_py_space(c), from) {
            (true, Some(a)) => { words.push((a, i)); from = None; }
            (false, None) => from = Some(i),
            _ => {}
        }
    }
    words.extend(from.map(|a| (a, s.len())));
    let (n, read) = (words.len(), words.partition_point(|w| w.0 < cut));
    let mut keep: Vec<bool> = words.iter().enumerate()
        .map(|(k, &(a, b))| k < read.max(4) || k + 4 >= n || s[a..b].contains('@') || s[a..b].contains("task/")).collect();
    for k in 0..n {
        if s[..words[k].1].ends_with("fab") && s[words[k].1..].starts_with(" task handoff") {
            keep[k..n.min(k + 5)].fill(true);
        }
    }
    let head = read.checked_sub(1).map_or(cut, |k| words[k].1.max(cut));
    let mut out = s[..head].to_string();
    let (mut end, mut last) = (head, read);
    for k in (read..n).filter(|&k| keep[k]) {
        if k == last { out.push_str(&s[end..words[k].0]); } else { out.push('\n'); }
        out.push_str(&s[words[k].0..words[k].1]);
        (end, last) = (words[k].1, k + 1);
    }
    out.push_str(if last == n { &s[end..] } else { "" });
    out
}

/// The words of a result that can name a task, all said_done.ts `acts` looks for in one.
fn task_words(s: &str) -> String {
    s.split(is_py_space).filter(|w| w.contains("task/")).collect::<Vec<_>>().join("\n")
}

/// `str[:n]` over code points.
fn head(s: &str, n: usize) -> String { s.chars().take(n).collect() }

/// `promises._text`: a content's text, the text blocks of a list joined by newlines.
fn content_text(content: Option<&PyJson>) -> String {
    match content {
        Some(PyJson::Str(s)) => s.clone(),
        Some(PyJson::Array(items)) => items.iter()
            .filter(|p| matches!(p, PyJson::Object(_)) && type_is(p, "text"))
            .map(|p| py_str_or_empty(p.get("text"))).collect::<Vec<_>>().join("\n"),
        _ => String::new(),
    }
}

/// `str(value or "")` for the string and empty cases; another kind is spelled as its JSON.
fn py_str_or_empty(v: Option<&PyJson>) -> String {
    match v {
        _ if !truthy(v) => String::new(),
        Some(PyJson::Str(s)) => s.clone(),
        Some(other) => pyjson::dumps(other),
        None => String::new(),
    }
}

/// `promises._opens_turn`: a main-chain user record that is not meta and carries no tool result.
fn opens_turn(d: &PyJson) -> bool {
    if !type_is(d, "user") || truthy(d.get("isSidechain")) || truthy(d.get("isMeta")) { return false; }
    let content = d.get("message").and_then(|m| m.get("content"));
    if let Some(PyJson::Array(items)) = content {
        if items.iter().any(|p| matches!(p, PyJson::Object(_)) && type_is(p, "tool_result")) { return false; }
    }
    truthy(d.get("turnOrigin")) || matches!(content, Some(PyJson::Str(_)))
}

/// `promises._agy`: any record that parses carries one of agy's own record types.
fn is_agy(lines: &[&[u8]]) -> bool {
    lines.iter().any(|raw| contains(raw, b"\"step_index\"") && has_agy_type_bytes(raw)
        && load(raw).is_some_and(|d| AGY_TYPES.iter().any(|t| type_is(&d, t))))
}

/// said_done.ts `agyOpens`: the record opens a turn, given the record before it.
fn agy_opens(d: &PyJson, prev: Option<&PyJson>) -> bool {
    // Its AGY_DELIVERED pattern, `\[Message\]\s+timestamp=`.
    let delivered = |text: &str| text.split("[Message]").skip(1).any(|rest| {
        let at = rest.trim_start_matches(is_py_space);
        at.len() < rest.len() && at.starts_with("timestamp=")
    });
    type_is(d, "USER_INPUT") || type_is(d, "SYSTEM_MESSAGE") && delivered(&py_str_or_empty(d.get("content")))
        && prev.is_none_or(|p| type_is(p, "PLANNER_RESPONSE") && !truthy(p.get("tool_calls")))
}

fn agy_row(d: &PyJson, acts: Option<&Acts>, opens: bool) -> Value {
    let calls: Vec<Value> = match d.get("tool_calls") {
        Some(PyJson::Array(items)) => items.iter().map(|call| match call {
            PyJson::Object(_) => Value::Object(Map::from_iter([
                ("name".into(), json(call.get("name"))), ("id".into(), json(call.get("id"))),
                ("args".into(), pairs(call, true, acts)),
            ])),
            _ => Value::Null,
        }).collect(),
        _ => Vec::new(),
    };
    // Of the records after the opener the rule reads a reply's words and a result's tasks, and of a notice nothing.
    let content = match acts {
        Some(_) if !opens && type_is(d, "GENERIC") => Value::String(task_words(&head(&py_str_or_empty(d.get("content")), RESULT_CHARS))),
        Some(_) if !opens && type_is(d, "SYSTEM_MESSAGE") => Value::Null,
        _ => json(d.get("content")),
    };
    Value::Object(Map::from_iter([
        ("type".into(), json(d.get("type"))), ("content".into(), content),
        ("step_index".into(), json(d.get("step_index"))), ("created_at".into(), json(d.get("created_at"))),
        ("tool_calls".into(), Value::Array(calls)), ("has_tools".into(), Value::Bool(truthy(d.get("tool_calls")))),
    ]))
}

fn agy_user_words(content: &str) -> &str {
    const OPEN: &str = "<USER_REQUEST>";
    const CLOSE: &str = "</USER_REQUEST>";
    match content.find(OPEN) {
        Some(i) => {
            let rest = &content[i + OPEN.len()..];
            match rest.find(CLOSE) {
                Some(j) => rest[..j].trim(),
                None => rest.trim(),
            }
        }
        None => content.trim(),
    }
}

fn agy_opener_is_owner(
    opener: &PyJson,
    global: &Path,
    settings: &BTreeMap<String, Value>,
    session: Option<&str>,
) -> bool {
    if !type_is(opener, "USER_INPUT") {
        return false;
    }
    let raw = py_str_or_empty(opener.get("content"));
    let words = agy_user_words(&raw);
    if words.is_empty()
        || crate::settle::owner_provenance::opens_a_machine_envelope(words)
        || crate::settle::owner_provenance::poster_mark(words)
        || crate::settle::owner_provenance::upkeep_prompt(words, settings)
        || words.starts_with("You are a headless helper")
    {
        return false;
    }
    let at = opener.get("created_at").and_then(PyJson::as_str);
    // Fail closed: `fleet_typed_words` returns `None` when a send ledger did not read or a blind send
    // fell in the window; unproven words are never promoted to owner promises.
    crate::settle::owner_provenance::Ledgers::new(global, settings).fleet_typed_words(words, at, session) == Some(false)
}

/// The agy records the rule reads its turn from: from the newest USER_INPUT on, or all of them when none is there. Under
/// `acts`, from the newest record that opens a turn on, and none when none opens.
#[cfg(test)]
fn agy_turn(lines: &[&[u8]], acts: Option<&Acts>) -> Value {
    agy_turn_with_owner(lines, acts, None)
}

fn agy_turn_with_owner(
    lines: &[&[u8]],
    acts: Option<&Acts>,
    owner_ctx: Option<(&Path, &BTreeMap<String, Value>, Option<&str>)>,
) -> Value {
    let start = lines.iter().enumerate().rev().find_map(|(i, raw)| {
        contains(raw, b"\"USER_INPUT\"").then(|| load(raw)).flatten().filter(|d| type_is(d, "USER_INPUT")).map(|d| (i, d))
    });
    let (mut out, mut prev, mut opened) = (Vec::new(), None, false);
    let mut opener_is_owner = false;
    let mut take = |d: PyJson| {
        let opens_turn = agy_opens(&d, prev.as_ref());
        let opens = acts.is_some() && opens_turn;
        if opens {
            out.clear();
            opened = true;
        }
        if opens_turn {
            opener_is_owner = owner_ctx
                .is_some_and(|(global, settings, session)| agy_opener_is_owner(&d, global, settings, session));
        }
        if opened || acts.is_none() { out.push(agy_row(&d, acts, opens)); }
        prev = Some(d);
    };
    let tail = match start { Some((i, first)) => { take(first); &lines[i + 1..] } None => lines };
    for raw in tail {
        if has_agy_type_bytes(raw) {
            if let Some(d) = load(raw).filter(|d| AGY_TYPES.iter().any(|t| type_is(d, t))) { take(d); }
        }
    }
    let mut obj = Map::from_iter([("agy".into(), Value::Array(out))]);
    if opener_is_owner {
        obj.insert("to_owner".into(), Value::Bool(true));
    }
    Value::Object(obj)
}

/// The newest main-chain Claude Code turn in `lines` (`promises.turn` without its `final`, which the rule reads from
/// the parts).
#[cfg(test)]
fn claude_turn(lines: &[&[u8]], acts: Option<&Acts>) -> Value {
    claude_turn_with_owner(lines, acts, None)
}

fn claude_turn_with_owner(
    lines: &[&[u8]],
    acts: Option<&Acts>,
    owner_ctx: Option<(&Path, &BTreeMap<String, Value>, Option<&str>)>,
) -> Value {
    // Non-opener lines parsed during the backward opener scan (e.g. huge `tool_result` records carrying `"type":"user"`),
    // kept in descending index order so the forward turn walk reuses them instead of double-parsing.
    let (mut parsed_suffix, mut start) = (Vec::<(usize, Option<PyJson>)>::new(), None);
    for (i, raw) in lines.iter().enumerate().rev() {
        if !contains(raw, b"\"user\"") { continue; }
        let Some(d) = load(raw) else { parsed_suffix.push((i, None)); continue; };
        if opens_turn(&d) { start = Some((i, d)); break; }
        let keep = !truthy(d.get("isSidechain")) && (type_is(&d, "assistant") || type_is(&d, "user"));
        parsed_suffix.push((i, keep.then_some(d)));
    }
    let Some((i, opener)) = start else { return Value::Null };
    let (mut parts, mut results) = (Vec::new(), Map::new());
    let mut text_start = 0;
    for (idx, raw) in lines.iter().enumerate().skip(i + 1) {
        let d = if parsed_suffix.last().is_some_and(|(k, _)| *k == idx) {
            let Some(cached) = parsed_suffix.pop().and_then(|(_, d)| d) else { continue };
            cached
        } else {
            if !contains(raw, b"\"assistant\"") && !contains(raw, b"\"tool_result\"") { continue; }
            let Some(d) = load(raw) else { continue };
            if truthy(d.get("isSidechain")) || !(type_is(&d, "assistant") || type_is(&d, "user")) { continue; }
            d
        };
        let Some(PyJson::Array(content)) = d.get("message").and_then(|m| m.get("content")) else { continue };
        if type_is(&d, "assistant") {
            for p in content {
                if type_is(p, "text") {
                    parts.push(Value::Object(Map::from_iter([
                        ("type".into(), "text".into()), ("text".into(), json(p.get("text"))),
                    ])));
                } else if type_is(p, "tool_use") {
                    // Preserve text positions, but `finalOf` ignores everything before this call.
                    for part in &mut parts[text_start..] {
                        if let Value::Object(fields) = part { fields.remove("text"); }
                    }
                    parts.push(Value::Object(Map::from_iter([
                        ("type".into(), "tool_use".into()), ("id".into(), json(p.get("id"))),
                        ("name".into(), json(p.get("name"))), ("input".into(), pairs(p, false, acts)),
                    ])));
                    text_start = parts.len();
                }
            }
            continue;
        }
        for p in content {
            if !(matches!(p, PyJson::Object(_)) && type_is(p, "tool_result") && truthy(p.get("tool_use_id"))) { continue; }
            let Some(id) = p.get("tool_use_id").and_then(PyJson::as_str) else { continue };
            let result = head(&content_text(p.get("content")), RESULT_CHARS);
            results.insert(id.to_string(), Value::String(if acts.is_some() { task_words(&result) } else { result }));
        }
    }
    let prompt_id = if truthy(opener.get("promptId")) { opener.get("promptId") } else { opener.get("uuid") };
    let prompt = content_text(opener.get("message").and_then(|m| m.get("content")));
    let to_owner = owner_ctx.is_some_and(|(global, settings, _)| {
        let ledgers = crate::settle::owner_provenance::Ledgers::new(global, settings);
        if matches!(to_json(&opener), Value::Object(obj) if ledgers.is_proven_owner(&obj)) {
            return true;
        }
        let opener_session = opener.get("sessionId").and_then(PyJson::as_str);
        lines.iter().skip(i + 1).any(|raw| {
            contains(raw, b"\"queued_command\"")
                && matches!(
                    load(raw).map(|d| to_json(&d)),
                    Some(Value::Object(obj))
                        if opener_session.is_none_or(|s| obj.get("sessionId").and_then(Value::as_str) == Some(s))
                            && ledgers.delivered_owner(&obj).is_some()
                )
        })
    });
    let mut obj = Map::from_iter([
        ("prompt_id".into(), json(prompt_id)), ("prompt".into(), Value::String(prompt)),
        ("parts".into(), Value::Array(parts)), ("results".into(), Value::Object(results)),
    ]);
    if to_owner {
        obj.insert("to_owner".into(), Value::Bool(true));
    }
    Value::Object(obj)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines<'a>(rows: &[&'a str]) -> Vec<&'a [u8]> {
        rows.iter().map(|r| r.as_bytes()).collect()
    }

    /// This thread's read bytes, for the read-rate assertions (the seat record cache's own test reads the same counter).
    fn rchar() -> u64 {
        fleetd_infra::proc::thread_read_bytes().unwrap_or(0)
    }

    // danger: stuck: read_state_doc re-reads the seat's whole said-done state file on every Stop (fact eval and the
    // settle write's py_eq) instead of hitting the record cache — the gate-2 read-rate regression this lane cures.
    #[test]
    fn repeat_state_doc_reads_hit_the_record_cache() {
        let root = std::env::temp_dir().join(format!("saiddone-state-rchar-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let seat = "seat-cache-probe";
        let path = seat_path(&root, seat);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        // Pad the doc so an uncached loop is unmistakable against the cache-hit bound.
        let doc = serde_json::json!({"pad": "x".repeat(64 * 1024), "promises": {"p1": {"state": "open"}}});
        std::fs::write(&path, serde_json::to_vec(&doc).unwrap()).unwrap();
        // The file has settled past the racy window, so its stamp is trusted for caching.
        let _clk = fleetd_infra::time::advance_test_clock(std::time::Duration::from_secs(3));
        assert!(read_state_doc(&root, seat).is_some(), "first read");
        let start = rchar();
        for _ in 0..25 {
            let doc = read_state_doc(&root, seat).expect("state doc");
            assert_eq!(doc["promises"]["p1"]["state"], "open");
        }
        let delta = rchar().saturating_sub(start);
        let _ = std::fs::remove_dir_all(&root);
        assert!(delta < 16 * 1024, "25 repeat read_state_doc calls read {delta} B (expected < 16 KiB; uncached reads 64 KiB each)");
    }

    // danger: lost-data: a stale cache hit would answer the settle write's py_eq with an old doc and skip a needed
    // state write, or serve an old document to saiddone.state — the fail-closed arms are what this test pins.
    #[test]
    fn a_written_state_is_served_from_cache_and_a_rewrite_moves_it() {
        let root = std::env::temp_dir().join(format!("saiddone-state-write-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let seat = "seat-write-probe";
        let effect = |state: Value| crate::effects::ValidatedEffect {
            op: crate::settle::saiddone::RECORD.into(),
            args: Map::from_iter([
                ("seat".into(), Value::String(seat.into())),
                ("rows".into(), Value::Array(Vec::new())),
                ("state".into(), state),
            ]),
        };
        let pad = "y".repeat(32 * 1024);
        crate::settle::saiddone::record_under(&root, &effect(serde_json::json!({"pad": pad, "promises": {"p1": {"state": "open"}}})), 4 << 20);
        // No settle wait: the writer noted the doc, so reads hit at once inside the racy window.
        let start = rchar();
        for _ in 0..10 {
            let doc = read_state_doc(&root, seat).expect("state doc");
            assert_eq!(doc["promises"]["p1"]["state"], "open");
        }
        let delta = rchar().saturating_sub(start);
        assert!(delta < 16 * 1024, "10 reads after the write read {delta} B (expected < 16 KiB; uncached reads 32 KiB each)");
        // An identical record leaves the file alone (py_eq over the cached doc still answers equal).
        use std::os::unix::fs::MetadataExt as _;
        let ino_before = std::fs::metadata(seat_path(&root, seat)).unwrap().ino();
        crate::settle::saiddone::record_under(&root, &effect(serde_json::json!({"pad": pad, "promises": {"p1": {"state": "open"}}})), 4 << 20);
        assert_eq!(std::fs::metadata(seat_path(&root, seat)).unwrap().ino(), ino_before, "an unchanged state is not rewritten");
        // A changed state writes through and the cache follows the new stamp.
        crate::settle::saiddone::record_under(&root, &effect(serde_json::json!({"promises": {"p1": {"state": "done"}}})), 4 << 20);
        let doc = read_state_doc(&root, seat).expect("state doc");
        assert_eq!(doc["promises"]["p1"]["state"], "done");
        // A foreign write fails closed: the next read sees the new bytes, not the cached doc.
        std::fs::write(seat_path(&root, seat), br#"{"promises":{"p1":{"state":"foreign"}}}"#).unwrap();
        let doc = read_state_doc(&root, seat).expect("state doc");
        assert_eq!(doc["promises"]["p1"]["state"], "foreign");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_claude_turn_is_the_main_chain_with_its_inputs_as_written() {
        let t = claude_turn(&lines(&[
            r#"{"type":"user","promptId":"p0","message":{"content":"old"}}"#,
            r#"{"type":"user","promptId":"p1","message":{"content":"do the thing"}}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"on it"},{"type":"tool_use","id":"t1","name":"Edit","input":{"zeta":"z","alpha":"a"}}]}}"#,
            r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"t1","content":[{"type":"text","text":"done task/7"}]}]}}"#,
            r#"{"type":"user","isSidechain":true,"message":{"content":"a subagent's prompt"}}"#,
            r#"{"type":"assistant","isSidechain":true,"message":{"content":[{"type":"text","text":"side"}]}}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"I'll land it."}]}}"#,
        ]), None);
        assert_eq!(t["prompt_id"], "p1");
        assert_eq!(t["prompt"], "do the thing");
        let parts = t["parts"].as_array().unwrap();
        assert_eq!(parts.len(), 3, "the sidechain's text is not the turn's");
        let keys: Vec<&str> = parts[1]["input"].as_array().unwrap().iter().map(|p| p[0].as_str().unwrap()).collect();
        assert_eq!(keys, ["zeta", "alpha"], "the input's keys in the order written");
        assert_eq!(t["results"]["t1"], "done task/7");
    }

    #[test]
    fn turn_projection_keeps_every_call_and_only_the_final_text_suffix() {
        let pad = "x".repeat(256 * 1024);
        // PyJson::obj preserves the transcript's deliberately nonalphabetical argument order.
        let text = |s: &str| PyJson::obj([("type", PyJson::str("text")), ("text", PyJson::str(s))]);
        let call = |name: &str, input| PyJson::obj([
            ("type", PyJson::str("tool_use")), ("id", PyJson::str("x")), ("name", PyJson::str(name)), ("input", input),
        ]);
        let content = PyJson::Array(vec![
            text(&pad),
            call("Bash", PyJson::obj([("description", PyJson::str(&pad)), ("command", PyJson::str("print task/4"))])),
            text("between"),
            call("SendMessage", PyJson::obj([
                ("z", PyJson::str("first")), ("data", PyJson::Array(vec![PyJson::obj([("k", PyJson::str(&pad))])])),
                ("to", PyJson::str("peer")), ("a", PyJson::str("last")),
            ])),
            text("  final "), PyJson::obj([("type", PyJson::str("thinking")), ("text", PyJson::Str(pad))]),
        ]);
        let assistant = pyjson::dumps(&PyJson::obj([
            ("type", PyJson::str("assistant")), ("message", PyJson::obj([("content", content)])),
        ]));
        let rows = [
            r#"{"type":"user","uuid":"turn-1","message":{"content":"prompt"}}"#,
            &assistant,
            r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"x","content":"task/4"},{"type":"tool_result","tool_use_id":"other","content":"figures"}]}}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":""},{"type":"text","text":"second"}]}}"#,
        ];
        let turn = claude_turn(&lines(&rows), None);
        let bytes = serde_json::to_vec(&turn).unwrap().len();
        eprintln!("turn projection: input={} fact={bytes} bytes", rows.iter().map(|r| r.len() + 1).sum::<usize>());
        assert!(bytes < 1024, "unused inputs reached the rule VM: {bytes} bytes");
        assert_eq!(turn["prompt_id"], "turn-1");
        assert_eq!(turn["prompt"], "prompt");
        assert_eq!(turn["results"], serde_json::json!({"x":"task/4", "other":"figures"}));
        let parts = turn["parts"].as_array().unwrap();
        let calls: Vec<_> = parts.iter().filter(|p| p["type"] == "tool_use").collect();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0]["name"], "Bash");
        assert_eq!(calls[0]["id"], "x");
        assert_eq!(calls[0]["input"], serde_json::json!([["command", "print task/4"]]));
        assert_eq!(calls[1]["name"], "SendMessage");
        assert_eq!(calls[1]["id"], "x");
        assert_eq!(calls[1]["input"], serde_json::json!([["z", "first"], ["to", "peer"], ["a", "last"]]));
        let last = parts.iter().rposition(|p| p["type"] == "tool_use").unwrap();
        let suffix: Vec<_> = parts[last + 1..].iter().filter(|p| p["type"] == "text").map(|p| &p["text"]).collect();
        assert_eq!(suffix, ["  final ", "", "second"]);
    }

    #[test]
    fn turn_projection_does_not_clip_consumed_fields_or_coerce_them_in_rust() {
        let long = "detail ".repeat(2000) + "task/42";
        let assistant = serde_json::json!({"type":"assistant", "message":{"content":[
            {"type":"tool_use", "name":"Bash", "input":{"command":long}},
            {"type":"tool_use", "name":"Bash", "input":{"command":["task/43"]}},
            {"type":"tool_use", "name":"Write", "input":{"content":long}},
            {"type":"tool_use", "name":"Edit", "input":{"new_string":long}},
            {"type":"text", "text":long}
        ]}}).to_string();
        let turn = claude_turn(&lines(&[r#"{"type":"user","message":{"content":"prompt"}}"#, &assistant]), None);
        let parts = &turn["parts"];
        assert_eq!(parts[0]["input"][0][1], long);
        assert_eq!(parts[1]["input"][0][1], serde_json::json!(["task/43"]));
        assert_eq!(parts[2]["input"][0][1], long);
        assert_eq!(parts[3]["input"][0][1], long);
        assert_eq!(parts[4]["text"], long);
    }

    #[test]
    fn a_cut_act_text_keeps_its_head_and_every_word_that_can_name_a_task_or_a_seat() {
        let gap = "plain words here ".repeat(20);
        for (text, want) in [
            // The head runs to the end of the word it stops in, and the last four words stay.
            (format!("one twothree {gap}a b c d"), "one twothree plain words\na b c d".to_string()),
            (format!("one two {gap}(task/42), {gap}<@far-seat>: {gap}a b c d"), "one two plain words\n(task/42),\n<@far-seat>:\na b c d".into()),
            (format!("one two {gap}x;fab task handoff  9\n\tfar-seat {gap}a b c d"),
                "one two plain words\nx;fab task handoff  9\n\tfar-seat\na b c d".into()),
            // Two spaces are not the handoff spelling.
            (format!("one two {gap}fab  task handoff 9 far {gap}a b c d"), "one two plain words\na b c d".into()),
            (format!("one two {gap}a b c fab task handoff 9 "), "one two plain words\nfab task handoff 9 ".into()),
            ("one two".into(), "one two".into()),
            (" ".repeat(20), " ".repeat(20)),
        ] {
            assert_eq!(act_text(&text, 8), want, "{text:?}");
        }
        let face = "\u{1F600}".repeat(4);
        assert_eq!(act_text(&format!("{face} b c d e x f g h i"), 12), format!("{face} b c d e\nf g h i"), "characters, not bytes");
    }

    #[test]
    fn turn_projection_keeps_only_named_arguments_for_remapped_agy_calls() {
        let pad = "x".repeat(200_000);
        let planner = serde_json::json!({"type":"PLANNER_RESPONSE","step_index":1,"tool_calls":[
            {"name":"edit_file", "args":{"Path":"one", "NewText":pad}},
            {"name":"write_file", "args":{"Path":"two", "Content":pad}},
            {"name":"send_message", "args":{"Message":"note", "Recipient":"peer", "extra":pad}},
            {"name":"invoke_subagent", "args":{"Prompt":"request", "extra":pad}},
            {"name":"post_message", "args":{"text":"body", "extra":pad}}
        ]}).to_string();
        let rows = [r#"{"type":"USER_INPUT","step_index":0,"content":"prompt"}"#, &planner];
        let turn = agy_turn(&lines(&rows), None);
        let bytes = serde_json::to_vec(&turn).unwrap().len();
        eprintln!("agy projection: input={} fact={bytes} bytes", rows.iter().map(|r| r.len() + 1).sum::<usize>());
        assert!(bytes < 1024, "unused agy bodies reached the rule VM: {bytes} bytes");
        let calls = turn["agy"][1]["tool_calls"].as_array().unwrap();
        assert_eq!(calls.len(), 5);
        assert_eq!(calls[0]["args"], serde_json::json!([["Path", "one"]]));
        assert_eq!(calls[1]["args"], serde_json::json!([["Path", "two"]]));
        assert_eq!(calls[2]["args"], serde_json::json!([["Message", "note"], ["Recipient", "peer"]]));
        assert_eq!(calls[3]["args"], serde_json::json!([["Prompt", "request"]]));
        assert_eq!(calls[4]["args"], serde_json::json!([["text", "body"]]));
    }

    #[test]
    fn turn_projection_preserves_agy_rows_call_positions_and_coerced_arguments() {
        let content = "evidence".repeat(1000);
        let result = serde_json::json!({"step_index":3, "type":"GENERIC", "content":content}).to_string();
        let turn = agy_turn(&lines(&[
            r#"{"type":"USER_INPUT","step_index":0,"content":"prompt"}"#,
            r#"{"type":"SYSTEM_MESSAGE","step_index":1,"content":"notice"}"#,
            r#"{"type":"PLANNER_RESPONSE","step_index":2,"content":"None","tool_calls":[null,{"name":"run_command","args":{"CommandLine":"\"print task/4\"","other":"ignored"}},{"name":"send_message","id":"y","args":{"Recipient":"peer","Message":{"task":4}}},{"name":"custom","args":{"z":"first","nested":[1],"a":"last"}}]}"#,
            &result,
            r#"{"type":"PLANNER_RESPONSE","step_index":4,"content":"final"}"#,
        ]), None);
        let rows = turn["agy"].as_array().unwrap();
        assert_eq!(rows.len(), 5);
        assert_eq!(rows[0]["step_index"], 0);
        assert_eq!(rows[0]["content"], "prompt");
        assert_eq!(rows[1]["content"], "notice");
        assert_eq!(rows[2]["step_index"], 2);
        assert_eq!(rows[2]["has_tools"], true);
        let calls = rows[2]["tool_calls"].as_array().unwrap();
        assert_eq!(calls.len(), 4);
        assert_eq!(calls[0], Value::Null);
        assert_eq!(calls[1]["args"], serde_json::json!([["CommandLine", "\"print task/4\""]]));
        assert_eq!(calls[2]["id"], "y");
        assert_eq!(calls[2]["args"], serde_json::json!([["Recipient", "peer"], ["Message", {"task":4}]]));
        assert_eq!(calls[3]["args"], serde_json::json!([["z", "first"], ["a", "last"]]));
        assert_eq!(rows[3]["content"], content);
        assert_eq!(rows[4]["content"], "final");
        assert_eq!(rows[4]["has_tools"], false);
    }

    #[test]
    fn a_tool_result_record_does_not_open_a_turn_and_no_opener_is_null() {
        let t = claude_turn(&lines(&[
            r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"x","content":"r"}]}}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"hi"}]}}"#,
        ]), None);
        assert_eq!(t, Value::Null);
    }

    #[test]
    fn an_agy_transcript_is_answered_from_its_newest_user_input() {
        let l = lines(&[
            r#"{"step_index":1,"type":"USER_INPUT","content":"first"}"#,
            r#"{"step_index":2,"type":"PLANNER_RESPONSE","content":"None","tool_calls":[{"name":"run_command","args":{"CommandLine":"\"ls\""}}]}"#,
            r#"{"step_index":3,"type":"USER_INPUT","content":"<USER_REQUEST>second</USER_REQUEST>"}"#,
            r#"{"step_index":4,"type":"CHECKPOINT"}"#,
        ]);
        assert!(is_agy(&l));
        let rows = agy_turn(&l, None)["agy"].as_array().unwrap().clone();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["step_index"], 3);
    }

    #[test]
    fn a_clock_time_with_minutes_keeps_its_meridian() {
        let h = 3600;
        let read = |t: &str| named_hour(t);
        for (text, want, stated) in [
            ("first at 4:30 PM", 16 * h + 30 * 60, true),
            ("at 12:30 AM", 30 * 60, true),
            ("at 12:30 PM", 12 * h + 30 * 60, true),
            ("readings at 11:15 pm", 23 * h + 15 * 60, true),
            // No meridian: a bare hour under 12 is either half of the day; 12 and past, or a leading zero, is one.
            ("at 4:30", 4 * h + 30 * 60, false),
            ("at 04:30", 4 * h + 30 * 60, true),
            ("at 14:30", 14 * h + 30 * 60, true),
            ("at 12:30", 12 * h + 30 * 60, true),
            ("at 6 PM", 18 * h, true),
            ("at 9 am", 9 * h, true),
            ("tonight's 6 o'clock", 6 * h, false),
            ("by noon", 12 * h, true),
        ] {
            assert_eq!(read(text), Some((false, want, stated)), "{text:?} read as {:?}", named_hour(text));
        }
        for (text, marked, secs) in [
            ("Flash builds it, GLM reviews it, I land it, and I look for it at 19:30Z.", true, 19 * h + 30 * 60),
            ("clockdag is live since 17:37 UTC", true, 17 * h + 37 * 60),
            ("at 4:30Z", true, 4 * h + 30 * 60),
            ("the last land since 06:36Z", true, 6 * h + 36 * 60),
            ("I look for it at 19:30Z.", true, 19 * h + 30 * 60),
            ("I'll fix it at 15:00 UTC.", true, 15 * h),
        ] {
            assert_eq!(read(text), Some((marked, secs, true)), "{text:?} read as {:?}", named_hour(text));
        }
        // A digit run carrying no clock marker is no time at all, so the promise is reminded as today.
        for text in [
            "task/77",
            "at 11 files",
            "in 3 days",
            "version 1.2",
            "I'll check it this afternoon",
            "I'll check 3 among the PRs tomorrow",
            "I'll check 5 zero-copy paths tomorrow",
            "I'll restart 4 pm2 workers tonight",
            "I'll fix 100 among them today",
            "I'll finish at 15 pm",
            "I'll check 0 am",
            "step 3. am I ready? tomorrow",
            "commit sha2am and utf8z tomorrow",
            "ratio 1:234 tomorrow",
            "99:05Z",
        ] {
            assert_eq!(named_hour(text), None, "{text:?} must read as no time");
        }
        assert_eq!(read("I'll check it at 4 PM this afternoon"), Some((false, 16 * h, true)));
        assert_eq!(read("I'll check 12:30 zero-cost paths"), Some((false, 12 * h + 30 * 60, true)));
        assert_eq!(read("at 2026-12-27T19:30:45Z"), Some((true, 19 * h + 30 * 60, true)));
    }

    #[test]
    fn a_time_read_out_of_a_sentence_is_the_next_one_its_clock_shows() {
        let zone = Zone::load(Path::new("/usr/share/zoneinfo"), "America/Los_Angeles").unwrap();
        let wall = |day: i64, h: i64, m: i64| zone.wall_to_utc((days_from_civil(2026, 12, 25) + day) * 86_400 + h * 3600 + m * 60);
        let utc = Zone::utc();
        let uwall = |day: i64, h: i64, m: i64| utc.wall_to_utc((days_from_civil(2026, 12, 25) + day) * 86_400 + h * 3600 + m * 60);
        let noon = wall(0, 12, 6);
        for (now, text, want) in [
            (noon, "I'll have two concrete ideas by 3:30.", Some(wall(0, 15, 30))),
            (wall(0, 13, 28), "I've asked for it to be running by 2:00", Some(wall(0, 14, 0))),
            (wall(0, 9, 0), "ideas by 3:30", Some(wall(0, 15, 30))),
            (wall(0, 2, 0), "ideas by 3:30", Some(wall(0, 3, 30))),
            (wall(0, 16, 0), "ideas by 3:30", Some(wall(1, 3, 30))),
            (wall(0, 22, 0), "I will check it at 9 AM.", Some(wall(1, 9, 0))),
            // Read in Pacific this answered wall(1, 15, 0): eight hours late.
            (wall(0, 16, 0), "I'll fix it at 15:00Z.", Some(uwall(1, 15, 0))),
            (wall(0, 9, 0), "I look for it at 8:00Z.", Some(uwall(1, 8, 0))),
            (wall(0, 17, 53), "The page count only began at 10:59 AM today, so I'll decide on 12-31.", None),
            (wall(0, 8, 0), "I'll post today's count at 9 AM.", Some(wall(0, 9, 0))),
        ] {
            assert_eq!(clock_due_at_in(&zone, text, now), want, "{text:?} said at {now}");
        }
    }

    #[test]
    fn a_seat_no_state_file_can_carry_is_refused() {
        for seat in ["", ".", "..", "a/b", "a\0b"] {
            assert!(!seat_file_name(seat), "{seat:?} is refused");
        }
        assert!(seat_file_name("sd-seat"));
    }
}
