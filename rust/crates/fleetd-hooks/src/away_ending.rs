//! Reads:
//! - `away.ending_mode`, `away.ending_enforced`, `away.ending_max_chars`, `away.turn_marker`
//! - `away.ending_headline_format`, `away.ending_headline_legend`
//! - `away.ending_refuses_idle_act`

use std::cell::OnceCell;
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::OnceLock;

use fleetd_infra::ownerwords;
use fleetd_infra::regex::{python as compile_python_regex, Regex};
use fleetd_infra::time::Zone;
use fleetd_seats::identity::{self, SettingRead, Settings as IdentitySettings};
use serde_json::Value;

use crate::settle::owner_provenance::{StopTurn, StopTurnProvenance};
use crate::Object;

type Settings = BTreeMap<String, Value>;

const ACL_MEANING: &str = "ACL = your alignment confidence 0-100, lowered by what you still do not know, raised by work that traces to the owner's goal";
const CHANGE_SLOT: &str = "<change>";
const DAY_MINUTES: i64 = 24 * 60;

struct MapRef<'a>(&'a Settings);

impl IdentitySettings for MapRef<'_> {
    fn read(&self, key: &str) -> SettingRead {
        self.0.get(key).cloned().map_or(SettingRead::Absent, SettingRead::Value)
    }
}

fn setting<'a>(settings: &'a Settings, key: &str) -> Option<&'a Value> {
    settings.get(key).or_else(|| crate::facts::catalog_default(key))
}

fn setting_str(settings: &Settings, key: &str) -> String {
    setting(settings, key)
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| fleetd_infra::settings_read::fleet_default_text(key))
}

fn setting_bool(settings: &Settings, key: &str) -> bool {
    setting(settings, key)
        .and_then(Value::as_bool)
        .unwrap_or_else(|| fleetd_infra::settings_read::fleet_default_bool(key))
}

fn setting_i64(settings: &Settings, key: &str) -> i64 {
    setting(settings, key)
        .and_then(|v| v.as_i64().or_else(|| v.as_f64().filter(|f| f.is_finite()).map(|f| f as i64)))
        .unwrap_or_else(|| fleetd_infra::settings_read::fleet_default_i64(key))
}

pub(crate) fn ending_mode(settings: &Settings) -> String {
    let raw = setting_str(settings, "away.ending_mode");
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return "off".to_string();
    }
    if trimmed == "dots" {
        return "marker".to_string();
    }
    trimmed.to_string()
}

pub(crate) fn turn_marker(_settings: &Settings) -> String {
    ".".to_string()
}

const ENDING_TZ: &str = "America/Los_Angeles";
const QUIET_AFTER_H: f64 = 12.0;

pub(crate) fn ending_tz(_settings: &Settings) -> String {
    ENDING_TZ.to_string()
}

pub(crate) fn ending_max_chars(settings: &Settings) -> usize {
    setting_i64(settings, "away.ending_max_chars").max(1) as usize
}

pub(crate) const HEADLESS_ENTRYPOINTS: &[&str] = &["sdk-cli", "sdk-ts", "sdk-py"];
const ENDING_CUSTOM_PATTERN: &str = ".+";
const ENDING_TIME_PATTERN: &str = r"\d{1,2}:\d{2}(am|pm)";
const ENDING_JOURNAL_PATTERN: &str = r"(\d{1,2}:\d{2}(am|pm)/)?\d+ // .+ / ACL\d{1,3}";
const ENDING_CLOCK_SKEW_MINUTES: i64 = 3;

pub(crate) fn is_headless_entrypoint(entry: &str) -> bool {
    !entry.is_empty() && HEADLESS_ENTRYPOINTS.contains(&entry)
}

pub(crate) fn ending_pattern(settings: &Settings) -> String {
    match ending_mode(settings).as_str() {
        "custom" => ENDING_CUSTOM_PATTERN.to_string(),
        "time" => ENDING_TIME_PATTERN.to_string(),
        _ => ENDING_JOURNAL_PATTERN.to_string(),
    }
}

pub(crate) fn is_face_mode(mode: &str) -> bool {
    matches!(mode, "journal" | "headline" | "custom")
}

pub(crate) fn owner_door(_settings: &Settings, environ: &BTreeMap<String, String>) -> bool {
    let entry = environ.get("CLAUDE_CODE_ENTRYPOINT").map(|s| s.trim()).unwrap_or("");
    !is_headless_entrypoint(entry)
}

fn fold_ws(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn clock_slot_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| compile_python_regex(r"\A\s*<h{1,2}:mm").expect("clock_slot regex"))
}

fn clock_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| compile_python_regex(r"(?i)\A\s*(\d{1,2}):(\d{2})(?:\s?([ap])\.?m\b\.?)?").expect("clock regex"))
}

fn slot_clock_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| compile_python_regex(r"<h{1,2}:mma?>").expect("slot clock regex"))
}

fn slot_score_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| compile_python_regex(r"N\(P\)").expect("slot score regex"))
}

fn slot_any_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| compile_python_regex(r"<[^>]*>").expect("slot any regex"))
}

fn sample_part(part: &str) -> String {
    let s1 = slot_clock_re().replace_all(part, "12:00");
    let s2 = slot_score_re().replace_all(&s1, "00(00)");
    slot_any_re().replace_all(&s2, "00").into_owned()
}

fn format_parts(settings: &Settings) -> Option<(String, String)> {
    if ending_mode(settings) != "headline" {
        return None;
    }
    let shape = fold_ws(&setting_str(settings, "away.ending_headline_format"));
    let (pre, post) = shape.split_once(CHANGE_SLOT)?;
    Some((pre.to_string(), post.to_string()))
}

pub(crate) fn change_budget(settings: &Settings) -> Option<usize> {
    let (pre, post) = format_parts(settings)?;
    let fixed = sample_part(&pre).chars().count() + sample_part(&post).chars().count();
    Some(ending_max_chars(settings).saturating_sub(fixed))
}

fn change_len(settings: &Settings, body: &str) -> Option<usize> {
    let (pre_raw, post_raw) = format_parts(settings)?;
    let pre: String = pre_raw
        .chars()
        .rev()
        .take_while(|c| !c.is_alphanumeric() && *c != '_' && *c != '<' && *c != '>')
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    let post: String = post_raw
        .chars()
        .take_while(|c| !c.is_alphanumeric() && *c != '_' && *c != '<' && *c != '>')
        .collect();
    if pre.trim().is_empty() || post.trim().is_empty() {
        return None;
    }
    let start = body.find(&pre)? + pre.len();
    let end = body[start..].find(&post)?;
    Some(body[start..start + end].chars().count())
}

fn glossary(settings: &Settings) -> String {
    match ending_mode(settings).as_str() {
        "off" => String::new(),
        "journal" => format!("{ACL_MEANING}; N = turns since the owner's last message"),
        "marker" => format!("{} alone means nothing changed", turn_marker(settings)),
        "count" => "the bare integer is the count of turns since the owner's last message".to_string(),
        "time" => "the line is the owner-local time, never guessed".to_string(),
        "custom" => "the line matches the configured ending regex".to_string(),
        _ => "the line is ONE headline of what changed".to_string(),
    }
}

pub(crate) fn ending_directive(settings: &Settings, face: Option<&str>) -> String {
    let mode = ending_mode(settings);
    let mut text = match mode.as_str() {
        "off" => "choose the final response format appropriate to the task".to_string(),
        "marker" => {
            let m = turn_marker(settings);
            format!("whole text is {m} alone (prose then {m} fails); what matters (a changed [slug]) goes to your lead or room as a row; a word of the owner's in the turn is answered in full")
        }
        "count" => "final text exactly the integer count of turns since the owner's last message, no prose".to_string(),
        "custom" => format!(
            "end with ONE line matching the regex {}, at most {} chars",
            ending_pattern(settings),
            ending_max_chars(settings)
        ),
        "time" => format!(
            "final text exactly the owner-local time `<h:mma>` from `TZ={} date +%-I:%M%P` run now, no prose",
            ending_tz(settings)
        ),
        "journal" => format!(
            "end with exactly ONE journal line `<N> // <what changed, at most 10 words> / ACL<n>`: {}; no text between tools; nothing changed still gets the line (what changed = no change or the wait reason); all real work and detail go via fleet chat/tasks, no paragraphs",
            glossary(settings)
        ),
        _ => {
            let mut directive = format!(
                "end with ONE headline line of what changed, at most {} chars, no second line; no text between tools; name an open directive [slug] only when its state changed since the last headline, else {} alone stands; never repeat or remind of an already-open owner card or ask (its card on his page is enough)",
                ending_max_chars(settings),
                turn_marker(settings)
            );
            if mode == "headline" {
                let shape = fold_ws(&setting_str(settings, "away.ending_headline_format"));
                if !shape.is_empty() {
                    directive.push_str("; headline format: ");
                    directive.push_str(&shape);
                }
                let legend = fold_ws(&setting_str(settings, "away.ending_headline_legend"));
                if !legend.is_empty() {
                    directive.push_str("; ");
                    directive.push_str(&legend);
                }
                if shape.contains("ACL") && !legend.contains("ACL =") {
                    directive.push_str("; ");
                    directive.push_str(ACL_MEANING);
                }
                if clock_slot_re().is_match(&shape) {
                    directive.push_str(&format!(
                        "; its time is what `TZ={} date +%-I:%M%P` prints in the same turn, never guessed",
                        ending_tz(settings)
                    ));
                }
            }
            directive
        }
    };
    if let Some(f) = face.filter(|s| !s.is_empty()) {
        if is_face_mode(&mode) {
            text.push_str(&format!(" The line ends with your face {f}."));
        }
    }
    text
}

