//! Seat health sensors & reader (`seathealth.py` + `seathealthread.py`).

#![forbid(unsafe_code)]

use super::{clock_day_hm, clock_hm, compact_text, format_span};
use fleetd_infra::regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::OnceLock;

// ============================================================================
// 1. Seat Health & Health Reader (`seathealth.py` + `seathealthread.py`)
// ============================================================================

pub const SENSORS: [&str; 7] = ["api", "pane", "fold", "hang", "write", "windows", "folder"];
pub const SPINNER_SAYS: &str = "its pane shows a busy spinner: ";
pub const OVERSIZE_CLASS: &str = "request over its cap";

/// The class of a request the provider HELD: it stayed open with no token until the client gave up (a 499 at least
/// `PROVIDER_HOLD_MS` long that carries no output), or the proxy's own first-content bound cut it (a 504 whose body
/// says "stalled in first-content"). A hold is the provider's throttle, so it counts with the rate-limit and
/// overload answers ([`is_upstream_overload`]).
pub const HOLD_CLASS: &str = "provider hold";

struct HealthRegexes {
    turn_auth_or_proxy: Regex,
    turn_overload_or_rate: Regex,
}

fn health_rx() -> &'static HealthRegexes {
    static RX: OnceLock<HealthRegexes> = OnceLock::new();
    RX.get_or_init(|| {
        HealthRegexes {
            turn_auth_or_proxy: Regex::new(
                r"(?i)\b(?:401|403|unauthenticated|unauthorized|forbidden|authentication[ _](?:error|failed)|permission[ _](?:error|denied)|login[ _]required|invalid[ _]api[ _]key|not logged in|please run /login|select login method|invalid credential|expired token|token expired|econnrefused|connection refused|enotfound|proxy (?:error|refused|unreachable|auth|authentication|connect))\b"
            ).unwrap(),
            turn_overload_or_rate: Regex::new(
                r"(?i)\b(?:429|529|overloaded|overloaded_error|rate[ _-]?limit|usage limit|too many requests|resource_exhausted)\b"
            ).unwrap(),
        }
    })
}

/// `seats.pane_chrome_patterns`: the rows a CLI draws under its composer that are never the pane's state ([`PaneChrome`]).
pub const PANE_CHROME_KEY: &str = "seats.pane_chrome_patterns";

/// The shipped `seats.pane_chrome_patterns` (fleetd-store shipped_fleet.json carries the same words; a fleetd-seats
/// test holds the two equal): Devin's status bar under its input box, `<model> · <mode>[· <N> subagents
/// ↓][<hint>]`, read off live panes as `SWE-2.1 Medium · bypass · 176 subagents ↓ ctrl+o …`, while subagents run as
/// `SWE-2 Flash Medium · bypass · 22 subagents (7 running) · 2 shells ↓`, and with no subagents as `SWE-2 Flash
/// High · bypass ctrl+o to expand edits`: the first row names the subagents count, the second the mode a seat runs
/// Devin in. At its empty prompt the bar no longer matters ([`at_idle_prompt`]); mid-turn it still does.
pub const PANE_CHROME_SHIPPED: [&str; 2] = [r"^\s*[^\s·│|─][^·│|─]*·[^·│|─]*·\s*\d+ subagents?\b", r"^\s*[^\s·│|─][^·│|─]*·\s*bypass\b"];

/// Devin's composer mark (U+276D): its composer row is `❭ <placeholder or typed line>` inside the input box.
pub const COMPOSER_LEAD: char = '\u{276d}';

#[derive(Clone, Debug)]
pub struct PaneChrome {
    bars: Vec<Regex>,
}

impl PaneChrome {
    /// The chrome `patterns` name (Python `re` dialect, as every pattern a setting holds).
    pub fn new<S: AsRef<str>>(patterns: &[S]) -> Self {
        PaneChrome { bars: patterns.iter().filter_map(|p| fleetd_infra::regex::python(p.as_ref()).ok()).collect() }
    }

    /// The shipped patterns, compiled once.
    pub fn shipped() -> &'static PaneChrome {
        static SHIPPED: OnceLock<PaneChrome> = OnceLock::new();
        SHIPPED.get_or_init(|| PaneChrome::new(&PANE_CHROME_SHIPPED))
    }

    /// Whether `line` is chrome: the box edge, or a status bar.
    pub fn is_chrome(&self, line: &str) -> bool {
        is_box_edge(line) || self.bars.iter().any(|bar| bar.is_match(line))
    }
}

impl Default for PaneChrome {
    fn default() -> Self {
        PaneChrome::shipped().clone()
    }
}

/// The input box's edge: a row of `─` and padding only.
pub fn is_box_edge(line: &str) -> bool {
    line.trim().trim_matches('─').is_empty()
}

