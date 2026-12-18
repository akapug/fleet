//! Reads:
//! - `away.ending_mode`, `away.ending_enforced`, `away.ending_max_chars`, `away.turn_marker`, `away.headless_entrypoints`
//! - `away.ending_tz`, `away.ending_custom`, `away.ending_time_pattern`, `away.ending_journal_pattern`
//! - `away.ending_journal_clock`, `away.ending_headline_format`, `away.ending_headline_legend`
//! - `away.ending_clock_skew_minutes`, `away.midturn_owner_present`

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::OnceLock;

use fleetd_infra::regex::{python as compile_python_regex, Regex};
use fleetd_infra::time::Zone;
use fleetd_seats::identity::{self, SettingRead, Settings as IdentitySettings};
use serde_json::Value;

use crate::settle::owner_provenance::{stop_turn_provenance, StopTurnProvenance};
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

fn setting_str(settings: &Settings, key: &str, default: &str) -> String {
    setting(settings, key)
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| default.to_string())
}

fn setting_bool(settings: &Settings, key: &str, default: bool) -> bool {
    setting(settings, key).and_then(Value::as_bool).unwrap_or(default)
}

fn setting_i64(settings: &Settings, key: &str, default: i64) -> i64 {
    setting(settings, key)
        .and_then(|v| v.as_i64().or_else(|| v.as_f64().filter(|f| f.is_finite()).map(|f| f as i64)))
        .unwrap_or(default)
}

pub(crate) fn ending_mode(settings: &Settings) -> String {
    let raw = setting_str(settings, "away.ending_mode", "off");
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return "off".to_string();
    }
    if trimmed == "dots" {
        return "marker".to_string();
    }
    trimmed.to_string()
}

pub(crate) fn turn_marker(settings: &Settings) -> String {
    let raw = setting_str(settings, "away.turn_marker", ".");
    let trimmed = raw.trim();
    if trimmed.is_empty() { ".".to_string() } else { trimmed.to_string() }
}

pub(crate) fn ending_tz(settings: &Settings) -> String {
    setting_str(settings, "away.ending_tz", "America/Los_Angeles").trim().to_string()
}

pub(crate) fn ending_max_chars(settings: &Settings) -> usize {
    setting_i64(settings, "away.ending_max_chars", 170).max(1) as usize
}

pub(crate) fn ending_pattern(settings: &Settings) -> String {
    match ending_mode(settings).as_str() {
        "custom" => setting_str(settings, "away.ending_custom", ".+"),
        "time" => setting_str(settings, "away.ending_time_pattern", r"\d{1,2}:\d{2}(am|pm)"),
        _ => setting_str(settings, "away.ending_journal_pattern", r"(\d{1,2}:\d{2}(am|pm)/)?\d+ // .+ / ACL\d{1,3}"),
    }
}

pub(crate) fn is_face_mode(mode: &str) -> bool {
    matches!(mode, "journal" | "headline" | "custom")
}