/// The settings of a passive turn of a seat that is [`owner_quiet`]: the marker mode (`dots`) applies to it, whatever
/// mode is configured.
pub(crate) fn as_marker(settings: &Settings) -> Settings {
    let mut quiet = settings.clone();
    quiet.insert("away.ending_mode".into(), Value::from("marker"));
    quiet
}

/// Whether he has been silent to this seat for `QUIET_AFTER_H` (12) hours: the owner record holds no row newer than that
/// which proves him ([`ownerwords::attributed`]) and is this session's or a console message sent to this seat. Words another
/// seat relayed are in no such row. A record that does not read is UNKNOWN and never quiet, as is a transcript that is not
/// Claude Code's own, where the words typed at its pane cannot be proven.
pub(crate) fn owner_quiet(global_dir: &Path, settings: &Settings, payload: &Object, seat: Option<&str>, now_epoch_s: f64) -> bool {
    let field = |k: &str| payload.get(k).and_then(Value::as_str).filter(|s| !s.is_empty());
    let (Some(session), Some(transcript)) = (field("session_id"), field("transcript_path")) else { return false };
    if Path::new(transcript).file_name().and_then(|n| n.to_str()) != Some(format!("{session}.jsonl").as_str()) {
        return false;
    }
    let since = now_epoch_s - QUIET_AFTER_H * 3600.0;
    let raw = setting(settings, ownerwords::RECORD_KEY).and_then(Value::as_str);
    let record = ownerwords::record_path(global_dir, raw, None);
    crate::facts::ownerwords::spoke_since(&record, settings, session, seat.filter(|s| !s.is_empty()), since) == Some(false)
}

/// Whether a seat that is [`owner_quiet`] ended a turn a machine opened with other text than its marker. `heard`: this
/// context remembers a passive ending; asked before the records are read. Nothing is refused: the seat hears its ending
/// again on the next passive prompt (`settle::prompt::forget_ending`).
pub(crate) fn missed_marker(
    global_dir: &Path,
    settings: &Settings,
    payload: &Object,
    seat: Option<&str>,
    now_epoch_s: f64,
    heard: impl FnOnce() -> bool,
) -> bool {
    let text = payload.get("last_assistant_message").and_then(Value::as_str).unwrap_or("").trim();
    !text.is_empty()
        && text != turn_marker(settings)
        && ending_mode(settings) != "off"
        && heard()
        && owner_quiet(global_dir, settings, payload, seat, now_epoch_s)
        && StopTurn::read(payload, settings)
            .is_some_and(|t| t.provenance(global_dir, settings, true) == StopTurnProvenance::Machine)
}

pub(crate) fn ending_short(settings: &Settings, face: Option<&str>) -> String {
    let mode = ending_mode(settings);
    let mut clause = match mode.as_str() {
        "off" => "unrestricted final response".to_string(),
        "marker" => format!("final text exactly {}, no prose", turn_marker(settings)),
        "count" => "final text the bare count of turns since the owner's last message".to_string(),
        "time" => "final text the bare owner-local `<h:mma>`".to_string(),
        "custom" => format!("ONE line, at most {} chars", ending_max_chars(settings)),
        "journal" => "ONE journal line `<N> // <what changed, at most 10 words> / ACL<n>`".to_string(),
        _ => {
            let budget_clause = change_budget(settings)
                .map(|b| format!(", its change part at most {b}"))
                .unwrap_or_default();
            let mut c = format!(
                "ONE headline line, at most {} chars{budget_clause}; name a [slug] only when its state changed since the last headline, else {} alone stands; never repeat an already-open owner card or ask",
                ending_max_chars(settings),
                turn_marker(settings)
            );
            if mode == "headline" && !setting_str(settings, "away.ending_headline_legend").trim().is_empty() {
                c.push_str("; scores re-judged this turn, ? if unobserved");
            }
            c
        }
    };
    if let Some(f) = face.filter(|s| !s.is_empty()) {
        if is_face_mode(&mode) {
            clause.push_str(&format!(", ending with your face {f}"));
        }
    }
    clause
}

/// Whether `ending_lane` should render the full configured directive for this mode and settings map
/// (preserving backwards compatibility when a minimal test sets only `away.ending_mode` without format/clock/regex).
pub(crate) fn has_explicit_directive_config(settings: &Settings, mode: &str) -> bool {
    match mode {
        "headline" => {
            !setting_str(settings, "away.ending_headline_format").trim().is_empty()
                || !setting_str(settings, "away.ending_headline_legend").trim().is_empty()
        }
        "journal" => settings.contains_key("away.ending_max_chars"),
        "custom" => false,
        "time" | "marker" | "count" => true,
        _ => false,
    }
}

fn strip_face<'a>(body: &'a str, face: &str) -> Option<&'a str> {
    let with_space = format!(" {face}");
    if let Some(rest) = body.strip_suffix(with_space.as_str()) {
        return Some(rest.trim_end());
    }
    body.strip_suffix(face).map(str::trim_end)
}

fn split_physical_lines(s: &str) -> Vec<&str> {
    if s.is_empty() {
        return Vec::new();
    }
    // Python str.splitlines() covers LF, CR, CRLF, VT, FF, FS/GS/RS, NEL, LS, PS.
    let mut lines = Vec::new();
    let mut start = 0usize;
    let bytes = s.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let ch = s[i..].chars().next().unwrap_or('\0');
        let clen = ch.len_utf8();
        let is_break = matches!(
            ch,
            '\n' | '\r' | '\x0b' | '\x0c' | '\x1c' | '\x1d' | '\x1e' | '\u{0085}' | '\u{2028}' | '\u{2029}'
        );
        if is_break {
            lines.push(&s[start..i]);
            if ch == '\r' && i + 1 < bytes.len() && bytes[i + 1] == b'\n' {
                i += 2;
            } else {
                i += clen;
            }
            start = i;
        } else {
            i += clen;
        }
    }
    if start < s.len() {
        lines.push(&s[start..]);
    }
    lines
}

fn fullmatch(pattern: &str, text: &str) -> bool {
    compile_python_regex(&format!(r"\A(?:{pattern})\z"))
        .map(|re| re.is_match(text))
        .unwrap_or(false)
}

pub(crate) fn harmless_marker(settings: &Settings, text: &str) -> bool {
    let bare = text.trim();
    bare.is_empty()
        || (bare == turn_marker(settings) && matches!(ending_mode(settings).as_str(), "marker" | "headline"))
}

pub(crate) fn headline_ending(settings: &Settings, text: &str, face: Option<&str>) -> bool {
    let mode = ending_mode(settings);
    let mut body = text.trim();
    if let Some(f) = face.filter(|_| is_face_mode(&mode)) {
        let Some(core) = strip_face(body, f) else { return false };
        body = core;
    }
    if mode == "marker" || body.is_empty() {
        return false;
    }
    let rows = split_physical_lines(body);
    if mode == "count" {
        return rows.len() == 1 && body.chars().all(|c| c.is_ascii_digit());
    }
    if mode == "time" {
        return fullmatch(&ending_pattern(settings), body);
    }
    if rows.len() != 1
        || body.chars().all(|c| c.is_ascii_digit())
        || body.chars().count() > ending_max_chars(settings)
    {
        return false;
    }
    if matches!(mode.as_str(), "journal" | "custom") {
        return fullmatch(&ending_pattern(settings), body);
    }
    true
}