/// A rule over a box, plain or with a session's name written into it, as Claude Code 2.x writes a named session's (every
/// fleet seat): three rule marks at least, and one at its end. THE ONE READER of it, for the box reader (fleetd-seats
/// `host::claude_box_live`) and the pane reader (fleetd-seats `health::pane_mark`).
pub fn rules_off(row: &str) -> bool {
    row.trim().starts_with("\u{2500}\u{2500}\u{2500}") && row.trim().ends_with('\u{2500}')
}

/// A composer row inside its input box: led by [`COMPOSER_LEAD`], the box's edge right under it. A `❭` row no edge closes
/// is a past turn's echo or a menu's cursor row (Devin's resume question draws `❭ 1 Session's original directory`), never
/// the composer.
pub fn boxed_composer(row: &str, below: Option<&str>) -> bool {
    row.trim_start().starts_with(COMPOSER_LEAD) && below.is_some_and(is_box_edge)
}

/// The bottom non-blank rows an empty prompt is looked for in: a CLI's composer and the rule and footer rows around it
/// (Devin: title rule, `❭` row, rule, model footer). A prompt quoted higher on the screen is not the CLI's own.
const IDLE_WINDOW: usize = 4;
/// A prompt cut at the pane's edge is read as its CLI's prompt only when at least this many of its chars show: the same
/// floor the composer reader holds a placeholder cut with an ellipsis to (fleetd-seats host.rs `box_text`).
const CUT_MIN: usize = 8;
/// The rows a word that ends in `\Z` is read against: it holds itself to the screen's last row, so it may name rows above
/// the composer. Grok's composer and footer read the same idle and mid-turn; the row over them says which.
const ANCHORED_WINDOW: usize = 12;

/// The bar OpenCode draws down the left of a message and of its input box.
const BAR: char = '\u{2503}';
/// The row that parts the two for a marker, which reads no empty rows.
const SEAM: &str = " ";