pub(crate) fn owner_door(settings: &Settings, environ: &BTreeMap<String, String>) -> bool {
    let entry = environ.get("CLAUDE_CODE_ENTRYPOINT").map(|s| s.trim()).unwrap_or("");
    if entry.is_empty() {
        return true;
    }
    let headless = setting(settings, "away.headless_entrypoints")
        .and_then(Value::as_array)
        .is_some_and(|a| a.iter().any(|v| v.as_str() == Some(entry)));
    !headless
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
    let shape = fold_ws(&setting_str(settings, "away.ending_headline_format", ""));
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
            format!("final text is exactly {m}, no prose in the turn (prose then {m} on its own line fails)")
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
        "journal" => {
            let clock = setting_bool(settings, "away.ending_journal_clock", false);
            let (stamp, when) = if clock {
                ("<h:mma>/", format!("time from `TZ={} date +%-I:%M%P` run now, never guessed; ", ending_tz(settings)))
            } else {
                ("", String::new())
            };
            format!(
                "end with exactly ONE journal line `{stamp}<N> // <what changed, at most 10 words> / ACL<n>`: {when}{}; nothing changed still gets the line (what changed = no change or the wait reason); all real work and detail go via fleet chat/tasks, no paragraphs",
                glossary(settings)
            )
        }
        _ => {
            let mut directive = format!(
                "end with ONE headline line of what changed, at most {} chars, no second line; {} alone means nothing changed",
                ending_max_chars(settings),
                turn_marker(settings)
            );
            if mode == "headline" {
                let shape = fold_ws(&setting_str(settings, "away.ending_headline_format", ""));
                if !shape.is_empty() {
                    directive.push_str("; headline format: ");
                    directive.push_str(&shape);
                }
                let legend = fold_ws(&setting_str(settings, "away.ending_headline_legend", ""));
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

pub(crate) fn ending_short(settings: &Settings, face: Option<&str>) -> String {
    let mode = ending_mode(settings);
    let mut clause = match mode.as_str() {
        "off" => "unrestricted final response".to_string(),
        "marker" => format!("final text exactly {}, no prose", turn_marker(settings)),
        "count" => "final text the bare count of turns since the owner's last message".to_string(),
        "time" => "final text the bare owner-local `<h:mma>`".to_string(),
        "custom" => format!("ONE line matching away.ending_custom, at most {} chars", ending_max_chars(settings)),
        "journal" => "ONE journal line `<N> // <what changed, at most 10 words> / ACL<n>`".to_string(),
        _ => {
            let budget_clause = change_budget(settings)
                .map(|b| format!(", its change part at most {b}"))
                .unwrap_or_default();
            let mut c = format!(
                "ONE headline line, at most {} chars{budget_clause}; {} alone if nothing changed",
                ending_max_chars(settings),
                turn_marker(settings)
            );
            if mode == "headline" && !setting_str(settings, "away.ending_headline_legend", "").trim().is_empty() {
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
            !setting_str(settings, "away.ending_headline_format", "").trim().is_empty()
                || !setting_str(settings, "away.ending_headline_legend", "").trim().is_empty()
        }
        "journal" => {
            settings.get("away.ending_journal_clock").and_then(Value::as_bool) == Some(true)
                || settings.contains_key("away.ending_tz")
        }
        "custom" => settings
            .get("away.ending_custom")
            .and_then(Value::as_str)
            .is_some_and(|p| !p.is_empty() && p != ".+"),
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
        "headline" => clock_slot_re().is_match(&setting_str(settings, "away.ending_headline_format", "")),
        "journal" => setting_bool(settings, "away.ending_journal_clock", false) || clock_re().is_match(body),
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

/// Refusal when the passive ending's opening clock is missing, malformed, or past `away.ending_clock_skew_minutes`
/// from the owner-local clock in `away.ending_tz`. Unreadable zone is UNKNOWN -> None.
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
    let limit = setting_i64(settings, "away.ending_clock_skew_minutes", 3).max(0);
    if gap <= limit {
        return None;
    }
    Some(format!(
        "the ending says {raw_clock} but it is {} ({zone_name}), {gap} minutes apart (limit {limit}, away.ending_clock_skew_minutes): open with {}",
        hmma(clock),
        hmma(clock)
    ))
}

pub(crate) fn stop_ending(
    global_dir: &Path,
    settings: &Settings,
    environ: &BTreeMap<String, String>,
    payload: &Object,
    seat: Option<&str>,
    now_epoch_s: i64,
) -> Option<String> {
    if ending_mode(settings) == "off" || !setting_bool(settings, "away.ending_enforced", false) {
        return None;
    }
    if payload.get("stop_hook_active").and_then(Value::as_bool) == Some(true) {
        return None;
    }
    let text = payload.get("last_assistant_message").and_then(Value::as_str)?;
    if harmless_marker(settings, text) || !owner_door(settings, environ) {
        return None;
    }
    let mode = ending_mode(settings);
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
    let admit_midturn = setting_bool(settings, "away.midturn_owner_present", true);
    if stop_turn_provenance(payload, global_dir, settings, admit_midturn) != StopTurnProvenance::Machine {
        return None;
    }
    if let Some(why) = clock_why {
        return Some(format!("[fleet stop-guard] AWAY(clock): {why}"));
    }
    let miss = ending_miss(settings, text, want)
        .unwrap_or_else(|| format!("end with {}", ending_short(settings, want)));
    Some(format!("[fleet stop-guard] AWAY(ownerwords): {miss}"))
}