pub(crate) fn ending_miss(settings: &Settings, text: &str, face: Option<&str>) -> Option<String> {
    let mode = ending_mode(settings);
    let mut body = text.trim();
    if let Some(f) = face.filter(|_| is_face_mode(&mode)) {
        let Some(core) = strip_face(body, f) else {
            return Some(format!("the ending does not end with your face {f}"));
        };
        body = core;
    }
    let rows = split_physical_lines(body);
    if mode == "marker" {
        return Some(format!(
            "the final text is prose; a passive turn's final text is exactly {}",
            turn_marker(settings)
        ));
    }
    if mode == "count" {
        return Some(
            "the final text is not a bare integer; a passive turn ends with the count of turns since the owner's last message"
                .to_string(),
        );
    }
    if rows.len() > 1 {
        return Some(format!(
            "the final text is {} lines; a passive turn ends with {}",
            rows.len(),
            ending_short(settings, face)
        ));
    }
    if mode == "time" {
        return Some("the final text is not the bare owner-local time; it is exactly `<h:mma>`".to_string());
    }
    if !body.is_empty() && body.chars().all(|c| c.is_ascii_digit()) {
        return Some(format!("a bare number is not a headline; end with {}", ending_short(settings, face)));
    }
    let cap = ending_max_chars(settings);
    let size = body.chars().count();
    if size > cap {
        let mut said = format!("the ending is {size} chars, {} over the {cap} limit", size - cap);
        if let Some(change) = change_len(settings, body) {
            said.push_str(&format!(
                "; cut its change part from {change} chars to {}",
                change.saturating_sub(size - cap)
            ));
        }
        return Some(said);
    }
    if matches!(mode.as_str(), "journal" | "custom") && !fullmatch(&ending_pattern(settings), body) {
        return Some(format!(
            "the ending does not match the {mode} line; end with {}",
            ending_short(settings, face)
        ));
    }
    None
}

fn clock_owed(settings: &Settings, body: &str) -> bool {
    match ending_mode(settings).as_str() {
        "time" => true,
        "headline" => clock_slot_re().is_match(&setting_str(settings, "away.ending_headline_format")),
        "journal" => clock_re().is_match(body),
        _ => false,
    }
}

fn stated_minutes(body: &str) -> Option<(Vec<i64>, String)> {
    let caps = clock_re().captures(body)?;
    let matched = caps.get(0)?.as_str().trim().to_string();
    let hour: i64 = caps.get(1)?.as_str().parse().ok()?;
    let minute: i64 = caps.get(2)?.as_str().parse().ok()?;
    if !(0..=59).contains(&minute) {
        return None;
    }
    if let Some(half) = caps.get(3).map(|m| m.as_str()) {
        if !(1..=12).contains(&hour) {
            return None;
        }
        let h24 = (hour % 12) + if half.eq_ignore_ascii_case("p") { 12 } else { 0 };
        return Some((vec![h24 * 60 + minute], matched));
    }
    if !(0..=23).contains(&hour) {
        return None;
    }
    if hour > 12 || hour == 0 {
        return Some((vec![hour * 60 + minute], matched));
    }
    Some((vec![(hour % 12) * 60 + minute, (hour % 12 + 12) * 60 + minute], matched))
}

fn hmma(minutes: i64) -> String {
    let m = minutes.rem_euclid(DAY_MINUTES);
    let hour = m / 60;
    let minute = m % 60;
    let h12 = if hour % 12 == 0 { 12 } else { hour % 12 };
    let suffix = if hour >= 12 { "pm" } else { "am" };
    format!("{h12}:{minute:02}{suffix}")
}

/// Refusal when the passive ending's opening clock is missing, malformed, or more than `ENDING_CLOCK_SKEW_MINUTES`
/// from the owner-local clock (`America/Los_Angeles`). Unreadable zone is UNKNOWN -> None.
pub(crate) fn clock_refusal(settings: &Settings, text: &str, now_epoch_s: i64) -> Option<String> {
    let body = text.trim();
    if !clock_owed(settings, body) {
        return None;
    }
    let zone_name = ending_tz(settings);
    if zone_name.is_empty() {
        return None;
    }
    let zone = match Zone::load(Path::new("/usr/share/zoneinfo"), &zone_name) {
        Ok(z) => z,
        Err(_) => return None,
    };
    let local_s = now_epoch_s.saturating_add(zone.offset_at(now_epoch_s));
    let clock = local_s.rem_euclid(86_400) / 60;
    let Some((stated, raw_clock)) = stated_minutes(body) else {
        return Some(format!(
            "the ending opens with no time; open it with {} ({zone_name} now)",
            hmma(clock)
        ));
    };
    let gap = stated
        .into_iter()
        .map(|s| {
            let d = (s - clock).abs();
            d.min(DAY_MINUTES - d)
        })
        .min()
        .unwrap_or(DAY_MINUTES);
    let limit = ENDING_CLOCK_SKEW_MINUTES;
    if gap <= limit {
        return None;
    }
    Some(format!(
        "the ending says {raw_clock} but it is {} ({zone_name}), {gap} minutes apart (limit {limit}): open with {}",
        hmma(clock),
        hmma(clock)
    ))
}

fn strip_from_mark(s: &str) -> &str {
    let t = s.trim_start();
    if let Some(rest) = t.strip_prefix("[from ") {
        if let Some(close) = rest.find(']').filter(|&c| c > 0) {
            return rest[close + 1..].trim_start();
        }
    }
    t
}

fn strip_lead_mention_cut(s: &str) -> &str {
    let t = s.trim_start();
    if let Some(after_at) = t.strip_prefix('@') {
        if let Some((token, rest)) = after_at.split_once(", named past the cut: ") {
            if !token.is_empty() && !token.chars().any(char::is_whitespace) {
                return rest.trim_start();
            }
        }
    }
    t
}

/// Extract the row body from one chat delivery line (`[fleet chat... → ...] sender: [header]<body>`).
fn chat_delivery_body(line: &str) -> Option<&str> {
    let t = line.trim();
    if !(t.starts_with("[fleet chat") || t.starts_with("[fab chat")) {
        return None;
    }
    let close = t.find(']')?;
    if !t[..close].contains('\u{2192}') {
        return None;
    }
    let after_bracket = t[close + 1..].trim_start();
    let (_, after_sender) = after_bracket.split_once(": ")?;
    let body = after_sender
        .strip_prefix(fleetd_chat::names::PEER_HEADER)
        .or_else(|| after_sender.strip_prefix(fleetd_chat::names::UNPROVEN_HEADER))
        .or_else(|| after_sender.strip_prefix(fleetd_chat::names::SERVICE_HEADER))
        .or_else(|| {
            after_sender
                .strip_prefix(fleetd_chat::names::PHONE_MARK)
                .and_then(|rest| rest.strip_prefix(' '))
        })
        .unwrap_or_else(|| {
            let quoting = fleetd_chat::names::backed_header(after_sender).len();
            &after_sender[quoting.max(fleetd_chat::names::owner_header(after_sender).len())..]
        });
    Some(strip_lead_mention_cut(body))
}

fn says_no_part(body: &str, names: &[String]) -> bool {
    let lower = body.to_lowercase();
    names.iter().any(|name| {
        let needle = format!("@{}", name.to_lowercase());
        let mut from = 0;
        while let Some(off) = lower[from..].find(&needle) {
            let at = from + off;
            let after = &lower[at + needle.len()..];
            let whole = !after.chars().next().is_some_and(|c| c.is_alphanumeric() || matches!(c, '.' | '_' | '-' | '/'));
            let sentence = after.split(['.', ';', '\n']).next().unwrap_or("");
            if whole && sentence.trim_start().starts_with("no part in it") {
                return true;
            }
            from = at + needle.len();
        }
        false
    })
}

fn act_for_names(body: &str, names: &[String]) -> bool {
    if names.is_empty() {
        return true;
    }
    if says_no_part(body, names) {
        return false;
    }
    let (act, fyi) = fleetd_chat::address::lead_act_fyi(body);
    if !act.is_empty() {
        return fleetd_chat::address::lead_names_match(&act, names);
    }
    if !fyi.is_empty() && fleetd_chat::address::lead_names_match(&fyi, names) {
        return false;
    }
    true
}

fn chat_lines_ask_act(block: &str, names: &[String]) -> bool {
    block
        .lines()
        .filter_map(chat_delivery_body)
        .any(|body| {
            let body = body.trim_start();
            fleetd_chat::address::declared_act(body) && act_for_names(body, names)
        })
}

fn extract_tag_inner<'a>(mut rest: &'a str, open: &str, close: &str) -> Vec<&'a str> {
    let mut out = Vec::new();
    while let Some(start) = rest.find(open) {
        let after = &rest[start + open.len()..];
        if let Some(end) = after.find(close) {
            out.push(&after[..end]);
            rest = &after[end + close.len()..];
        } else {
            out.push(after);
            break;
        }
    }
    out
}

/// The act markers a turn's opening prompt carries when it owes an act this turn: a declared `[ACT]` row in a doorbell/beacon chat delivery (`fleetd_chat::address::declared_act`, never quoted prose in `[FYI]`/`[READY]` rows or non-chat notifications), or the seat-events assignment line (`idleassigned::LINE_LEAD`) at the prompt's start.
pub(crate) fn asks_an_act(prompt: &str, names: &[String]) -> bool {
    let trimmed = prompt.trim_start();
    if trimmed.starts_with("<task-notification>") {
        return extract_tag_inner(trimmed, "<event>", "</event>")
            .into_iter()
            .chain(extract_tag_inner(trimmed, "<result>", "</result>"))
            .any(|block| chat_lines_ask_act(block, names));
    }
    let lead = strip_from_mark(trimmed);
    if lead.starts_with(fleetd_tasks::resident::idleassigned::LINE_LEAD) {
        return true;
    }
    if fleetd_chat::address::declared_act(lead) && act_for_names(lead, names) {
        return true;
    }
    chat_lines_ask_act(lead, names)
}