/// `line` with its CSI escape sequences removed.
pub fn strip_ansi(line: &str) -> String {
    let (bytes, mut out, mut i) = (line.as_bytes(), String::with_capacity(line.len()), 0);
    while i < bytes.len() {
        if bytes[i] == 0x1b && bytes.get(i + 1) == Some(&b'[') {
            i += 2;
            while i < bytes.len() && !(0x40..=0x7e).contains(&bytes[i]) { i += 1; }
            i = (i + 1).min(bytes.len());
        } else {
            let ch = line[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

/// THE ONE EMPTY-PROMPT READER (`seats.vendor_cli_idle_marker`, fleetd-seats cliprompt `idle_markers`): the first
/// row of the first marker that matches `tail`'s bottom [`IDLE_WINDOW`] non-blank rows ([`ANCHORED_WINDOW`] for a
/// word that ends in `\Z`; ANSI stripped), else None. The turn reader and both pane readers ([`pane_mark_with`],
/// fleetd-seats health `pane_mark`) ask it, so a pane at its CLI's empty prompt is between turns whatever bar the
/// CLI draws under it. A marker that does not compile matches nothing.
///
/// A NARROW PANE: the rows under the box's bottom edge that, joined, are one `chrome` row ([`PaneChrome`],
/// `seats.pane_chrome_patterns`) count as the one bar row they are on a wide pane, however many rows a narrow one
/// wraps it onto, so the composer stays in the window; and a composer row cut at the pane's edge ([`cut_prompt`])
/// is the prompt it starts.
pub fn at_idle_prompt(tail: &str, markers: &[String], chrome: &PaneChrome) -> Option<String> {
    if markers.is_empty() {
        return None;
    }
    let rows = bottom_rows(tail);
    let end = rows.iter().rposition(|r| is_box_edge(r)).filter(|&edge| edge + 1 < rows.len() && chrome.is_chrome(&rows[edge + 1..].join(" "))).map_or(rows.len(), |edge| edge + 2);
    let cols = screen_cols(tail);
    markers.iter().find_map(|m| {
        let from = if m.ends_with("\\Z") { 0 } else { end.saturating_sub(IDLE_WINDOW) };
        let window = &rows[from..];
        let found = fleetd_infra::regex::python(m).ok()?.find(&window.join("\n")).map(|hit| hit.as_str().lines().next().unwrap_or_default().trim().to_owned());
        found.or_else(|| cut_prompt(window, m, cols))
    })
}

/// `tail`'s last [`ANCHORED_WINDOW`] non-blank rows, ANSI stripped, with one row of a space over OpenCode's input box where a
/// message stands right on it ([`box_top`]).
fn bottom_rows(tail: &str) -> Vec<String> {
    let mut all: Vec<String> = tail.lines().map(strip_ansi).collect();
    let bar = |row: &String| row.trim_start().strip_prefix(BAR).map(|text| text.trim().to_owned());
    if let Some(model) = all.iter().rposition(|row| bar(row).is_some()) {
        let run = all[..=model].iter().rev().map_while(bar).count();
        let top = model + 1 - run;
        let dropped = !all.iter().any(|row| row.trim().is_empty());
        let texts: Vec<String> = all[top..=model].iter().filter_map(bar).collect();
        let top = top + box_top(&texts, dropped);
        if all[..top].iter().rev().find(|row| !row.trim().is_empty()).is_some_and(|above| bar(above).is_some()) { all.insert(top, SEAM.to_owned()); }
    }
    let kept = |row: &&String| row.as_str() == SEAM || !row.trim().is_empty();
    let from = all.iter().filter(kept).count().saturating_sub(ANCHORED_WINDOW);
    all.iter().filter(kept).skip(from).cloned().collect()
}

/// WHERE OPENCODE'S INPUT BOX BEGINS under a message nobody answered.
pub fn box_top(run: &[String], dropped: bool) -> usize {
    let Some(model) = run.len().checked_sub(1).filter(|_| dropped) else { return 0 };
    let Some(text) = run[..model].iter().rposition(|t| !t.is_empty()) else { return 0 };
    if model - text > 4 { return model - 3; }
    (1..text).rev().find(|&at| run[at].is_empty() && run[at - 1].is_empty() && run[..at].iter().any(|t| !t.is_empty())).unwrap_or(0)
}

/// The pane's width as its own screen draws it: the input box's edge ([`is_box_edge`]) runs the whole width of the
/// panes fleet reads (Claude Code's and Devin's box), so the longest such row is the width; a screen with none:
/// None, never a guess from its text. Orca's `terminal read`, `show` and `list` carry no geometry, so the screen is
/// the one source.
pub fn screen_cols(tail: &str) -> Option<usize> {
    tail.lines().map(strip_ansi).filter(|l| !l.trim().is_empty() && is_box_edge(l)).map(|l| l.trim_end().chars().count()).max()
}

/// The row of `rows` that is `marker`'s prompt cut at the pane's edge: it ends in an ellipsis or runs the screen's whole
/// width (`cols`), and the text before the cut, at least [`CUT_MIN`] chars, starts the marker. Only a literal marker (no
/// regex syntax) has a text to be cut; a pattern's own match decides alone.
fn cut_prompt(rows: &[String], marker: &str, cols: Option<usize>) -> Option<String> {
    if marker.chars().any(|c| "\\.^$|?*+()[]{}".contains(c)) {
        return None;
    }
    rows.iter().find_map(|row| {
        let shown = row.trim_end();
        let cut = match shown.strip_suffix('\u{2026}') {
            Some(cut) => cut.trim(),
            None if cols.is_some_and(|w| shown.chars().count() >= w) => shown.trim(),
            None => return None,
        };
        (cut.chars().count() >= CUT_MIN && marker.starts_with(cut)).then(|| row.trim().to_owned())
    })
}

/// Format the stale-spinner message from a `Busy` mark's words.
pub fn spinner_stale(words: &str, minutes: i64) -> String {
    let rest = words.strip_prefix(SPINNER_SAYS).unwrap_or(words);
    format!("its spinner has not moved for {minutes} min (stale read or hung subagent): {rest}")
}

/// `refusal_code` - the proxy's typed content-refusal code, or None.
pub fn refusal_code(text: &str) -> Option<String> {
    let at = text.find("PROVIDER-REFUSAL")?;
    let mut it = text[at..].split_whitespace();
    if it.next().unwrap_or("") != "PROVIDER-REFUSAL" {
        return Some("unknown".to_owned());
    }
    let (provider, model, status, code_field) = (it.next().unwrap_or(""), it.next().unwrap_or(""), it.next().unwrap_or(""), it.next().unwrap_or(""));
    if !provider.starts_with("provider=") || !model.starts_with("model=") || !status.starts_with("status=") {
        return Some("unknown".to_owned());
    }
    let Some(code) = code_field.strip_prefix("code=") else { return Some("unknown".to_owned()) };
    // The lookahead `(?=\s|:\s|$)` stops at whitespace, so the token is already whitespace-free; a trailing colon
    // (`code=cyber_policy: refused`) ends the token at the colon.
    let code = code.split(':').next().unwrap_or("").to_ascii_lowercase();
    Some(if valid_refusal_code(&code) { code } else { "unknown".to_owned() })
}

/// `_CODE` - `[a-z0-9][a-z0-9_.-]{0,47}` over a whitespace-free token.
fn valid_refusal_code(code: &str) -> bool {
    let b = code.as_bytes();
    if b.is_empty() || b.len() > 48 {
        return false;
    }
    let first = b[0];
    if !(first.is_ascii_lowercase() || first.is_ascii_digit()) {
        return false;
    }
    b[1..].iter().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'_' || *c == b'.' || *c == b'-')
}

pub fn oversize_of(sign: &str) -> bool {
    sign.contains(&format!(" {OVERSIZE_CLASS} #"))
}

pub fn refusal_of(sign: &str) -> Option<String> {
    let code = sign.split_once(' ')?.1.strip_prefix("content refusal (")?.split_once(") #")?.0;
    let ok = !code.is_empty() && code.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '_' | '.' | '-'));
    ok.then(|| code.to_owned())
}

pub fn is_upstream_overload(sign: &str) -> bool {
    if sign.is_empty() || oversize_of(sign) || refusal_of(sign).is_some() {
        return false;
    }
    let head = sign.split_once(" #").map_or(sign, |(h, _)| h);
    let (status, cls) = head.split_once(' ').unwrap_or((head, ""));
    matches!(status, "429" | "529" | "503") || matches!(cls, "rate_limit_error" | "overloaded_error" | HOLD_CLASS)
}

pub fn foldable_cause(cause: &str) -> bool {
    if cause.is_empty() || cause.starts_with("turn error") {
        return false;
    }
    if cause.contains(" request over its cap #") || cause.contains(" content refusal (") {
        return true;
    }
    let head = cause.split_once(" #").map_or(cause, |(h, _)| h);
    let (status, cls) = head.split_once(' ').unwrap_or((head, ""));
    status == "413" || cls == "request_too_large" || (status == "400" && cls == "invalid_request_error")
}

/// One folded firing sensor entry in `SeatHealthState`.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct FiringSensor {
    pub since: f64,
    pub at: f64,
    pub reading: Option<String>,
    pub why: Option<String>,
    pub cause: Option<String>,
    pub remedy: Option<String>,
    #[serde(default)]
    pub remedies: Vec<String>,
    pub wait_until: Option<f64>,
    pub source_session: Option<String>,
    pub last_ok_size: Option<i64>,
    pub fresh_s: Option<f64>,
    pub receipt: Option<Value>,
    pub screen: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct GateHeld {
    pub n: u64,
    pub at: f64,
    pub fresh_s: Option<f64>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct RestedEntry {
    pub why: String,
    pub live: Option<bool>,
    pub at: f64,
    pub fresh_s: Option<f64>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct DialogDebt {
    pub kind: String,
    pub why: String,
    pub since: f64,
    pub debt: Value,
    pub at: f64,
    pub fresh_s: Option<f64>,
}

/// The sensor word a dialog-debt reading rides (`seat.health` events); not one of [`SENSORS`], so it opens no page:
/// the switch already told the seat's lead.
pub const DIALOG_SENSOR: &str = "dialog";

/// The line that says no sensor fires.
pub const NONE_BROKEN: &str = "seat-health: no seat reads broken on any of its three sensors";

/// Projection state for `seat-health` (`seathealth.py`).
#[derive(Clone, Debug, Default)]
pub struct SeatHealthState {
    pub seats: BTreeMap<String, BTreeMap<String, FiringSensor>>,
    /// {seat: (when, for how long)}: its newest api reading, firing or not, so a seat nobody read is never taken for a well one.
    pub read: BTreeMap<String, (f64, Option<f64>)>,
    pub ok: BTreeMap<String, (f64, Option<String>)>,
    pub held: BTreeMap<String, GateHeld>,
    pub rested: BTreeMap<String, RestedEntry>,
    pub dialog: BTreeMap<String, DialogDebt>,
    /// {seat: (at, for how long, since, reading)}: a pane in another project's folder that has not stood there long enough to
    /// fire the `folder` sensor.
    pub misplaced: BTreeMap<String, (f64, Option<f64>, f64, String)>,
}

impl SeatHealthState {
    pub fn apply(&mut self, ev_at: f64, data: &Value) {
        let Some(seat) = data.get("seat").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
            return;
        };
        let Some(sensor) = data.get("sensor").and_then(Value::as_str) else {
            return;
        };
        let fresh = data.get("fresh_s").and_then(Value::as_f64);
        if sensor == DIALOG_SENSOR {
            if data.get("firing").and_then(Value::as_bool).unwrap_or(false) {
                let text = |k: &str| data.get(k).and_then(Value::as_str).unwrap_or_default().to_owned();
                let since = data.get("since").and_then(Value::as_f64).unwrap_or(ev_at);
                let debt = data.get("debt").cloned().unwrap_or(Value::Null);
                self.dialog.insert(seat.to_string(), DialogDebt { kind: text("kind"), why: text("reading"), since, debt, at: ev_at, fresh_s: fresh });
            } else {
                self.dialog.remove(seat);
            }
            return;
        }
        if !SENSORS.contains(&sensor) {
            return;
        }
        let fresh_s = data.get("fresh_s").and_then(Value::as_f64);
        if sensor == "api" {
            self.read.insert(seat.to_string(), (ev_at, fresh_s));
            if let Some(last_ok) = data.get("last_ok").and_then(Value::as_f64) {
                let prev = self.ok.get(seat).map_or(0.0, |(t, _)| *t);
                if last_ok > prev {
                    let sess = data.get("last_ok_session").and_then(Value::as_str).map(String::from);
                    self.ok.insert(seat.to_string(), (last_ok, sess));
                }
            }
            if let Some(n) = data.get("held").and_then(Value::as_u64).filter(|&n| n > 0) {
                self.held.insert(seat.to_string(), GateHeld { n, at: ev_at, fresh_s });
            } else {
                self.held.remove(seat);
            }
        }
        if sensor == "pane" {
            if let Some(why) = data.get("rested").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                self.rested.insert(
                    seat.to_string(),
                    RestedEntry {
                        why: why.to_string(),
                        live: data.get("live").and_then(Value::as_bool),
                        at: ev_at,
                        fresh_s,
                    },
                );
            } else {
                self.rested.remove(seat);
            }
        }
        let firing = data.get("firing").and_then(Value::as_bool).unwrap_or(false);
        if sensor == "folder" {
            match (data.get("reading").and_then(Value::as_str), data.get("since").and_then(Value::as_f64)) {
                (Some(reading), Some(since)) if !firing => { self.misplaced.insert(seat.to_string(), (ev_at, fresh_s, since, reading.to_string())); }
                _ => { self.misplaced.remove(seat); }
            }
        }
        if firing {
            let mut since = data.get("since").and_then(Value::as_f64).unwrap_or(ev_at);
            if sensor == "api" {
                if let Some(prior) = self.seats.get(seat).and_then(|m| m.get(sensor)) {
                    let last_ok = data.get("last_ok").and_then(Value::as_f64);
                    let healed = last_ok.is_some_and(|ok| ok > prior.since);
                    if !healed {
                        since = prior.since;
                    }
                }
            }
            let entry = FiringSensor {
                since,
                at: ev_at,
                reading: data.get("reading").and_then(Value::as_str).map(String::from),
                why: data.get("why").and_then(Value::as_str).map(String::from),
                cause: data.get("cause").and_then(Value::as_str).map(String::from),
                remedy: data.get("remedy").and_then(Value::as_str).map(String::from),
                remedies: data.get("remedies").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).map(String::from).collect()).unwrap_or_default(),
                wait_until: data.get("wait_until").and_then(Value::as_f64),
                source_session: data.get("source_session").and_then(Value::as_str).map(String::from),
                last_ok_size: data.get("last_ok_size").and_then(Value::as_i64),
                fresh_s,
                receipt: data.get("receipt").filter(|r| !r.is_null()).cloned(),
                screen: data.get("screen").and_then(Value::as_str).map(String::from),
            };
            self.seats
                .entry(seat.to_string())
                .or_default()
                .insert(sensor.to_string(), entry);
        } else if let Some(m) = self.seats.get_mut(seat) {
            m.remove(sensor);
            if m.is_empty() {
                self.seats.remove(seat);
            }
        }
    }

    /// Why `seat` does not answer, as it was read last: each sensor that fires, but `write` (it says what a seat costs the
    /// disk), `windows` (a seat in two windows answers in both) and `folder` (where its pane stands stops no answer). Empty: read, and nothing fires. None: no reading of it is still fresh, so nothing is known.
    pub fn broken(&self, seat: &str, now: f64) -> Option<Vec<String>> {
        let fresh = |at: f64, fresh_s: Option<f64>| fresh_s.is_none_or(|w| now - at < w);
        self.read.get(seat).filter(|(at, fresh_s)| fresh(*at, *fresh_s))?;
        let firing = self.seats.get(seat).into_iter().flatten().filter(|(sensor, r)| !matches!(sensor.as_str(), "write" | "windows" | "folder") && fresh(r.at, r.fresh_s));
        Some(firing.map(|(sensor, r)| format!("{sensor}: {}", r.reading.as_deref().unwrap_or("?"))).collect())
    }

    pub fn query(&self, now: f64) -> Vec<String> {
        let mut gated = self.held_lines(now);
        gated.extend(self.rested_lines(now));
        gated.extend(self.dialog_lines(now));
        gated.extend(self.misplaced_lines(now));
        if self.seats.is_empty() {
            let mut out = vec![NONE_BROKEN.into()];
            out.extend(gated);
            return out;
        }
        let (mut live, mut stale, mut unknown) = (Vec::new(), Vec::new(), Vec::new());
        for (seat, held) in &self.seats {
            for sensor in SENSORS {
                let Some(r) = held.get(sensor) else { continue };
                match r.fresh_s {
                    None => unknown.push((seat.as_str(), sensor, r)),
                    Some(w) if now - r.at < w => live.push((seat.as_str(), sensor, r)),
                    Some(_) => stale.push((seat.as_str(), sensor, r)),
                }
            }
        }
        let mut out = Vec::new();
        if !live.is_empty() {
            let unique: BTreeSet<&str> = live.iter().map(|(s, _, _)| *s).collect();
            out.push(format!("seat-health: {} seat(s) with a firing sensor", unique.len()));
            for (seat, sensor, r) in &live {
                out.push(format!(
                    "  {seat:<20} {sensor:<10} since {}: {}{}",
                    clock_day_hm(r.since),
                    r.reading.as_deref().unwrap_or("?"),
                    if r.remedies.len() > 1 { format!(" [owed: {}]", r.remedies.join(", ")) } else { String::new() }
                ));
            }
        } else {
            out.push(NONE_BROKEN.into());
        }
        if !stale.is_empty() {
            out.push(format!(
                "seat-health: {} firing row(s) whose reading stopped arriving (not a current reading)",
                stale.len()
            ));
            for (seat, sensor, r) in &stale {
                out.push(format!(
                    "  {seat:<20} {sensor:<10} last read {} ({} ago), since {}: {}",
                    clock_day_hm(r.at),
                    format_span(now - r.at),
                    clock_day_hm(r.since),
                    r.reading.as_deref().unwrap_or("?")
                ));
            }
        }
        if !unknown.is_empty() {
            out.push(format!(
                "seat-health: {} firing row(s) whose reading age is unknown (folded before the window rode the event)",
                unknown.len()
            ));
            for (seat, sensor, r) in &unknown {
                out.push(format!(
                    "  {seat:<20} {sensor:<10} since {}, age unknown: {}",
                    clock_day_hm(r.since),
                    r.reading.as_deref().unwrap_or("?")
                ));
            }
        }
        out.extend(gated);
        out
    }

    fn held_lines(&self, now: f64) -> Vec<String> {
        let mut out = Vec::new();
        for (seat, r) in &self.held {
            if r.fresh_s.is_some_and(|w| now - r.at >= w) {
                continue;
            }
            out.push(format!(
                "  {seat:<20} limiter held {} (fleet's key gate answered, nothing reached the upstream)",
                r.n
            ));
        }
        if !out.is_empty() {
            out.insert(
                0,
                format!("seat-health: {} seat(s) the fleet limiter is holding (not broken)", out.len()),
            );
        }
        out
    }

    /// One row per seat stuck on limit-dialog debt, its reading still arriving: `  <seat> dialog since <when>: <kind>: <why>;
    /// owed <pane/session/generation>`.
    fn dialog_lines(&self, now: f64) -> Vec<String> {
        let mut out: Vec<String> = self.dialog.iter().filter(|(_, d)| !d.fresh_s.is_some_and(|w| now - d.at >= w)).map(|(seat, d)| {
            let owed = ["pane", "session", "generation"].iter().map(|k| d.debt.get(*k).and_then(Value::as_str).unwrap_or("?")).collect::<Vec<_>>().join("/");
            format!("  {seat:<20} {DIALOG_SENSOR:<10} since {}: {}: {}; owed {owed}", clock_day_hm(d.since), d.kind, compact_text(&d.why, 200))
        }).collect();
        if !out.is_empty() {
            out.insert(0, format!("seat-health: {} seat(s) stuck on limit-dialog debt (the account switch sends nothing more to that conversation generation)", out.len()));
        }
        out
    }

    fn misplaced_lines(&self, now: f64) -> Vec<String> {
        let mut out: Vec<String> = self.misplaced.iter().filter(|(_, m)| !m.1.is_some_and(|w| now - m.0 >= w))
            .map(|(seat, m)| format!("  {seat:<20} folder     since {}: {}", clock_day_hm(m.2), m.3)).collect();
        if !out.is_empty() {
            out.insert(0, format!("seat-health: {} pane(s) in another project's folder, not yet for seats.pane_folder_alarm_days (not red)", out.len()));
        }
        out
    }

    fn rested_lines(&self, now: f64) -> Vec<String> {
        let (mut names, mut live) = (Vec::new(), Vec::new());
        for (seat, r) in &self.rested {
            if r.fresh_s.is_some_and(|w| now - r.at >= w) {
                continue;
            }
            names.push(seat.as_str());
            if r.live == Some(true) {
                live.push(format!(
                    "  {seat:<20} held ({}), yet its pane shows a live CLI: the hold may be stale",
                    compact_text(&r.why, 160)
                ));
            }
        }
        if names.is_empty() {
            return Vec::new();
        }
        let mut out = vec![format!(
            "seat-health: {} seat(s) held on purpose (expected, never paged): {}",
            names.len(),
            names.join(", ")
        )];
        out.extend(live);
        out
    }
}

/// Extract the quoted error snippet from a `turn_reading` string (e.g.
/// `its last turn ended on an API error at HH:MMZ ...: "<snippet>"; <remedy>`),
/// so page classification reads the error's own words rather than fleet's suffix.
fn turn_error_snippet(reading: &str) -> &str {
    if let Some((_, rest)) = reading.split_once(": \"") {
        if let Some((quoted, _)) = rest.rsplit_once("\"; ") {
            return quoted;
        }
        if let Some(quoted) = rest.strip_suffix('"') {
            return quoted;
        }
        if let Some((quoted, _)) = rest.rsplit_once('"') {
            return quoted;
        }
    }
    let body = reading.split_once(':').map_or(reading, |(_, rest)| rest);
    body.split_once("; ").map_or(body, |(head, _)| head)
}

/// THE ONE SENTENCE that stands where a relaunch would be advised while helpers of the seat run (or while their count is
/// unknown): every row that would advise one says this and what to look at instead.
pub fn keep_up(helpers: Option<usize>) -> String {
    match helpers {
        Some(n) => format!("leave its process up, since {n} helper(s) of it run and ending it cuts them"),
        None => "leave its process up, since whether helpers of it run is unknown (ask it or look at its pane first; ending it cuts them)".to_owned(),
    }
}