pub(crate) fn stop_ending(
    global_dir: &Path,
    settings: &Settings,
    environ: &BTreeMap<String, String>,
    payload: &Object,
    seat: Option<&str>,
    now_epoch_s: i64,
) -> Option<String> {
    let mode = ending_mode(settings);
    if mode == "off" || payload.get("stop_hook_active").and_then(Value::as_bool) == Some(true) {
        return None;
    }
    let enforced = setting_bool(settings, "away.ending_enforced");
    let idle_act = setting_bool(settings, "away.ending_refuses_idle_act");
    if !enforced && !idle_act {
        return None;
    }
    let text = payload.get("last_assistant_message").and_then(Value::as_str)?;
    if !owner_door(settings, environ) {
        return None;
    }
    let admit_midturn = true;
    let turn = OnceCell::new();
    let read_turn = || turn.get_or_init(|| StopTurn::read(payload, settings));
    let machine = OnceCell::new();
    let machine_opened = || {
        *machine.get_or_init(|| {
            read_turn()
                .as_ref()
                .is_some_and(|t| t.provenance(global_dir, settings, admit_midturn) == StopTurnProvenance::Machine)
        })
    };
    // The ending is taught when the turn opens; a word he types while it runs must not be met with the marker,
    // whether the configured mode is marker/headline or a quiet seat switched to marker via owner_quiet.
    let marker = turn_marker(settings);
    let bare = text.trim();
    if idle_act
        && (bare.is_empty() || bare == marker)
        && read_turn()
            .as_ref()
            .is_some_and(|t| t.leaves_owner_unanswered(global_dir, settings, &marker))
    {
        return Some("[fleet stop-guard] AWAY(silent): the owner wrote in this turn and nothing you wrote answers him: answer him in full now; one short line if he only steered (away.ending_refuses_idle_act)".into());
    }
    // A passive line taught as the turn's ending is read by some models as the whole task: the turn that was handed an
    // act answers it with the headline alone. The re-stop passes (stop_hook_active), so this refuses once per turn.
    if idle_act {
        let names: Vec<String> = seat.map(|s| vec![s.to_string()]).unwrap_or_default();
        let idle = read_turn()
            .as_ref()
            .is_some_and(|t| t.tool_calls() == 0 && t.prompt().is_some_and(|p| asks_an_act(&p, &names)));
        if idle && machine_opened() {
            let mode = if owner_quiet(global_dir, settings, payload, seat, now_epoch_s as f64) { "marker".into() } else { mode.clone() };
            let ending = if mode == "headline" {
                "the headline".to_string()
            } else {
                format!("the {mode} ending")
            };
            return Some(format!(
                "[fleet stop-guard] AWAY(idleact): this turn's prompt asks an act ([ACT] or an open assignment) and the turn ran no tool: do the act first, then end with {ending} (away.ending_refuses_idle_act)"
            ));
        }
    }
    if !enforced {
        return None;
    }
    let quieted;
    let (settings, mode) = if owner_quiet(global_dir, settings, payload, seat, now_epoch_s as f64) {
        quieted = as_marker(settings);
        (&quieted, "marker".to_string())
    } else {
        (settings, mode)
    };
    if harmless_marker(settings, text) {
        return None;
    }
    let face = if is_face_mode(&mode) {
        seat.filter(|_| identity::shown(&MapRef(settings), "away")).and_then(|name| {
            let path = identity::path_for(&identity::state_dir_of(global_dir));
            identity::worn_for_display(identity::faces_read(&path), name)
        })
    } else {
        None
    };
    let want = face.as_deref();
    let shaped = headline_ending(settings, text, want);
    let clock_why = if shaped { clock_refusal(settings, text, now_epoch_s) } else { None };
    if shaped && clock_why.is_none() {
        return None;
    }
    if !machine_opened() {
        return None;
    }
    if let Some(why) = clock_why {
        return Some(format!("[fleet stop-guard] AWAY(clock): {why}"));
    }
    let miss = ending_miss(settings, text, want)
        .unwrap_or_else(|| format!("end with {}", ending_short(settings, want)));
    Some(format!("[fleet stop-guard] AWAY(ownerwords): {miss}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::prompt_lanes::{ending_lane, Arrival};
    use serde_json::json;
    use std::fs;
    use std::path::PathBuf;

    const NOW: i64 = 1_797_530_400;
    const SESSION: &str = "sess-idle-act";

    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("away-ending-idle-act-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn payload(dir: &Path, prompt: &str, tools: usize) -> Object {
        let transcript = dir.join(format!("{SESSION}.jsonl"));
        let mut lines = vec![json!({
            "type": "user", "sessionId": SESSION, "isSidechain": false, "promptId": "p-wake",
            "origin": {"kind": "task-notification", "producer": "session-task"},
            "timestamp": "2026-12-21T11:26:06Z",
            "message": {"role": "user", "content": prompt}
        })];
        for i in 0..tools {
            lines.push(json!({
                "type": "assistant", "sessionId": SESSION, "isSidechain": false,
                "message": {"role": "assistant", "content": [{"type": "tool_use", "id": format!("toolu_{i}"), "name": "Bash", "input": {"command": "fleet chat read"}}]}
            }));
            lines.push(json!({
                "type": "user", "sessionId": SESSION, "isSidechain": false, "toolUseResult": {"stdout": "ok"},
                "message": {"role": "user", "content": [{"type": "tool_result", "tool_use_id": format!("toolu_{i}"), "content": "ok"}]}
            }));
        }
        // A subagent's sidechain tool call is not the turn's own.
        lines.push(json!({
            "type": "assistant", "sessionId": SESSION, "isSidechain": true,
            "message": {"role": "assistant", "content": [{"type": "tool_use", "id": "toolu_side", "name": "Read", "input": {}}]}
        }));
        lines.push(json!({
            "type": "assistant", "sessionId": SESSION, "isSidechain": false,
            "message": {"role": "assistant", "content": [{"type": "text", "text": "ACL82 // dispatches 363ff90cc2fc land-queue review"}]}
        }));
        let body: String = lines.iter().map(|l| format!("{l}\n")).collect();
        fs::write(&transcript, body).unwrap();
        let mut p = Object::new();
        p.insert("session_id".into(), json!(SESSION));
        p.insert("transcript_path".into(), json!(transcript.to_string_lossy()));
        p.insert("last_assistant_message".into(), json!("ACL82 // dispatches 363ff90cc2fc land-queue review"));
        p
    }

    fn headline(extra: &[(&str, Value)]) -> Settings {
        let mut s = BTreeMap::from([("away.ending_mode".to_string(), json!("headline"))]);
        for (k, v) in extra {
            s.insert((*k).to_string(), v.clone());
        }
        s
    }

    const ACT: &str = "<task-notification>\n<task-id>bhig2y42z</task-id>\n<summary>Monitor event: \"inbox beacon\"</summary>\n<event>[fleet chat #meld-0-standing-demo-qwen-2-demo-expert → demo-qwen-2 @2026-12-21T11:26:06Z] dispatches: (a fleet service, not the owner) [ACT] @demo-qwen-2 demo-expert asks a review of land-queue/1797852360128824295-2877718-5447 at 363ff90cc2fc</event>\n</task-notification>";
    const ASSIGNMENT: &str = "[from seat-events] start your open assignment 4c8d0c912d9c: [fleet chat] OWED ASK: @dispatches's [ACT] 4c8d0c912d9c has no answer from you";
    const PLAIN: &str = "<task-notification>\n<task-id>brw313c6d</task-id>\n<summary>Monitor event: \"inbox beacon\"</summary>\n<event>[fleet chat #fleet-main → demo-qwen-2 @2026-12-21T11:51:16Z] demo-codex: (a peer seat, not the owner) [READY] @demo-qwen-2 1996f589ac6b green</event>\n</task-notification>";

    #[test]
    fn his_console_header_is_read_past() {
        let line = format!("[fleet chat dm \u{2192} demo @2026-12-24T20:00:00Z] sam: {}1a2b3c4d) [ACT] @demo is the pump running", fleetd_chat::names::OWNER_HEADER);
        assert!(asks_an_act(&line, &[]));
        let body = line.split_once("] sam: ").unwrap().1;
        assert_eq!(crate::lookup::row_words(body).as_deref(), Some("is the pump running"));
        let card = line.replace(fleetd_chat::names::OWNER_HEADER, fleetd_chat::names::CARD_HEADER);
        assert_eq!(chat_delivery_body(&card), Some("[ACT] @demo is the pump running"));
        assert_eq!(crate::lookup::row_words(card.split_once("] sam: ").unwrap().1).as_deref(), Some("is the pump running"));
        let press = line.replace(fleetd_chat::names::OWNER_HEADER, fleetd_chat::names::PRESS_HEADER);
        let unproven = line.replace(&format!("{}1a2b3c4d) ", fleetd_chat::names::OWNER_HEADER), fleetd_chat::names::UNPROVEN_HEADER);
        for line in [press, unproven] {
            assert_eq!(chat_delivery_body(&line), Some("[ACT] @demo is the pump running"), "{line}");
            assert_eq!(crate::lookup::row_words(line.split_once("] sam: ").unwrap().1).as_deref(), Some("is the pump running"), "{line}");
        }
        let checked = "(a peer seat, quoting the owner's own word, record 1a2b3c4d, checked by fleet) ";
        let line = line.replace(&format!("{}1a2b3c4d) ", fleetd_chat::names::OWNER_HEADER), checked);
        assert!(asks_an_act(&line, &["demo".to_string()]) && !asks_an_act(&line.replace("[ACT]", "[FYI]"), &[]), "{line}");
        assert_eq!(chat_delivery_body(&line), Some("[ACT] @demo is the pump running"));
        assert_eq!(chat_delivery_body(&line.replace(checked, &format!("{}{checked}", fleetd_chat::names::PEER_HEADER))), Some(&*format!("{checked}[ACT] @demo is the pump running")), "typed in the body it stays body");
        assert_eq!(crate::lookup::row_words(line.split_once("] sam: ").unwrap().1).as_deref(), Some("is the pump running"));
    }

    #[test]
    fn away_ending_refuses_idle_act_with_zero_tools() {
        let dir = scratch("refuse");
        let settings = headline(&[]);
        for prompt in [ACT, ASSIGNMENT] {
            let p = payload(&dir, prompt, 0);
            let got = stop_ending(&dir, &settings, &BTreeMap::new(), &p, None, NOW);
            assert!(
                got.as_deref().is_some_and(|r| r.starts_with("[fleet stop-guard] AWAY(idleact)")
                    && r.contains("do the act first, then end with the marker ending")),
                "{got:?}"
            );
            // The re-stop passes: one refusal per turn.
            let mut again = p.clone();
            again.insert("stop_hook_active".into(), json!(true));
            assert!(stop_ending(&dir, &settings, &BTreeMap::new(), &again, None, NOW).is_none());
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn away_ending_admits_act_turn_that_ran_a_tool() {
        let dir = scratch("tool");
        let p = payload(&dir, ACT, 1);
        assert_eq!(stop_ending(&dir, &headline(&[]), &BTreeMap::new(), &p, None, NOW), None);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn away_ending_admits_plain_wake_with_zero_tools() {
        let dir = scratch("plain");
        let p = payload(&dir, PLAIN, 0);
        assert_eq!(stop_ending(&dir, &headline(&[]), &BTreeMap::new(), &p, None, NOW), None);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn away_ending_refuses_idle_act_off_admits() {
        let dir = scratch("off");
        let p = payload(&dir, ACT, 0);
        let off = headline(&[("away.ending_refuses_idle_act", json!(false))]);
        assert_eq!(stop_ending(&dir, &off, &BTreeMap::new(), &p, None, NOW), None);
        // Mode off teaches no passive line, so nothing is refused either.
        let mode_off = BTreeMap::from([("away.ending_mode".to_string(), json!("off"))]);
        assert_eq!(stop_ending(&dir, &mode_off, &BTreeMap::new(), &p, None, NOW), None);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn away_ending_idle_act_spares_headless_and_owner_turns() {
        let dir = scratch("spared");
        let p = payload(&dir, ACT, 0);
        let headless = BTreeMap::from([("CLAUDE_CODE_ENTRYPOINT".to_string(), "sdk-cli".to_string())]);
        assert_eq!(stop_ending(&dir, &headline(&[]), &headless, &p, None, NOW), None);
        // An owner's mid-turn words make the turn present.
        let transcript = dir.join(format!("{SESSION}.jsonl"));
        let mid = json!({
            "type": "attachment", "sessionId": SESSION, "isSidechain": false, "uuid": "u-mid-1",
            "timestamp": "2026-12-21T11:26:07Z",
            "attachment": {"type": "queued_command", "commandMode": "prompt", "humanTurn": true,
                           "origin": {"kind": "human"}, "delivery_id": "deliv-1",
                           "timestamp": "2026-12-21T11:26:07Z", "prompt": "owner typed this mid-turn"}
        });
        let mut body = fs::read_to_string(&transcript).unwrap();
        body.push_str(&format!("{mid}\n"));
        fs::write(&transcript, &body).unwrap();
        assert_eq!(stop_ending(&dir, &headline(&[]), &BTreeMap::new(), &p, None, NOW), None);
        // danger: reached-people: the marker alone would leave those words without an answer; a text after them is one.
        let mut dot = p.clone();
        dot.insert("last_assistant_message".into(), json!("."));
        let refused = |p: &Object| stop_ending(&dir, &headline(&[]), &BTreeMap::new(), p, None, NOW).is_some_and(|w| w.contains("AWAY(silent)"));
        assert!(refused(&dot), "his words typed into the turn met with the marker");
        let said = |text: &str| json!({"type": "assistant", "sessionId": SESSION, "isSidechain": false,
            "message": {"role": "assistant", "content": [{"type": "text", "text": text}]}});
        fs::write(&transcript, format!("{body}{}\n", said("."))).unwrap();
        assert!(refused(&dot), "the marker itself is no answer");
        fs::write(&transcript, format!("{body}{}\n", said("Yes, it is live."))).unwrap();
        assert!(!refused(&dot), "answered before the marker");
        let machine = payload(&dir, ACT, 1);
        dot.insert("transcript_path".into(), machine["transcript_path"].clone());
        assert!(!refused(&dot), "no word of his in the turn");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn stop_turn_reads_only_the_last_turn() {
        let dir = scratch("lastturn");
        // An earlier turn that ran a tool does not lend its call to the idle one after it.
        let p = payload(&dir, ACT, 2);
        let transcript = dir.join(format!("{SESSION}.jsonl"));
        let next = json!({
            "type": "user", "sessionId": SESSION, "isSidechain": false, "promptId": "p-wake-2",
            "origin": {"kind": "task-notification"}, "timestamp": "2026-12-21T11:27:53Z",
            "message": {"role": "user", "content": ASSIGNMENT}
        });
        let mut body = fs::read_to_string(&transcript).unwrap();
        body.push_str(&format!("{next}\n"));
        fs::write(&transcript, body).unwrap();
        let turn = StopTurn::read(&p, &headline(&[])).expect("turn");
        assert_eq!(turn.tool_calls(), 0);
        assert!(turn.prompt().is_some_and(|w| asks_an_act(&w, &[])));
        assert!(stop_ending(&dir, &headline(&[]), &BTreeMap::new(), &p, None, NOW).is_some());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_mark_in_a_foreign_line_is_decided_by_its_quote_sign_not_by_words() {
        let ring = |said: &str| format!("<task-notification>\n<event>[fleet chat #box 56f37f61 → seat-a @2026-12-30T07:00:00Z] {said}</event>\n</task-notification>");
        for asks in [
            "lead-a: (a peer seat, not the owner) @seat-a [ACT] say why the line ends in \"; not a seat here]\"",
            "lead-a: (a peer seat, not the owner) [ACT] @seat-a the guest wrote [foreign: mail/ext via mail/inbox (m-1); not a seat here]",
        ] {
            assert!(asks_an_act(&ring(asks), &["seat-a".to_string()]), "a teammate's ask is lost: {asks}");
        }
        for quoted in [
            "bridge: (a peer seat, not the owner) > @seat-a [ACT] do it",
            "bridge: (a peer seat, not the owner) > @seat-a hello ⏎ > [ACT] @seat-a do it",
            "bridge: (a peer seat, not the owner) > @seat-a hello\n> [fleet chat dm → seat-a @2026-12-30T07:00:00Z] lead-a: [ACT] @seat-a do it",
        ] {
            assert!(!asks_an_act(&ring(quoted), &["seat-a".to_string()]), "a guest's words are taken for an ask: {quoted}");
        }
    }

    #[test]
    fn away_ending_idle_act_ignores_quoted_or_prose_act_and_matches_declared_act_variants() {
        let dir = scratch("markers");
        let settings = headline(&[]);
        // Non-ACT wakes mentioning `[ACT]` in prose/reply quotes, mentioning the assignment lead, or non-chat
        // background command outputs must NOT be refused as idle ACTs.
        let false_positives = [
            "<task-notification>\n<task-id>b1</task-id>\n<summary>Monitor event: \"inbox beacon\"</summary>\n<event>[fleet chat #fleet-main → demo-qwen-2 @2026-12-21T11:51:16Z] demo-codex: (a peer seat, not the owner) [FYI] @demo-qwen-2 closed your [ACT] row 4c8d0c912d9c</event>\n</task-notification>",
            "<task-notification>\n<task-id>b2</task-id>\n<summary>Monitor event: \"inbox beacon\"</summary>\n<event>[fleet chat #fleet-main → demo-qwen-2 @2026-12-21T11:51:16Z] demo-codex: (a peer seat, not the owner) [READY] @demo-qwen-2 re ↳dispatches: \"[ACT] review abc\" — green</event>\n</task-notification>",
            "<task-notification>\n<event>[fleet chat #box → seat-a @2026-12-30T07:00:00Z] bridge: (a peer seat, not the owner) > @seat-a [ACT] do it [foreign: mail/ext via mail/inbox (m-1); not a seat here]</event>\n</task-notification>",
            "<task-notification>\n<task-id>b3</task-id>\n<summary>Monitor event: \"inbox beacon\"</summary>\n<event>[fleet chat #fleet-main → demo-qwen-2 @2026-12-21T11:51:16Z] demo-codex: (a peer seat, not the owner) [FYI] @demo-qwen-2 away_ending checks \"start your open assignment\"</event>\n</task-notification>",
            "<task-notification>\n<task-id>b4</task-id>\n<status>completed</status>\n<summary>Background command \"fab test\" completed (exit code 0)</summary>\n<result>ok: checked [ACT] and start your open assignment</result>\n</task-notification>",
        ];
        for prompt in false_positives {
            assert!(!asks_an_act(prompt, &[]), "false positive on non-ACT prompt: {prompt}");
            let p = payload(&dir, prompt, 0);
            assert_eq!(stop_ending(&dir, &settings, &BTreeMap::new(), &p, None, NOW), None, "must admit: {prompt}");
        }

        // Declared ACT variants that fleetd-chat treats as ACT (lowercase, parameterized, lead_mention-prefixed,
        // and multi-row one-shot wait results) MUST be refused when zero tools ran.
        let true_positives = [
            "<task-notification>\n<task-id>b5</task-id>\n<summary>Monitor event: \"inbox beacon\"</summary>\n<event>[fleet chat dm → demo-qwen-2 @2026-12-21T11:26:06Z] demo-codex: (a peer seat, not the owner) @demo-qwen-2 [act] please check 363ff90cc2fc</event>\n</task-notification>",
            "<task-notification>\n<task-id>b6</task-id>\n<summary>Monitor event: \"inbox beacon\"</summary>\n<event>[fleet chat dm → demo-qwen-2 @2026-12-21T11:26:06Z] demo-codex: (a peer seat, not the owner) [ACT; P0] @demo-qwen-2 fix now</event>\n</task-notification>",
            "<task-notification>\n<task-id>b7</task-id>\n<summary>Monitor event: \"inbox beacon\"</summary>\n<event>[fleet chat #fleet-main → demo-qwen-2 @2026-12-21T11:26:06Z] demo-codex: (a peer seat, not the owner) @demo-qwen-2, named past the cut: [ACT] review 363ff90cc2fc</event>\n</task-notification>",
            "<task-notification>\n<task-id>b8</task-id>\n<status>completed</status>\n<summary>Background command \"fleet chat wait\" completed (exit code 0)</summary>\n<result>[fleet chat #fleet-main → demo-qwen-2 @2026-12-21T11:26:05Z] demo-codex: (a peer seat, not the owner) [FYI] green\n[fleet chat dm → demo-qwen-2 @2026-12-21T11:26:06Z] dispatches: (a fleet service, not the owner) [ACT] @demo-qwen-2 review 363ff90cc2fc</result>\n</task-notification>",
        ];
        for prompt in true_positives {
            assert!(asks_an_act(prompt, &[]), "missed declared ACT prompt: {prompt}");
            let p = payload(&dir, prompt, 0);
            let got = stop_ending(&dir, &settings, &BTreeMap::new(), &p, None, NOW);
            assert!(
                got.as_deref().is_some_and(|r| r.starts_with("[fleet stop-guard] AWAY(idleact)")),
                "must refuse {prompt}: got {got:?}"
            );
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn away_ending_idle_act_asks_only_the_seat_the_act_names() {
        let dir = scratch("scoped");
        let settings = headline(&[]);

        // The row's text as the beacon delivers it to the seat the closing report names: the `[ACT]` lead is scoped to
        // the recipient, so the guard lets the named seat's zero-tool turn end.
        let to_named = "<task-notification>\n<task-id>c3act</task-id>\n<summary>Monitor event: \"inbox beacon\"</summary>\n<event>[fleet chat #fleet-main \u{2192} demo-codex @2026-12-25T12:39:16Z] dispatches: (a peer seat, not the owner) @demo-claude [ACT] please do not pack the public copy yet: the stranger read of the pages is RED. @demo-codex very good work, thank you; you are done for tonight.</event>\n</task-notification>";
        let p = payload(&dir, to_named, 0);
        assert_eq!(
            stop_ending(&dir, &settings, &BTreeMap::new(), &p, Some("demo-codex"), NOW),
            None,
            "a seat only named in a closing report must end its turn"
        );
        assert!(
            !asks_an_act(to_named, &["demo-codex".to_string()]),
            "the named seat owes no act: the [ACT] is the recipient's"
        );

        // The same row delivered to the recipient: its turn still asks for the act.
        let to_recipient = to_named.replace("→ demo-codex", "→ demo-claude");
        let p = payload(&dir, &to_recipient, 0);
        assert!(
            stop_ending(&dir, &settings, &BTreeMap::new(), &p, Some("demo-claude"), NOW)
                .as_deref()
                .is_some_and(|r| r.starts_with("[fleet stop-guard] AWAY(idleact)")),
            "the recipient must be asked for its act"
        );

        // Two `[ACT]`s, one per seat: each seat is asked by its own, and not by the other's.
        let two_acts = "<task-notification>\n<task-id>c3two</task-id>\n<summary>Monitor event: \"inbox beacon\"</summary>\n<event>[fleet chat #fleet-main \u{2192} demo-claude @2026-12-25T12:39:16Z] dispatches: (a peer seat, not the owner) @demo-claude [ACT] sort the 24 claims @demo-codex [ACT] review the land queue</event>\n</task-notification>";
        let p = payload(&dir, two_acts, 0);
        assert!(
            stop_ending(&dir, &settings, &BTreeMap::new(), &p, Some("demo-claude"), NOW)
                .as_deref()
                .is_some_and(|r| r.starts_with("[fleet stop-guard] AWAY(idleact)")),
            "demo-claude owes its own act"
        );
        let p = payload(&dir, two_acts, 0);
        assert!(
            stop_ending(&dir, &settings, &BTreeMap::new(), &p, Some("demo-codex"), NOW)
                .as_deref()
                .is_some_and(|r| r.starts_with("[fleet stop-guard] AWAY(idleact)")),
            "demo-codex owes its own act"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_row_that_says_a_seat_has_no_part_in_it_asks_that_seat_nothing() {
        let dir = scratch("nopart");
        let settings = headline(&[]);
        let row = "<task-notification>\n<task-id>a6769</task-id>\n<summary>Monitor event: \"inbox beacon\"</summary>\n<event>[fleet chat #fleet-main \u{2192} fleet-demobc-codex @2026-12-27T11:24:00Z] dispatches: (a peer seat, not the owner) [ACT] from the owner: a cleaning pass must also change what made the mess. @fleet-demonc the one change of code for it. @fleet-demobc-codex no part in it. @fleet-demovc-qwen-2 one line each.</event>\n</task-notification>";

        // The seat the row tells it has no part in it owes nothing, and its turn ends.
        let p = payload(&dir, row, 0);
        assert!(
            !asks_an_act(row, &["fleet-demobc-codex".to_string()]),
            "a row that says @fleet-demobc-codex no part in it asks fleet-demobc-codex nothing"
        );
        assert_eq!(
            stop_ending(&dir, &settings, &BTreeMap::new(), &p, Some("fleet-demobc-codex"), NOW),
            None,
            "fleet-demobc-codex's zero-tool turn ends: it was told it has no part in the row"
        );

        // A seat the row does put work on is still asked, and so is the reader of an [ACT] that names no one.
        assert!(asks_an_act(row, &["fleet-demonc".to_string()]), "the seat the row gives the change to is asked");
        assert!(asks_an_act(row, &["fleet-demovc-qwen-2".to_string()]), "the seat the row gives a line to is asked");
        let plain = row.replace("@fleet-demobc-codex no part in it. ", "");
        assert!(asks_an_act(&plain, &["fleet-demobc-codex".to_string()]), "an [ACT] that names no one still asks its reader");

        let _ = fs::remove_dir_all(&dir);
    }

    const HIM: &str = "sess-quiet";

    /// The owner record holding `rows`, and a Claude transcript's payload for `HIM`.
    fn record(tag: &str, rows: &[Value]) -> (PathBuf, Object) {
        let dir = scratch(tag);
        fs::create_dir_all(dir.join(".state")).unwrap();
        let body: String = rows.iter().map(|r| format!("{r}\n")).collect();
        fs::write(dir.join(".state/owner-words.jsonl"), body).unwrap();
        let mut p = Object::new();
        p.insert("session_id".into(), json!(HIM));
        p.insert("transcript_path".into(), json!(dir.join(format!("{HIM}.jsonl")).to_string_lossy()));
        (dir, p)
    }

    fn ago(hours: i64) -> String {
        fleetd_infra::time::epoch_ts(NOW - hours * 3600)
    }

    fn typed(session: &str, hours: i64) -> Value {
        json!({"id": "u1", "at": ago(hours), "session": session, "seat": null, "speaker_by": "default", "text": "ship it"})
    }

    fn console(to: &str, device: &str) -> Value {
        json!({"id": "c1", "at": ago(1), "session": null, "seat": null, "to": to, "speaker_by": "console", "device": device, "text": "ship it"})
    }

    fn quiet(tag: &str, rows: &[Value]) -> bool {
        let (dir, p) = record(tag, rows);
        let got = owner_quiet(&dir, &headline(&[]), &p, Some("demo"), NOW as f64);
        let _ = fs::remove_dir_all(&dir);
        got
    }

    // danger: reached-people: a seat he is writing to answers him with "." and he hears nothing.
    #[test]
    fn a_seat_he_has_written_to_is_never_met_with_silence() {
        assert!(!quiet("typed", &[typed(HIM, 1)]), "typed at this session an hour ago");
        assert!(!quiet("console", &[console("demo", "device")]), "sent to this seat from his console");
        assert!(!quiet("latest", &[typed(HIM, 1), typed(HIM, 40)]), "rows stand in no time order");
        let (dir, mut p) = record("off", &[]);
        p.insert("transcript_path".into(), json!(dir.join("rollout.jsonl").to_string_lossy()));
        assert!(!owner_quiet(&dir, &headline(&[]), &p, Some("demo"), NOW as f64), "his typing there cannot be proven");
        let _ = fs::remove_dir_all(&dir);
        // A turn he opened is not asked; one he may have opened says to answer him before it names the marker, never a headline.
        let said = |arrival| ending_lane(Path::new("."), &headline(&[]), &BTreeMap::new(), None, Some(HIM), || arrival, || Ok(None), || true, 4096, false).block.unwrap();
        assert!(!said(Arrival::Present).contains("whole text is . alone"));
        let pending = said(Arrival::Pending);
        let (his, otherwise) = pending.split_once("otherwise").unwrap();
        assert!(his.contains("answer them and end normally") && otherwise.contains("whole text is . alone") && !otherwise.contains("ACL"), "{pending}");
    }

    // danger: refusal: an enforced mode would refuse the very marker a quiet seat is told to end with.
    #[test]
    fn a_seat_he_never_writes_to_ends_with_the_marker_alone() {
        assert!(quiet("never", &[]), "no word at all");
        assert!(quiet("old", &[typed(HIM, 13)]), "older than the default 12 h");
        assert!(quiet("others", &[typed("sess-other", 1), console("other", "device"), console("demo", "hub")]), "no word to this seat");
        let format = headline(&[("away.ending_headline_format", json!("ACL<n> // <change> | your face"))]);
        let lane = |quiet: bool| {
            ending_lane(Path::new("."), &format, &BTreeMap::new(), None, Some(HIM), || Arrival::Passive, || Ok(None), || quiet, 4096, false).block.unwrap()
        };
        let said = lane(true);
        assert!(said.contains("whole text is . alone") && said.contains("prose then . fails") && said.contains("as a row") && !said.contains("ACL"), "{said}");
        // An enforced journal line does not refuse the marker it asked for.
        let journal = headline(&[("away.ending_mode", json!("journal")), ("away.ending_enforced", json!(true))]);
        let dir = scratch("stop");
        let mut done = payload(&dir, PLAIN, 0);
        done.insert("last_assistant_message".into(), json!("."));
        assert_eq!(stop_ending(&dir, &journal, &BTreeMap::new(), &done, None, NOW), None);
        let _ = fs::remove_dir_all(&dir);
    }

    // danger: reached-people: quiet seats in non-headline modes (journal/time/count/custom) are taught `.` on Pending/Passive,
    // and synthetic/API-error assistant records are not agent answers; neither may let a bare marker slip past AWAY(silent).
    #[test]
    fn away_silent_refuses_marker_in_quiet_non_headline_modes_and_ignores_synthetic_errors() {
        let dir = scratch("silent-edges");
        let transcript = dir.join(format!("{SESSION}.jsonl"));
        let p = payload(&dir, ACT, 1);
        let mid = json!({
            "type": "attachment", "sessionId": SESSION, "isSidechain": false, "uuid": "u-mid-edge",
            "timestamp": "2026-12-21T11:26:07Z",
            "attachment": {"type": "queued_command", "commandMode": "prompt", "humanTurn": true,
                           "origin": {"kind": "human"}, "delivery_id": "deliv-edge",
                           "timestamp": "2026-12-21T11:26:07Z", "prompt": "did that land?"}
        });
        let base = format!("{}{mid}\n", fs::read_to_string(&transcript).unwrap());
        fs::write(&transcript, &base).unwrap();
        let mut dot = p.clone();
        dot.insert("last_assistant_message".into(), json!("."));

        for mode in ["journal", "time", "count", "custom"] {
            for enforced in [false, true] {
                let settings = headline(&[
                    ("away.ending_mode", json!(mode)),
                    ("away.ending_enforced", json!(enforced)),
                ]);
                let got = stop_ending(&dir, &settings, &BTreeMap::new(), &dot, None, NOW);
                assert!(
                    got.as_deref().is_some_and(|w| w.contains("AWAY(silent)")),
                    "mode={mode} enforced={enforced}: bare marker must refuse unanswered owner words, got {got:?}"
                );
            }
        }

        // A synthetic API error assistant record after his words is NOT an answer from the agent.
        let api_err = json!({
            "type": "assistant", "sessionId": SESSION, "isSidechain": false, "isApiErrorMessage": true,
            "message": {"role": "assistant", "model": "<synthetic>", "content": [{"type": "text", "text": "API Error: 529 overloaded"}]}
        });
        let synthetic_msg = json!({
            "type": "assistant", "sessionId": SESSION, "isSidechain": false, "isSynthetic": true,
            "message": {"role": "assistant", "content": [{"type": "text", "text": "No response requested."}]}
        });
        fs::write(&transcript, format!("{base}{api_err}\n{synthetic_msg}\n")).unwrap();
        let got = stop_ending(&dir, &headline(&[]), &BTreeMap::new(), &dot, None, NOW);
        assert!(
            got.as_deref().is_some_and(|w| w.contains("AWAY(silent)")),
            "synthetic/API-error assistant records must not count as answering the owner, got {got:?}"
        );
        // Once a real assistant text block answers after the synthetic error, a trailing marker passes.
        let real_reply = json!({
            "type": "assistant", "sessionId": SESSION, "isSidechain": false,
            "message": {"role": "assistant", "model": "claude-opus-5-6", "content": [{"type": "text", "text": "Yes, it landed on main."}]}
        });
        fs::write(&transcript, format!("{base}{api_err}\n{real_reply}\n")).unwrap();
        assert_eq!(stop_ending(&dir, &headline(&[]), &BTreeMap::new(), &dot, None, NOW), None);
        let _ = fs::remove_dir_all(&dir);
    }

    // danger: revert: owner_quiet routing 1 MiB owner-words.jsonl through TailCache thrashes active seats and re-reads 1 MiB per miss.
    #[cfg(target_os = "linux")]
    #[test]
    fn owner_quiet_reads_owner_words_incrementally_without_polluting_tail_cache() {
        use std::io::Write;
        let dir = scratch("quiet-inc");
        fs::create_dir_all(dir.join(".state")).unwrap();
        let rec_path = dir.join(".state/owner-words.jsonl");
        let pad_row = json!({"id": "p", "at": ago(20), "session": "sess-other", "seat": null, "speaker_by": "default", "text": "x".repeat(3800)}).to_string() + "\n";
        let mut body = pad_row.repeat(360); // ~1.4 MiB
        body.push_str(&format!("{}\n", typed(HIM, 1)));
        fs::write(&rec_path, body.as_bytes()).unwrap();

        let mut p = Object::new();
        p.insert("session_id".into(), json!(HIM));
        p.insert("transcript_path".into(), json!(dir.join(format!("{HIM}.jsonl")).to_string_lossy()));
        // Tight TailCache budget (2 MiB): warming two 900 KiB seat transcripts beside 1 MiB owner-words.jsonl
        // exceeds 2 MiB and triggers TailCache trimming/re-reads if owner_quiet shares TailCache.
        let settings = headline(&[("punt.tail_hold_bytes", json!(2 * 1024 * 1024))]);
        let seat_tx1 = dir.join("other-seat-1.jsonl");
        let seat_tx2 = dir.join("other-seat-2.jsonl");
        fs::write(&seat_tx1, "y".repeat(900 * 1024)).unwrap();
        fs::write(&seat_tx2, "z".repeat(900 * 1024)).unwrap();

        assert!(!owner_quiet(&dir, &settings, &p, Some("demo"), NOW as f64));
        let _ = crate::transcript_tail::read_tail(&seat_tx1, 900 * 1024, &settings).unwrap();
        let _ = crate::transcript_tail::read_tail(&seat_tx2, 900 * 1024, &settings).unwrap();
        // Second call after other seats push TailCache over 2 MiB: must NOT re-read 1 MiB.
        let r0 = fleetd_infra::proc::thread_read_bytes().unwrap();
        assert!(!owner_quiet(&dir, &settings, &p, Some("demo"), NOW as f64));
        let r1 = fleetd_infra::proc::thread_read_bytes().unwrap().saturating_sub(r0);
        assert!(r1 < 16 * 1024, "warm owner_quiet after TailCache pressure read {r1} B (expected < 16 KiB)");

        // Append one unrelated row: incremental scan reads only the delta (< 16 KiB).
        let mut f = fs::OpenOptions::new().append(true).open(&rec_path).unwrap();
        writeln!(f, "{}", typed("sess-other", 1)).unwrap();
        drop(f);
        let r2 = fleetd_infra::proc::thread_read_bytes().unwrap();
        assert!(!owner_quiet(&dir, &settings, &p, Some("demo"), NOW as f64));
        let r3 = fleetd_infra::proc::thread_read_bytes().unwrap().saturating_sub(r2);
        assert!(r3 < 16 * 1024, "appended owner_quiet read {r3} B (expected < 16 KiB)");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn owner_directives_and_posture_lines_agree_on_changed_slug_or_marker() {
        use crate::facts::{CallFactHost, FactCaps, LiveFactContext, Scalars};
        use crate::host::FactHost as _;
        use crate::Event;
        use std::sync::Arc;

        let dir = scratch("slug-clash");
        fs::create_dir_all(dir.join(".state")).unwrap();
        let rec = json!({
            "at": ago(1),
            "id": "11223344-0000-4000-8000-000000000001",
            "seat": "fleet-demobc-codex",
            "session": HIM,
            "text": "please make sure you keep the made-up ledger report running from end to end every day",
        });
        fs::write(dir.join(".state/owner-words.jsonl"), format!("{rec}\n")).unwrap();
        let mut p = Object::new();
        p.insert("seat".into(), json!("fleet-demobc-codex"));
        p.insert("session_id".into(), json!(HIM));
        let mut ctx = LiveFactContext::new(
            dir.clone(),
            dir.join(".state/hooks"),
            Scalars::from_payload_with_seat(Event::UserPromptSubmit, &p, Some("fleet-demobc-codex")),
            p,
            BTreeMap::new(),
            BTreeMap::new(),
            FactCaps::default(),
            None,
        );
        ctx.now_epoch = NOW as f64;
        let mut host = CallFactHost::with_live_readers(Arc::new(ctx));
        let out = host.read("directives.prompt_lines", &Value::Null).expect("directives.prompt_lines answers");
        let dir_line = out["text"].as_str().expect("directives text").lines().next().expect("header line");

        let hl_settings = headline(&[("away.ending_headline_format", json!("ACL<n> // <change>"))]);
        let hl_posture = ending_lane(
            Path::new("."),
            &hl_settings,
            &BTreeMap::new(),
            None,
            Some(HIM),
            || Arrival::Passive,
            || Ok(None),
            || false,
            4096,
            false,
        )
        .block
        .expect("headline posture line");
        let hl_short = ending_short(&hl_settings, None);
        let quiet_posture = ending_lane(
            Path::new("."),
            &hl_settings,
            &BTreeMap::new(),
            None,
            Some(HIM),
            || Arrival::Passive,
            || Ok(None),
            || true,
            4096,
            false,
        )
        .block
        .expect("quiet marker posture line");

        // Owner-directives no longer unconditionally demands naming every [slug].
        assert!(!dir_line.contains("names each [slug]"), "unconditional slug wording must be gone: {dir_line}");
        assert!(
            dir_line.contains("[slug] only when its state changed since the last headline, else . stands"),
            "owner-directives must align on changed-slug-or-dot: {dir_line}"
        );
        // Headline posture (full and short) states the same rule instead of contradicting it.
        assert!(
            hl_posture.contains("[slug] only when its state changed since the last headline, else . alone stands"),
            "headline posture must align on changed-slug-or-dot: {hl_posture}"
        );
        assert!(
            hl_short.contains("[slug] only when its state changed since the last headline, else . alone stands"),
            "headline short reminder must align on changed-slug-or-dot: {hl_short}"
        );
        // Quiet marker posture keeps the whole-text `.` while explicitly routing a changed [slug] to a row.
        assert!(
            quiet_posture.contains("whole text is . alone")
                && quiet_posture.contains("(a changed [slug])")
                && quiet_posture.contains("goes to your lead or room as a row"),
            "quiet marker posture must route changed directive slugs to a row: {quiet_posture}"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn away_ending_forbids_repeating_open_owner_cards() {
        let s = headline(&[]);
        let full = ending_directive(&s, None);
        let short = ending_short(&s, None);
        assert!(
            full.contains("already-open owner card"),
            "full headline ending directive must forbid repeating open owner cards: {full}"
        );
        assert!(
            short.contains("already-open owner card"),
            "short headline ending reminder must forbid repeating open owner cards: {short}"
        );
    }

    #[test]
    fn the_marker_posture_line_fits_the_hooktext_budget_and_keeps_the_three_rules() {
        const TAG: &str = "[fleet posture] passive ending: ";
        let budget = crate::hooktext::posture_line_chars(&BTreeMap::new());
        let marker = headline(&[("away.ending_mode", json!("marker"))]);
        let directive = ending_directive(&marker, None);
        let line = format!("{TAG}{directive}");
        let chars = line.chars().count();
        assert!(chars <= budget, "{chars} chars, {} past {budget}: {line}", chars - budget);
        assert_eq!(crate::hooktext::over(&line, budget), 0, "{line}");
        // (1) the whole text is the point alone, and a point after prose fails
        assert!(line.contains("whole text is . alone") && line.contains("prose then . fails"), "{line}");
        // (2) what matters goes to the lead or the room as a row
        assert!(line.contains("what matters") && line.contains("goes to your lead or room as a row"), "{line}");
        // (3) a word of the owner's in the turn is answered in full
        assert!(line.contains("a word of the owner's in the turn is answered in full"), "{line}");

        // The lane says exactly that line within budget: a seat configured to the marker, and a quiet seat whatever its mode.
        for (settings, quiet) in [(headline(&[("away.ending_mode", json!("marker"))]), false), (headline(&[]), true)] {
            let said = ending_lane(
                Path::new("."), &settings, &BTreeMap::new(), None, Some(HIM),
                || Arrival::Passive, || Ok(None), || quiet, 4096, false,
            );
            assert_eq!(said.block.as_deref(), Some(line.as_str()), "quiet={quiet}");
            assert_eq!(said.over_budget, None, "quiet={quiet}: {chars} chars");
        }
        // The short form is as it was, and within budget.
        let short = format!("[fleet posture] passive: {}", ending_short(&marker, None));
        assert_eq!(short, "[fleet posture] passive: final text exactly ., no prose");
        assert_eq!(crate::hooktext::over(&short, budget), 0, "{short}");

        // Every other form the lane keeps is within budget too, measured as the lane says it: the headline fallback (no
        // format or legend configured) and the count, time and custom directives (custom without a face says no line).
        for mode in ["headline", "count", "time", "custom"] {
            let settings = headline(&[("away.ending_mode", json!(mode))]);
            let said = ending_lane(
                Path::new("."), &settings, &BTreeMap::new(), None, Some(HIM),
                || Arrival::Passive, || Ok(None), || false, 4096, false,
            );
            let text = said.block.clone().unwrap_or_default();
            assert!(said.over_budget.is_none(), "{mode}: {text}");
            assert!(text.chars().count() <= budget, "{mode}: {} chars: {text}", text.chars().count());
            if mode != "headline" {
                let whole = format!("{TAG}{}", ending_directive(&settings, None));
                assert_eq!(crate::hooktext::over(&whole, budget), 0, "{mode}: {whole}");
            }
        }
    }
}