#[allow(clippy::too_many_arguments)]
pub fn seathealth_page_text(
    seat: &str,
    sensor: &str,
    reading: &str,
    since_us: i64,
    which: &str,
    undo: &str,
    screen: Option<&str>,
    helpers: Option<usize>,
) -> String {
    // NO ROW ADVISES A RELAUNCH OVER RUNNING HELPERS.
    let put_back = if helpers == Some(0) {
        format!("put it back with `fleet seat relaunch {seat}`")
    } else {
        format!("{}: look at `fleet seat state {seat}` and its transcript", keep_up(helpers))
    };
    let head = format!(
        "[ACT] @{seat} is broken: {sensor} since {} ({which}). {reading}",
        clock_hm(since_us as f64 / 1e6)
    );
    if sensor == "folder" {
        return format!(
            "[ACT] @{seat}'s pane has stood in another project's folder since {} ({which}): {reading}. Fleet moved nothing: a start files it right, so {put_back}. `fleet q seat-health` names every one.",
            clock_day_hm(since_us as f64 / 1e6)
        );
    }
    if sensor == "fold" {
        return format!("{head} {undo}");
    }
    if sensor == "hang" {
        return format!(
            "{head}. Fleet typed nothing into it: a hung CLI does not read its input, and keys typed now land when it wakes. Read the screen below; if it is still hung, interrupt it yourself (Esc in its pane) or {put_back}. `fleet q seat-health` names every broken seat.\nIts screen when the hang was confirmed:\n{}",
            screen.unwrap_or("(its screen was not read)")
        );
    }
    if sensor == "write" {
        return format!(
            "{head}. Its CLI is writing disk above 10 MB/s; do not poke it as an idle pane. Inspect what the PID is writing (e.g. `/proc/<pid>/fd` or `lsof -p <pid>`) and interrupt it or {put_back}. `fleet q seat-health` names every broken seat."
        );
    }
    if sensor == "windows" {
        return format!(
            "{head}. Fleet closed nothing: look at each pane, and close the window its work is not in. `fleet q seat-health` names every broken seat."
        );
    }
    if reading.starts_with("needs a sign-in") {
        return format!(
            "{head}. Its Google sign-in was refused by agy and needs a person to sign in again (no fold or relaunch fixes a refused login). `fleet q seat-health` names every broken seat."
        );
    }
    if sensor == "api" && reading.contains("content refusal (") {
        let stood = reading
            .split("the seat's context; ")
            .nth(1)
            .and_then(|rest| rest.split(" (").next())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("a retry did not pass");
        return format!(
            "{head} The provider refused the seat's context itself, {stood}: fold it dropping the refused turn (`fleet seat fold {seat}`; a fold drops the turn a provider refused) and resume it on the fold. A provider refusal reroutes the work rather than holding it: the same turn hands the refused work to a seat or subagent of another family, pointed at the material on disk, never re-sent to the refusing provider. `fleet q seat-health` names every broken seat."
        );
    }
    if sensor == "api" && reading.contains("upstream overload (") {
        return format!(
            "{head}. This is an upstream provider overload, not a context-window error: do not fold it; wait for the proxy hold to clear and the provider to recover. `fleet q seat-health` names every broken seat."
        );
    }
    if sensor == "api" && reading.starts_with("its last turn ended on an API error") {
        if reading.contains("its context is too large for its route") {
            return format!(
                "{head}. Its context is too large for its route, so no retry can pass: fold it (`fleet seat fold {seat}`) and resume it on the fold. `fleet q seat-health` names every broken seat."
            );
        }
        let rx = health_rx();
        let snippet = turn_error_snippet(reading);
        if !rx.turn_auth_or_proxy.is_match(snippet) {
            if reading.contains("it is walled until") || rx.turn_overload_or_rate.is_match(snippet) {
                return format!(
                    "{head}. This is an upstream rate-limit or overload turn-end error, not a context-window error: do not fold it; check `fleet seat doctor {seat}` for any active hold or reset time, and wake it once the provider recovers. `fleet q seat-health` names every broken seat."
                );
            }
            return format!(
                "{head}. Its last turn ended on a transient or upstream API error: check `fleet seat doctor {seat}` for its current hold or pane state, then wake it with a row addressed to it (`fleet dm {seat} -- \"your last turn ended on an API error; continue\"`). `fleet q seat-health` names every broken seat."
            );
        }
    }
    if sensor == "api" {
        return format!(
            "{head} None of its requests went through (fleet's own limiter's answers are not counted as failures): check its proxy and its credential, then wake it with a row addressed to it (`fleet dm {seat} -- \"your last requests failed; continue\"`). `fleet q seat-health` names every broken seat."
        );
    }
    format!(
        "{head} Rows are owed to it and its pane will not take a turn: wake it with a row addressed to it, or {put_back}. `fleet q seat-health` names every broken seat."
    )
}

#[cfg(test)]
mod tests {
    use super::seathealth_page_text;

    // danger: refusal: a relaunch advised over running helpers cuts their work.
    #[test]
    fn no_page_advises_a_relaunch_while_helpers_of_the_seat_run() {
        for sensor in ["pane", "hang", "write"] {
            let idle = seathealth_page_text("neon", sensor, "its pane shows no prompt: x", 900_000_000, "its rescuer", "", None, Some(0));
            assert!(idle.contains("fleet seat relaunch neon"), "{idle}");
            let busy = seathealth_page_text("neon", sensor, "its pane shows no prompt: x", 900_000_000, "its rescuer", "", None, Some(2));
            assert!(!busy.contains("seat relaunch") && busy.contains("2 helper(s) of it run") && busy.contains("fleet seat state neon"), "{busy}");
            let unknown = seathealth_page_text("neon", sensor, "its pane shows no prompt: x", 900_000_000, "its rescuer", "", None, None);
            assert!(!unknown.contains("relaunch") && unknown.contains("unknown") && unknown.contains("ask it or look at its pane first") && unknown.contains("fleet seat state neon"), "{unknown}");
        }
    }

    #[test]
    fn seathealth_page_text_write_sensor_guides_disk_write_not_idle_pane() {
        let reading = "WRITING: its CLI (pid 7101) wrote 22.9 MB/s to disk over 20s (write_bytes of its own threads; limit 10 MB/s)";
        let msg = seathealth_page_text("neon", "write", reading, 900_000_000, "its rescuer", "", None, Some(0));
        assert!(
            msg.starts_with("[ACT] @neon is broken: write since 00:15Z (its rescuer). WRITING: its CLI (pid 7101) wrote 22.9 MB/s to disk over 20s (write_bytes of its own threads; limit 10 MB/s). "),
            "{msg}"
        );
        assert!(msg.contains("writing disk above 10 MB/s"), "{msg}");
        assert!(msg.contains("fleet seat relaunch neon"), "{msg}");
        assert!(msg.ends_with("`fleet q seat-health` names every broken seat."), "{msg}");
        assert!(!msg.contains("Rows are owed to it"), "write page fell through to pane default: {msg}");
        assert!(!msg.contains("pane will not take a turn"), "write page fell through to pane default: {msg}");
    }

    // danger: login: a refused agy sign-in page must tell a person to sign in and never advise a fold or relaunch.
    #[test]
    fn seathealth_page_text_agy_signin_refusal_tells_person_and_advises_no_fold_or_relaunch() {
        let reading = "needs a sign-in: Error: Please sign in to view account usage.";
        for sensor in ["pane", "api"] {
            let msg = seathealth_page_text("fleet-demopc", sensor, reading, 900_000_000, "its lead", "", None, Some(0));
            assert!(msg.contains("needs a sign-in"), "{msg}");
            assert!(msg.contains("Google sign-in was refused by agy"), "{msg}");
            assert!(!msg.contains("fleet seat relaunch"), "must not advise relaunch: {msg}");
            assert!(!msg.contains("fleet seat fold"), "must not advise fold: {msg}");
        }
    }
}
